// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The TLS/WebSocket listener and per-connection relay — the Rust port of
//! `server/main.py::run_server` + `handle_client` + the `SessionRuntime` frame
//! pump/dispatch, minus the Python.
//!
//! Stage 1 scope: `--no-auth` only. The host sends `server_hello` first, spawns
//! one `capenc` child per connection, frames its Annex-B access units with the
//! 10-byte wire header, and relays them under the bounded, drop-oldest,
//! IDR-on-drop [`FrameQueue`] backpressure policy. Inbound control messages
//! (`request_full_frame`, `client_hello`, `quality_settings`, `health_ping`,
//! WS ping) are dispatched; resolution ingest + PAM land in later stages.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arcen_session::session_setup::SetupRefusal;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, error, info, trace, warn, Instrument};

use crate::cli::{AudioUserMode, AuthMode, Config, InputMode};
use crate::clipboard::{
    spawn_clipboard_agent, ClipboardItem, ClipboardNegotiation, ClipboardWriterQueue,
};
use crate::display::nvctrl::{self, MetaModeGuard, NvControl};
use crate::display::topology::LinuxTopologyPlan;
use crate::eventlog;
use crate::input::region_adapter::RegionInputAdapter;
use crate::input::{InputBackendChoice, InputController, InputError, InputStats, PierInput};
use crate::logging::target::{AUDIO, AUTH, CAPENC, DISPLAY, HEALTH, INPUT, MEDIA, NET, SESSION};
use crate::logging::LogController;
use crate::media::audio::{self as audiocap, AudioConfig};
use crate::media::capenc::{self, BitrateRequester, IdrRequester, ResolvedMediaPlan};
use crate::media::encoder_admission;
use crate::media::multi_capenc::{
    self, CapencHandle, MonitorPipelineTemplate, MultiCapencSupervisor,
};
use crate::media::{self};
use crate::session::audio::{AudioFrameEncoder, AudioQueue};
use crate::session::auth;
use crate::session::client::FrameQueue;
use crate::session::handshake::{build_server_hello, negotiate_client_transport};
use crate::session::launcher::{
    unlock_logind_session_id, AuthenticatedLauncher, LauncherConfig, LauncherError,
};
use crate::session::lifecycle::{
    HeldDisplayResources, LifecycleError, SessionLease, SessionRegistry,
};
use crate::session::monitor_mux::{MonitorMux, VideoSource};
use crate::session::multi_monitor;
use crate::session::resume::{
    self, DirectSessionSocket, OwnerCommand, ResumeBindings, TopologyBinding,
};
use crate::session::timezone::validate_zoneinfo_timezone;
use crate::session_admission::{
    SessionAdmissionError, SessionAdmissionLease, SessionAdmissionRuntime,
};
use crate::LifecycleEmitter;
use arcen_identity::{
    ActiveHostSessionId, DisclaimerAcceptance, HostIdentity, LogindSessionId, NativePrincipal,
    PreparedDisclaimer,
};
use arcen_input::{
    mutual_capability, negotiate_tablet_mode, CapabilityAvailability as InputCapabilityTruth,
    InputSequenceTracker, TabletMode as InputTabletMode,
};
use arcen_media::audio::{
    AudioPolicy, ConfiguredAudioPolicy, MicrophoneFrameDecision, MicrophoneFrameOrder,
    MicrophoneIngestOutcome, MicrophonePolicy, MicrophoneStats, MicrophoneStatsTracker,
    ResolvedAudioStream, MICROPHONE_STATS_INTERVAL,
};
use arcen_media::clipboard::{ClipboardFlow, ClipboardKind};
use arcen_media::video::{
    color_contract_is_servable, resolve_client_color_request_with_matrix_caps, ClientColorRequest,
    ColorCeiling, ColorMatrixCapabilities, EncoderBackend, EncoderRequest,
};
use arcen_media::SessionMonitorId;
use arcen_media::{
    BitDepth, ChromaSubsampling, ColorMatrix, ColorPrimaries, ColorRange, EncodeIntent,
    TransferCharacteristics, VideoCodec, VideoConfiguration,
};
use arcen_protocol::messages::{
    msg_type, supports_region_input_v1, supports_text_commit_v1, AuthRequest, AuthResponse,
    AuthResult, ClientHelloMsg, ClipboardDataMsg, CursorMode, CursorModeReason,
    CursorModeResultMsg, DisplayUpdateMsg, DisplayUpdateResultMsg, GestureMagnifyMsg,
    HealthPingMsg, HealthPongMsg, InputCapabilityAvailability, KeyEventMsg, KeyResetModifiersMsg,
    MicrophoneStreamStopMsg, MouseButtonMsg, MouseMoveMsg, MouseMoveRelativeMsg, MouseScrollMsg,
    PenEventMsg, QualitySettings, RegionInputValidationError, RegionPenEventMsg,
    RegionPointerButtonMsg, RegionPointerEnterMsg, RegionPointerLeaveMsg, RegionPointerMotionMsg,
    RegionPointerScrollMsg, RequestFullFrameMsg, ResumeErrorCode, SequencedInput,
    ServerMultiMonitorMsg, TabletModeCapabilitiesMsg, TabletModeMsg, TabletModeReason,
    TabletModeResultMsg, TextCommitMsg, AUTH_METHOD_RESUME, AUTH_REQUEST, AUTH_RESULT,
    CLIENT_HELLO, CLIPBOARD_DATA, DISPLAY_UPDATE, GESTURE_MAGNIFY, GESTURE_ROTATE,
    GESTURE_SMART_ZOOM, GESTURE_SWIPE, HEALTH_PING, HEALTH_PONG, KEY_RESET_MODIFIERS,
    MICROPHONE_STREAM_STOP, MOUSE_MOVE_RELATIVE, MOUSE_SCROLL, PEN_EVENT,
    REGION_INPUT_PROTOCOL_VERSION, REGION_PEN_EVENT, REGION_POINTER_BUTTON, REGION_POINTER_ENTER,
    REGION_POINTER_LEAVE, REGION_POINTER_MOTION, REGION_POINTER_SCROLL, REQUEST_FULL_FRAME,
    TEXT_COMMIT,
};
use arcen_protocol::{decode_clipboard_chunk, decode_microphone_frame, AudioCodec, FrameType};
use arcen_session::auth_throttle::{AttemptOutcome, HostAuthThrottle, THROTTLED_MESSAGE};
use arcen_session::credential_check::{CheckFailure, SIGN_IN_SERVICE_UNAVAILABLE};
use arcen_session::direct_reconnect::{
    created_desktop_after, CreatedDesktopAfterEnd, CreatedDesktopDeparture, DirectReconnect,
    MonotonicMillis, ReconnectEvent, ReconnectPolicy, ReconnectState, ResumeHoldEnd,
    TerminalAttachmentEnd,
};
use arcen_session::restore_lease::IanaTimeZone;
use arcen_session::session_admission::{
    DesktopBusyRefusal, DetachedTakeoverRefusal, PreauthAdmission, PreauthPlace, PreauthRefusal,
    AUTH_RESPONSE_TIMEOUT, CREDENTIAL_CHECK_TIMEOUT, HANDSHAKE_MESSAGE_TIMEOUT,
    INTERACTIVE_AUTH_RESPONSE_TIMEOUT,
};
use arcen_telemetry::{
    CorrelationId, FieldValue, LifecycleEventKind, OperationalProfile, QosSample, QosTargets,
    StructuredFields, TelemetryTarget,
};

const CAPTURE_ENCODER_INIT_FAILED: &str = "capture/encoder initialization failed";
/// Closes after authentication that used to carry no reason (the Deck then
/// said only "host closed the connection during setup").
const DISPLAY_RESIZE_FAILED_REASON: &str =
    "display_resize_failed: the host could not set its display to this Deck's size";
const INVALID_RESOLUTION_REASON: &str =
    "invalid_resolution: the host cannot serve the display size this Deck asked for";
const INPUT_SETUP_FAILED_REASON: &str =
    "input_setup_failed: the host could not prepare keyboard and mouse input for this session";
use serde::de::DeserializeOwned;
use zeroize::{Zeroize, Zeroizing};

use super::tls;

#[path = "lane_workers.rs"]
mod lane_workers;

fn microphone_generation_from_entropy(bytes: [u8; 4]) -> Option<u32> {
    let generation = u32::from_ne_bytes(bytes);
    (generation != 0).then_some(generation)
}

fn next_microphone_generation() -> Result<u32, String> {
    for _ in 0..4 {
        let mut bytes = [0_u8; 4];
        getrandom::getrandom(&mut bytes)
            .map_err(|error| format!("generate microphone attachment generation: {error}"))?;
        if let Some(generation) = microphone_generation_from_entropy(bytes) {
            return Ok(generation);
        }
    }
    Err("OS randomness repeatedly produced a zero microphone generation".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicrophoneIngressRejection {
    Malformed,
    Codec,
    Sequence(MicrophoneFrameDecision),
}

impl MicrophoneIngressRejection {
    const fn terminates_stream(self) -> bool {
        matches!(self, Self::Sequence(MicrophoneFrameDecision::Discontinuity))
    }
}

struct MicrophoneIngressValidator {
    codec: AudioCodec,
    order: MicrophoneFrameOrder,
}

impl MicrophoneIngressValidator {
    fn new(codec: AudioCodec, generation: u32) -> Self {
        Self {
            codec,
            order: MicrophoneFrameOrder::new(generation),
        }
    }

    fn validate(&mut self, frame: &[u8]) -> Result<(), MicrophoneIngressRejection> {
        if frame.len()
            > arcen_protocol::MICROPHONE_HEADER_SIZE + arcen_protocol::MICROPHONE_PCM_BYTES
        {
            return Err(MicrophoneIngressRejection::Malformed);
        }
        let (header, _payload) =
            decode_microphone_frame(frame).map_err(|_| MicrophoneIngressRejection::Malformed)?;
        if header.codec != self.codec {
            return Err(MicrophoneIngressRejection::Codec);
        }
        let mut provisional_order = self.order;
        let decision = provisional_order.observe(header);
        if matches!(
            decision,
            MicrophoneFrameDecision::First
                | MicrophoneFrameDecision::OnTime
                | MicrophoneFrameDecision::Gap { .. }
        ) {
            self.order = provisional_order;
            Ok(())
        } else {
            Err(MicrophoneIngressRejection::Sequence(decision))
        }
    }
}

fn log_linux_transport_stats(
    session_log_id: &CorrelationId,
    generation: u32,
    stats: MicrophoneStats,
    final_snapshot: bool,
    duration: Duration,
    stop_reason: &'static str,
) {
    info!(
        target: AUDIO,
        event = if final_snapshot {
            "mic_linux_transport_teardown_summary"
        } else {
            "mic_linux_transport_stats"
        },
        sid = %session_log_id,
        generation,
        final_snapshot,
        duration_ms = duration.as_millis().min(u128::from(u64::MAX)) as u64,
        stop_reason,
        received_frames = stats.received_frames,
        received_bytes = stats.received_bytes,
        accepted_frames = stats.accepted_frames,
        accepted_bytes = stats.accepted_bytes,
        transport_backpressure_drops = stats.transport_backpressure_drops,
        duplicate_frames = stats.duplicate_frames,
        late_frames = stats.late_frames,
        wrong_generation_frames = stats.wrong_generation_frames,
        discontinuities = stats.discontinuities,
        rejected_discontinuities = stats.rejected_discontinuities,
        protocol_errors = stats.decoder_errors,
        helper_failures = stats.backend_underruns,
        telemetry_drops = stats.telemetry_drops,
        "Linux microphone transport statistics"
    );
}

const MICROPHONE_TELEMETRY_QUEUE_DEPTH: usize = 4;

#[derive(Clone)]
struct LinuxTransportTelemetrySink {
    sender: std::sync::mpsc::SyncSender<LinuxTransportTelemetrySnapshot>,
    dropped: Arc<AtomicU64>,
}

struct LinuxTransportTelemetrySnapshot {
    stats: MicrophoneStats,
    final_snapshot: bool,
    duration: Duration,
    stop_reason: &'static str,
}

impl LinuxTransportTelemetrySink {
    fn try_snapshot(
        &self,
        mut stats: MicrophoneStats,
        final_snapshot: bool,
        duration: Duration,
        stop_reason: &'static str,
    ) {
        let carried_drops = self.dropped.swap(0, Ordering::Relaxed);
        stats.telemetry_drops = stats.telemetry_drops.saturating_add(carried_drops);
        let snapshot = LinuxTransportTelemetrySnapshot {
            stats,
            final_snapshot,
            duration,
            stop_reason,
        };
        if let Err(error) = self.sender.try_send(snapshot) {
            let lost = match error {
                std::sync::mpsc::TrySendError::Full(snapshot)
                | std::sync::mpsc::TrySendError::Disconnected(snapshot) => {
                    snapshot.stats.telemetry_drops.saturating_add(1)
                }
            };
            self.dropped.fetch_add(lost, Ordering::Relaxed);
        }
    }
}

fn spawn_linux_transport_telemetry(
    session_log_id: CorrelationId,
    generation: u32,
) -> LinuxTransportTelemetrySink {
    let (sender, receiver) = std::sync::mpsc::sync_channel::<LinuxTransportTelemetrySnapshot>(
        MICROPHONE_TELEMETRY_QUEUE_DEPTH,
    );
    let dropped = Arc::new(AtomicU64::new(0));
    let _ = std::thread::Builder::new()
        .name("arcen-linux-mic-telemetry".to_string())
        .spawn(move || {
            while let Ok(snapshot) = receiver.recv() {
                log_linux_transport_stats(
                    &session_log_id,
                    generation,
                    snapshot.stats,
                    snapshot.final_snapshot,
                    snapshot.duration,
                    snapshot.stop_reason,
                );
            }
        });
    LinuxTransportTelemetrySink { sender, dropped }
}

const fn microphone_stop_reason(reason: SessionEndReason) -> &'static str {
    match reason {
        SessionEndReason::ClientClosed => "client_closed",
        SessionEndReason::ProtocolError => "protocol_error",
        SessionEndReason::ReadLivenessTimeout => "read_timeout",
        SessionEndReason::WriterEnded => "writer_ended",
        SessionEndReason::TransportError => "transport_error",
        SessionEndReason::HostShutdown => "host_shutdown",
        SessionEndReason::MediaEnded => "media_ended",
        _ => "session_end",
    }
}

/// The host only receives authentication, monitor metadata, and input/control
/// JSON. One MiB leaves ample room for 16 base64 EDIDs while capping the 16
/// pre-authentication connections at about 16 MiB. Outbound media is not
/// constrained by tungstenite's inbound message/frame limits.
const MAX_INBOUND_WS_MESSAGE: usize =
    arcen_protocol::CLIPBOARD_HEADER_SIZE + arcen_protocol::CHUNK_BYTES;

/// Bounds the number of `/dev/uhid` virtual devices one experimental-raw-hid
/// session may create, independent of the wire-level descriptor/report size
/// bounds already enforced in `arcen_protocol::decode_hid_device_added` /
/// `decode_hid_report`. A tablet's pen, touch and vendor interfaces fit with
/// room to spare, without letting a hostile/buggy peer flood the kernel with
/// virtual devices.
#[cfg(all(target_os = "linux", feature = "experimental-raw-hid"))]
const MAX_EXPERIMENTAL_RAW_HID_DEVICES: usize = 8;

/// `request_full_frame` IDR guard (mirrors `session_runtime.py`'s 0.5 s throttle
/// — a client stuck waiting for a decodable keyframe repeats the request every
/// frame; without this each repeat forces a fresh IDR).
const FULL_FRAME_IDR_GUARD: Duration = Duration::from_millis(500);

/// Periodic health_pong cadence (matches `health_loop.py`'s ~2 s beat).
const HEALTH_BEAT: Duration = Duration::from_secs(2);
const CONTROL_CHANNEL_CAPACITY: usize = 8;
/// Minimum interval between applied mid-session stream resizes (WIRE.md: the
/// host applies at most one resize per second; the watch channel coalesces
/// anything faster, latest wins).
const RESIZE_MIN_INTERVAL: Duration = Duration::from_secs(1);
const CRITICAL_CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

/// Failed sign-ins, per source address and per account, shared by every
/// connection this Pier serves (the policy is `arcen_session::auth_throttle`,
/// the same on every Pier).
static AUTH_THROTTLE: std::sync::LazyLock<HostAuthThrottle> =
    std::sync::LazyLock::new(HostAuthThrottle::default);

/// What the launcher's answer to a credential check means when it did not
/// prove the account (`None`: no answer in time). Only PAM refusing the
/// credential or the account (`pam_authenticate`/`pam_acct_mgmt`) is a
/// refusal; a launcher that failed, timed out, or found PAM unable to check
/// (`LauncherError::AuthUnavailable`) has learned nothing about the person
/// asking or the password (#562).
const fn launcher_check_failure(error: Option<&LauncherError>) -> CheckFailure {
    match error {
        // A right password the account policy refuses still counts against
        // the source and reads like a wrong one, so the refusal is no
        // cheaper oracle than a wrong password.
        Some(LauncherError::Rejected | LauncherError::Console(_)) => CheckFailure::Refused,
        Some(_) | None => CheckFailure::Unavailable,
    }
}

/// What a Deck is told when the launcher did not prove the account
/// ([`launcher_check_failure`]): the wrong-password words for a refusal,
/// the shared sign-in-service words otherwise.
fn launcher_failure_reason(error: Option<&LauncherError>) -> &'static str {
    launcher_check_failure(error).deck_reason(AUTH_FAILED_REASON)
}

/// What the throttle learns from the launcher's answer
/// ([`launcher_check_failure`]).
const fn throttle_outcome<T>(
    result: &Result<Result<T, LauncherError>, tokio::time::error::Elapsed>,
) -> AttemptOutcome {
    match result {
        Ok(Ok(_)) => AttemptOutcome::Accepted,
        Ok(Err(error)) => launcher_check_failure(Some(error)).throttle_outcome(),
        Err(_) => launcher_check_failure(None).throttle_outcome(),
    }
}

/// Every live session's shared Pier lifecycle. Steps are reported where this
/// host already emits its session lifecycle telemetry; ordering and the
/// readiness-evidence rule are the shared crate's.
static LIFECYCLES: arcen_session::host_lifecycle::SessionLifecycles =
    arcen_session::host_lifecycle::SessionLifecycles::new();

/// A session's lifecycle key: the lease's session id, which survives a resume
/// (the log id does not), or the log id for a session without a lease.
fn lifecycle_key(lease: Option<&SessionLease>, session_log_id: &CorrelationId) -> String {
    lease.map_or_else(
        || session_log_id.to_string(),
        |lease| lease.metadata.session_id.clone(),
    )
}

fn log_lifecycle(
    key: &str,
    step: &'static str,
    report: arcen_session::host_lifecycle::LifecycleReport,
) {
    match report.to {
        Ok(state) => info!(
            target: SESSION,
            session = key,
            step,
            from = report.from.map(|state| state.token()),
            state = state.token(),
            "Pier lifecycle"
        ),
        Err(error) => warn!(
            target: SESSION,
            session = key,
            step,
            from = report.from.map(|state| state.token()),
            %error,
            "Pier lifecycle step refused"
        ),
    }
}

fn lock_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WEBSOCKET_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const PAM_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
const PAM_OPERATION_CAPACITY: usize = 4;
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Bulk-lane messages (clipboard, USB) waiting for the dispatcher. The bulk
/// reader waits for room, so back-pressure stays on the bulk lane.
const BULK_FORWARD_CAPACITY: usize = 8;
const READ_LIVENESS_TIMEOUT: Duration = Duration::from_secs(30);
// Covers the serialized bounded microphone, media, and display restoration steps.
const SHUTDOWN_DISPLAY_DRAIN_TIMEOUT: Duration = Duration::from_secs(130);

#[derive(Clone)]
struct ControlSender {
    tx: mpsc::Sender<WriterControl>,
    dropped: Arc<AtomicU64>,
}

enum WriterControl {
    Message(Message),
    Barrier(oneshot::Sender<()>),
}

impl ControlSender {
    fn channel(capacity: usize) -> (Self, mpsc::Receiver<WriterControl>) {
        let (tx, rx) = mpsc::channel(capacity);
        (
            Self {
                tx,
                dropped: Arc::new(AtomicU64::new(0)),
            },
            rx,
        )
    }

    /// Health and transport pong messages are recoverable and may be dropped
    /// when a non-reading client fills the bounded control mailbox.
    fn send_best_effort(&self, message: Message, kind: &'static str) -> bool {
        match self.tx.try_send(WriterControl::Message(message)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                trace!(target: HEALTH, kind, dropped, "control mailbox full — coalescing/dropping");
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    async fn send_required(&self, message: Message, kind: &'static str) -> bool {
        self.send_required_with_timeout(message, kind, CRITICAL_CONTROL_TIMEOUT)
            .await
    }

    async fn send_required_with_timeout(
        &self,
        message: Message,
        kind: &'static str,
        timeout: Duration,
    ) -> bool {
        match tokio::time::timeout(timeout, self.tx.send(WriterControl::Message(message))).await {
            Ok(Ok(())) => true,
            Ok(Err(_)) => {
                warn!(target: NET, kind, "required control mailbox closed");
                false
            }
            Err(_) => {
                warn!(
                    target: NET,
                    kind,
                    timeout_ms = timeout.as_millis() as u64,
                    "required control mailbox send timed out"
                );
                false
            }
        }
    }

    async fn barrier(&self) -> bool {
        let (complete, wait) = oneshot::channel();
        if !matches!(
            tokio::time::timeout(
                CRITICAL_CONTROL_TIMEOUT,
                self.tx.send(WriterControl::Barrier(complete)),
            )
            .await,
            Ok(Ok(()))
        ) {
            return false;
        }
        matches!(
            tokio::time::timeout(CRITICAL_CONTROL_TIMEOUT, wait).await,
            Ok(Ok(()))
        )
    }

    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

pub(super) async fn send_critical_control<S>(
    sink: &mut S,
    message: Message,
    kind: &'static str,
) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_critical_control_with_timeout(sink, message, kind, CRITICAL_CONTROL_TIMEOUT).await
}

/// A headless Wayland session's outputs as the agent reports them now, or
/// its start facts when its outputs are fixed (they never change). `None`
/// for an Xorg session.
///
/// # Errors
///
/// A Deck-facing reason when a reconfigurable session's agent does not
/// answer: its outputs may have changed since it started, so its start
/// facts are never assumed.
/// The size a display update is served at: refused (`None`) unless the
/// width is a multiple of four and the height even; on the software encoder
/// the output (Wayland or an Xorg MetaMode) is fitted to OpenH264's own
/// 3840x2160 (aspect kept, width a multiple of four).
/// A `host_converted` (ten-bit Xorg XShm) session is fitted to that path's
/// pixel budget, aspect kept.
fn resize_target(
    width: u32,
    height: u32,
    software: bool,
    wayland: bool,
    host_converted: bool,
) -> Option<(u32, u32)> {
    if width % 4 != 0 || height % 2 != 0 {
        return None;
    }
    match (software, wayland) {
        (false, false) if host_converted => {
            let (fitted_width, fitted_height) =
                arcen_media::video::fit_host_converted_capture(width, height);
            let fitted = (fitted_width & !3, fitted_height & !1);
            (fitted.0 > 0 && fitted.1 > 0).then_some(fitted)
        }
        (false, _) => Some((width, height)),
        (true, _) => {
            let (fitted_width, fitted_height) =
                capenc::fit_to_encoder_limits(EncoderRequest::SoftwareH264, width, height);
            let fitted = (fitted_width & !3, fitted_height & !1);
            (fitted.0 > 0 && fitted.1 > 0).then_some(fitted)
        }
    }
}

/// The size a software host's single resizable Wayland output must be
/// changed to before capture, when it is larger than OpenH264 encodes.
fn wayland_software_refit(
    cfg: &Config,
    ready: &crate::session::wayland::WaylandAgentReady,
) -> Option<(u32, u32)> {
    if ready.output_socket.is_none() || ready.outputs.len() != 1 {
        return None;
    }
    let output = ready.outputs.first()?;
    let (width, height) = cfg.wayland_session_size(output.width, output.height);
    let fitted = (width & !3, height & !1);
    (fitted != (output.width, output.height) && fitted.0 > 0 && fitted.1 > 0).then_some(fitted)
}

async fn current_wayland_session(
    lease: &SessionLease,
) -> Result<Option<crate::session::wayland::WaylandAgentReady>, &'static str> {
    let Some(ready) = lease.metadata.wayland.as_ref() else {
        return Ok(None);
    };
    if ready.output_socket.is_none() {
        return Ok(Some(ready.clone()));
    }
    crate::session::wayland::output_client::current_live(
        ready,
        lease.metadata.uid,
        lease.metadata.agent_pid,
    )
    .await
    .map(|reply| Some(ready.with_outputs(&reply)))
    .map_err(|error| {
        warn!(target: DISPLAY, %error, "Wayland session outputs could not be read");
        match error {
            crate::session::wayland::output_client::OutputClientError::StreamsUnavailable => {
                DESKTOP_STAYED_LOCKED_REASON
            }
            _ => "the desktop's displays could not be read on the host",
        }
    })
}

/// Why an attachment ends when a locked desktop did not show its displays
/// again after the unlock.
const DESKTOP_STAYED_LOCKED_REASON: &str =
    "the desktop on the host stayed locked; connect again to unlock it";

/// Moves a reconfigurable headless Wayland desktop to the outputs its
/// latest sign-in asked for (`SessionMetadata::requested_outputs`) before
/// the attachment's first capture epoch (not on a resume of the same lease,
/// [`aligns_outputs_at_attach`]): one output transaction to the next
/// generation. Sizes and places are compared, not refresh rates (a stream's
/// refresh follows its consumer). A refused or failed transaction keeps the
/// live outputs, which the attachment then serves; a committed multi-monitor
/// topology that the live outputs do not match is refused when its capture
/// is bound.
async fn align_wayland_outputs(
    lease: &SessionLease,
    ready: crate::session::wayland::WaylandAgentReady,
) -> crate::session::wayland::WaylandAgentReady {
    let Some(requested) = lease.metadata.requested_outputs.as_ref() else {
        return ready;
    };
    if ready.output_socket.is_none() || !ready.output_mode.reconfigurable() {
        return ready;
    }
    let matches = ready.streams.len() == requested.len()
        && ready.streams.iter().zip(requested).all(|(stream, placed)| {
            (stream.x, stream.y, stream.width, stream.height)
                == (
                    placed.x,
                    placed.y,
                    placed.request.width(),
                    placed.request.height(),
                )
        });
    if matches {
        return ready;
    }
    let generation = ready.generation.saturating_add(1);
    info!(
        target: DISPLAY,
        from_outputs = ready.streams.len(),
        to_outputs = requested.len(),
        generation,
        "attach-time Wayland output transaction begin"
    );
    let placements = requested
        .iter()
        .map(crate::session::wayland::OutputPlacement::from_placed)
        .collect();
    match crate::session::wayland::output_client::configure(
        &ready,
        lease.metadata.uid,
        lease.metadata.agent_pid,
        generation,
        placements,
    )
    .await
    {
        Ok(reply) => {
            info!(
                target: DISPLAY,
                generation = reply.generation,
                outputs = reply.outputs.len(),
                "attach-time Wayland output transaction committed"
            );
            ready.with_outputs(&reply)
        }
        Err(crate::session::wayland::output_client::OutputClientError::Refused {
            reason,
            live,
        }) => {
            warn!(target: DISPLAY, %reason, generation = live.generation, "attach-time Wayland output transaction refused; the live outputs are kept");
            ready.with_outputs(&live)
        }
        Err(error) => {
            warn!(target: DISPLAY, %error, "attach-time Wayland output transaction failed; reading the live outputs");
            crate::session::wayland::output_client::current(
                &ready,
                lease.metadata.uid,
                lease.metadata.agent_pid,
            )
            .await
            .map_or(ready.clone(), |live| ready.with_outputs(&live))
        }
    }
}

/// Where a replacement capture epoch of a Wayland session captures: the
/// agent's current outputs (its stream may have been replaced), or, for a
/// fixed-output session, the same stream while the agent still runs.
///
/// # Errors
///
/// A Deck-facing reason when the desktop has ended.
/// Why an attachment ends when the desktop it showed is gone (ended on the
/// host, or terminated by an administrator), rather than its capture failing.
const DESKTOP_ENDED_REASON: &str = "the desktop session on the host ended";

/// Whether an X11 desktop's session agent has gone: the desktop it served
/// ended, so a capture that stopped is not a failing capture.
fn x11_desktop_ended(lease: &SessionLease) -> bool {
    !std::path::Path::new(&format!("/proc/{}", lease.metadata.agent_pid)).exists()
}

async fn wayland_capture_source(
    ready: &crate::session::wayland::WaylandAgentReady,
    lease: &SessionLease,
) -> Result<crate::session::wayland::WaylandAgentReady, &'static str> {
    const ENDED: &str = DESKTOP_ENDED_REASON;
    if ready.output_socket.is_some() {
        return crate::session::wayland::output_client::current_live(
            ready,
            lease.metadata.uid,
            lease.metadata.agent_pid,
        )
        .await
        .map(|reply| ready.with_outputs(&reply))
        .map_err(|error| match error {
            // A desktop locked while attached keeps running; only this
            // attachment ends.
            crate::session::wayland::output_client::OutputClientError::StreamsUnavailable => {
                DESKTOP_STAYED_LOCKED_REASON
            }
            _ => ENDED,
        });
    }
    if std::path::Path::new(&format!("/proc/{}", lease.metadata.agent_pid)).exists() {
        Ok(ready.clone())
    } else {
        Err(ENDED)
    }
}

/// The output's wide-capture streams for a Grading or HDR (ten-bit) epoch of
/// a Wayland session whose compositor composes in a wide colour state.
/// `None` for an eight-bit epoch, a fixed-output session, or a session that
/// refuses (composed in SDR): the wide composition then finds no wide format
/// on the ordinary stream and says so.
async fn wayland_wide_streams(
    ten_bit: bool,
    ready: &crate::session::wayland::WaylandAgentReady,
    lease: &SessionLease,
) -> Option<Vec<crate::session::wayland::ReadyStream>> {
    if !ten_bit || ready.output_socket.is_none() {
        return None;
    }
    match crate::session::wayland::output_client::wide_streams(
        ready,
        lease.metadata.uid,
        lease.metadata.agent_pid,
        ready.generation,
    )
    .await
    {
        Ok(reply) => Some(reply.streams),
        Err(error) => {
            warn!(
                target: CAPENC,
                %error,
                "the Wayland session records no wide stream for this ten-bit epoch"
            );
            None
        }
    }
}

/// Points a capture child's environment at `ready`'s primary stream and
/// output generation, and at that output's wide stream when `wide` names
/// one.
fn follow_wayland_outputs(
    execution: &mut crate::session::identity::UserExecution,
    ready: &crate::session::wayland::WaylandAgentReady,
    wide: Option<&[crate::session::wayland::ReadyStream]>,
) {
    let handoff = ready.primary_handoff().and_then(|handoff| {
        let node = wide.and_then(|streams| {
            streams
                .iter()
                .find(|stream| stream.connector == handoff.output().as_str())
                .map(|stream| stream.node_id)
        });
        handoff.with_wide_node(node)
    });
    match handoff {
        Ok(handoff) => {
            execution.environment = execution
                .environment
                .clone()
                .with_wayland_session(ready, &handoff);
        }
        Err(error) => warn!(
            target: CAPENC,
            %error,
            "Wayland capture hand-off for the current outputs is invalid"
        ),
    }
}

/// One capture binding per monitor of a virtual-output topology: the
/// session's current stream at exactly that monitor's place and size, its
/// own hand-off in a copy of the session user's execution context, and the
/// import route the qualification record proves. No Speed evidence: the
/// record's rates are single-output ones, several outputs at once are
/// unguarded at runtime, and the multi-output runs prove Auto rates only, so
/// each output's capture serves a Speed request visibly as Auto
/// (`copy_path_not_rate_qualified`) until a concurrent Speed proof exists
/// ([`multi_output_speed_evidence`]). Empty for a dedicated-Xorg topology.
///
/// # Errors
///
/// A Deck-facing reason when the session has no outputs to read or a
/// monitor has no stream: never a partial topology.
fn wayland_capture_bindings(
    cfg: &Config,
    plan: &LinuxTopologyPlan,
    ready: Option<&crate::session::wayland::WaylandAgentReady>,
    execution: Option<&crate::session::identity::UserExecution>,
) -> Result<Vec<multi_capenc::MonitorCaptureBinding>, &'static str> {
    const MISMATCH: &str = "the desktop's displays do not match this layout on the host";
    if plan.backend != crate::display::topology::LinuxTopologyBackend::VirtualOutputs {
        return Ok(Vec::new());
    }
    let (Some(ready), Some(execution)) = (ready, execution) else {
        return Err(MISMATCH);
    };
    plan.monitors
        .iter()
        .map(|monitor| {
            let stream = ready
                .streams
                .iter()
                .find(|stream| {
                    (stream.x, stream.y, stream.width, stream.height)
                        == (monitor.x, monitor.y, monitor.width, monitor.height)
                })
                .ok_or(MISMATCH)?;
            let handoff = ready
                .stream_handoff(stream, ready.generation)
                .map_err(|_| MISMATCH)?;
            let mut execution = execution.clone();
            execution.environment = execution
                .environment
                .clone()
                .with_wayland_session(ready, &handoff);
            Ok(multi_capenc::MonitorCaptureBinding {
                session_monitor_id: monitor.session_monitor_id,
                connector: stream.connector.clone(),
                capture_rates_by_codec: multi_output_speed_evidence(cfg),
                gpu_import_verified: cfg.wayland_gpu_import_verified(),
                execution,
            })
        })
        .collect()
}

/// The Speed evidence an output of a concurrent multi-output capture is
/// given: none yet. Single-output rates (measured or inferred) do not hold
/// for several outputs encoding at once, the per-session runtime guard
/// watches one capture only, and `facts.multi_output` measures Auto rates;
/// a Speed request is therefore served as Auto, visibly, and logged here.
fn multi_output_speed_evidence(
    cfg: &Config,
) -> Vec<(String, u32, arcen_media::video::CaptureRateEvidence)> {
    if cfg.requested_pipeline == Some(arcen_media::video::PipelineId::Speed) {
        info!(
            target: MEDIA,
            reason = "speed_multi_output_unqualified",
            "multi-monitor Speed is served as Auto: no concurrent Speed proof for these outputs"
        );
    }
    Vec::new()
}

/// Resolves when `incumbent` is marked displaced; never without one.
async fn wait_displaced(incumbent: Option<&arcen_transport::quic::IncumbentRegistration>) {
    match incumbent {
        Some(incumbent) => incumbent.wait_displaced().await,
        None => std::future::pending().await,
    }
}

/// For a fresh sign-in that passed full authentication as `claimant` while
/// the session is detached: asks the detached owner to hand the desktop over
/// (same user only, `arcen_session::direct_reconnect::fresh_sign_in`).
/// `true` when it did, or when the session is no longer detached (resumed or
/// ended meanwhile: the ordinary admission decides); `false` when it refused
/// or did not answer.
async fn take_over_detached_session(
    session_registry: &SessionRegistry,
    claimant: &crate::session::identity::UserIdentity,
) -> Result<(), DetachedTakeoverRefusal> {
    let Some(answer) = session_registry
        .resume()
        .request_takeover(&claimant.username, claimant.uid)
    else {
        return Ok(());
    };
    let outcome = tokio::time::timeout(TAKEOVER_ANSWER_TIMEOUT, answer)
        .await
        .ok()
        .and_then(Result::ok);
    let result = takeover_result(outcome);
    match result {
        Ok(()) => info!(target: SESSION, "fresh sign-in took over the user's detached session"),
        Err(refusal) => warn!(
            target: SESSION,
            refusal = refusal.token(),
            "fresh sign-in refused: the detached session cannot be taken over"
        ),
    }
    result
}

/// What a fresh sign-in is told when the detached session's owner answered
/// its takeover request with `outcome` (`None`: no answer in time).
fn takeover_result(
    outcome: Option<resume::TakeoverOutcome>,
) -> Result<(), DetachedTakeoverRefusal> {
    match outcome {
        Some(resume::TakeoverOutcome::HandedOver) => Ok(()),
        Some(resume::TakeoverOutcome::Refused) => Err(DetachedTakeoverRefusal::AnotherUsersDesktop),
        None => Err(DetachedTakeoverRefusal::OwnerDidNotAnswer),
    }
}

/// The shared principal of a resolved Linux account.
fn account_principal(
    username: &str,
    uid: u32,
) -> arcen_session::direct_reconnect::AccountPrincipal<'_> {
    arcen_session::direct_reconnect::AccountPrincipal {
        name: username,
        id: u64::from(uid),
    }
}

/// The incumbent-record key of a resolved account: uid and canonical name.
fn account_key(identity: &crate::session::identity::UserIdentity) -> String {
    format!("{}#{}", identity.uid, identity.username)
}

/// How long the detached owner may take to hand its desktop over.
const TAKEOVER_ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// Hands a detached session's desktop over to a successor of the same user:
/// takes back its held display and releases it with the resume slot (see
/// [`hand_over_displaced_session`]), then disconnects the lease, which keeps
/// the desktop for the successor's reattachment.
async fn hand_over_detached_session(
    session_registry: &SessionRegistry,
    lease: SessionLease,
    active_session_id: &ActiveHostSessionId,
) {
    let held = session_registry
        .take_held_display(lease.metadata.generation, &lease.metadata.username)
        .map_err(|error| {
            warn!(target: SESSION, ?error, "detached session holds no display to release");
        })
        .ok();
    hand_over_displaced_session(session_registry.resume(), active_session_id, held).await;
    log_lifecycle(
        &lease.metadata.session_id,
        "ended",
        LIFECYCLES.ended(&lease.metadata.session_id),
    );
    lease.disconnect();
}

/// Releases a displaced attachment's hold on the desktop: drains its resume
/// slot so no grant can resume it, and restores its display resources,
/// which returns the session slot. The desktop itself stays for the
/// newcomer (the caller disconnects the lease rather than terminating it).
async fn hand_over_displaced_session(
    resume: &crate::session::resume::ResumeRegistry,
    active_session_id: &ActiveHostSessionId,
    display: Option<HeldDisplayResources>,
) {
    if let Err(error) = resume.retire_for_successor(active_session_id) {
        tracing::error!(target: SESSION, ?error, "displaced resume slot drain failed");
    }
    if let Some(mut display) = display {
        display.restore().await;
    }
    if let Err(error) = resume.complete_drain(active_session_id) {
        tracing::error!(target: SESSION, ?error, "displaced resume slot drain completion failed");
    }
}

/// Locks a desktop the Pier created as its Deck leaves it running (shared
/// `desktop_session::lock::DetachLock::on_detach`, ADR 0025 §4), before the
/// session slot is given back, so a newcomer's authenticated unlock always
/// comes after this lock (a displacing newcomer's too: it may still be
/// refused before that unlock). A joined console is left to its launcher, which
/// hands it back locked. A lock that is not confirmed is recorded at error
/// level; the desktop is never ended for it.
async fn lock_created_desktop(
    lease: &SessionLease,
    detach: arcen_session::desktop_session::lock::CreatedDetach,
) {
    use arcen_session::desktop_session::lock::{DetachLock, DetachLockSkip, LockFacts, LockPolicy};
    if lease.metadata.console {
        return;
    }
    let session_id = lease.metadata.session_id.as_str();
    // GDM is asked only when the desktop stays: the decision needs it then.
    let policy = if detach.keeps_desktop() {
        LockPolicy::resolve(&LockFacts {
            gdm_version: crate::session::launcher::gdm_version().await,
        })
    } else {
        LockPolicy::HonourUserSettings
    };
    let decision = DetachLock::on_detach(detach, policy);
    match decision {
        DetachLock::Lock => {
            match crate::session::launcher::lock_logind_session_id(session_id).await {
                Ok(()) => info!(
                    target: SESSION,
                    session_id,
                    detach = detach.token(),
                    "the desktop is locked as its Deck left (it keeps running)"
                ),
                Err(crate::session::launcher::LogindLockFailure::SessionGone) => info!(
                    target: SESSION,
                    session_id,
                    detach = detach.token(),
                    "the desktop's session has ended; there is nothing to lock"
                ),
                Err(failure) => error!(
                    target: SESSION,
                    session_id,
                    detach = detach.token(),
                    reason_class = failure.token(),
                    "the desktop could not be locked as its Deck left; it keeps running unlocked, reachable only through an authenticated sign-in"
                ),
            }
        }
        DetachLock::Leave(DetachLockSkip::CannotLock) => warn!(
            target: SESSION,
            session_id,
            detach = detach.token(),
            "the desktop has no lock screen (no GDM to unlock through), so it is not locked as its Deck left; only an authenticated sign-in reaches it"
        ),
        DetachLock::Leave(_) => debug!(
            target: SESSION,
            session_id,
            decision = decision.token(),
            "the desktop's lock is left as it is"
        ),
    }
}

/// Why a newcomer was refused while another attachment holds the desktop.
const SESSION_BUSY_REASON: &str = DesktopBusyRefusal::AnotherDeckAttached.deck_reason();

/// Why an authenticated user was refused while another session owns its
/// persistent desktop.
const PERSISTENT_SESSION_BUSY_REASON: &str =
    DesktopBusyRefusal::PersistentSessionOwned.deck_reason();

/// Takes the capacity-one session slot for an authenticated newcomer.
///
/// A free slot is taken at once. A held slot is not refused outright: for
/// the same user, the incumbent connection's peer is proven alive or silent
/// (`arcen_transport::liveness`), a silent one is closed as lost, and the
/// newcomer then waits up to `ATTACHMENT_HANDOVER_WAIT` for the old
/// attachment to tear down. A live incumbent, or another user's, keeps the
/// desktop and the newcomer is refused.
async fn acquire_session_slot(
    session_slot: &Arc<Semaphore>,
    incumbent: &arcen_transport::quic::IncumbentAttachment,
    claimant: Option<&str>,
    resume_in_progress: bool,
) -> Option<OwnedSemaphorePermit> {
    if let Ok(permit) = Arc::clone(session_slot).try_acquire_owned() {
        return Some(permit);
    }
    let claimant = claimant?;
    // A resume is moving the session to its Deck's new connection: the old
    // connection is about to be replaced, never judged.
    if resume_in_progress {
        info!(target: SESSION, "session slot held by a resume in progress");
        return None;
    }
    let outcome = incumbent
        .displace_if_silent(claimant, arcen_transport::liveness::PEER_SILENCE_PROOF)
        .await;
    match outcome {
        arcen_transport::quic::IncumbentOutcome::Displaced { silent_for } => warn!(
            target: SESSION,
            silent_ms = u64::try_from(silent_for.as_millis()).unwrap_or(u64::MAX),
            "session slot held by a silent Deck of the same user; its connection was closed as lost"
        ),
        other => info!(
            target: SESSION,
            incumbent = other.token(),
            "session slot held; incumbent liveness checked"
        ),
    }
    if !outcome.slot_may_free() {
        return Arc::clone(session_slot).try_acquire_owned().ok();
    }
    tokio::time::timeout(
        arcen_transport::liveness::ATTACHMENT_HANDOVER_WAIT,
        Arc::clone(session_slot).acquire_owned(),
    )
    .await
    .ok()?
    .ok()
}

/// How long a newcomer that already holds the session slot waits for the
/// previous attachment to complete its admission lease. The slot is released
/// with the display during that attachment's teardown, a moment before its
/// admission guard; nothing else holds admission while the slot is free.
const ADMISSION_HANDOVER_WAIT: Duration = Duration::from_secs(2);

/// Pause before a capture replacement that follows a failed one: long
/// enough for a Wayland agent to replace a closed stream or finish tearing
/// a dead desktop down, short against the restart budget's window.
const CAPTURE_RETRY_DELAY: Duration = Duration::from_secs(1);

async fn admit_after_slot(
    admission_runtime: &SessionAdmissionRuntime,
) -> Result<SessionAdmissionLease, SessionAdmissionError> {
    let deadline = tokio::time::Instant::now() + ADMISSION_HANDOVER_WAIT;
    loop {
        match admission_runtime.admit_new() {
            Err(SessionAdmissionError::SessionAlreadyActive)
                if tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            other => return other,
        }
    }
}

/// Close frame carrying a human-readable reason so the client can surface WHY
/// the host aborted (a bare `Close(None)` reads as a cryptic protocol error).
/// The desk privacy a joined console's hello says: the desk as it is when
/// the stream subscribed to its changes (marked seen, so only a later
/// change wakes the stream). A loss already waiting is left for the stream
/// to end the attachment on.
fn desk_for_hello(
    updates: Option<&mut crate::session::launcher::ConsoleDeskUpdates>,
) -> Option<arcen_session::console_session::desk_privacy::DeskPrivacyStatus> {
    let updates = updates?;
    let now = *updates.borrow_and_update();
    if now.lost.is_some() {
        updates.mark_changed();
    }
    now.status
}

/// What a change of a joined console's desk means for its Deck.
#[derive(Debug, PartialEq, Eq)]
enum DeskChange {
    /// Nothing the Deck has not been told.
    Unchanged,
    /// The desk keeps a different part private: `desk_privacy_update`.
    Tell(arcen_session::console_session::desk_privacy::DeskPrivacyStatus),
    /// A required desk is no longer private: the attachment ends with the
    /// shared reason.
    End(arcen_session::console_session::desk_privacy::DeskPrivacyRefusal),
}

fn desk_change(
    now: crate::session::launcher::ConsoleDeskNow,
    told: &mut Option<arcen_session::console_session::desk_privacy::DeskPrivacyStatus>,
) -> DeskChange {
    if let Some(cause) = now.lost {
        return DeskChange::End(cause);
    }
    match now.status {
        Some(status) if *told != Some(status) => {
            *told = Some(status);
            DeskChange::Tell(status)
        }
        _ => DeskChange::Unchanged,
    }
}

pub(super) fn close_with_reason(reason: &str) -> Message {
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    // Close reasons ride in the control frame; keep them comfortably under the
    // 125-byte control-payload limit (2 bytes are the close code).
    let mut reason = reason.to_string();
    let mut cut = 120.min(reason.len());
    while !reason.is_char_boundary(cut) {
        cut -= 1;
    }
    reason.truncate(cut);
    Message::Close(Some(CloseFrame {
        code: CloseCode::Error,
        reason: reason.into(),
    }))
}

fn capenc_start_close_reason(error: &capenc::CapencStartError) -> &'static str {
    match error {
        capenc::CapencStartError::PipelineRefused(reason) => reason,
        capenc::CapencStartError::InvalidConfig(_)
        | capenc::CapencStartError::Spawn(_)
        | capenc::CapencStartError::BackendUnavailable(_)
        | capenc::CapencStartError::ReadyProtocol(_)
        | capenc::CapencStartError::ExitedBeforeReady(_)
        | capenc::CapencStartError::ReadyTimeout => CAPTURE_ENCODER_INIT_FAILED,
    }
}

fn multi_capenc_start_close_reason(error: &multi_capenc::MultiCapencStartError) -> &'static str {
    match error {
        multi_capenc::MultiCapencStartError::PipelineStartFailed { source, .. } => {
            capenc_start_close_reason(source)
        }
        multi_capenc::MultiCapencStartError::CarrierNotYetEnabled
        | multi_capenc::MultiCapencStartError::InvalidConfig(_) => CAPTURE_ENCODER_INIT_FAILED,
    }
}

async fn send_critical_control_with_timeout<S>(
    sink: &mut S,
    message: Message,
    kind: &'static str,
    timeout: Duration,
) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    if matches!(message, Message::Close(_)) {
        super::setup_watch::note_close(kind);
    }
    send_ws_with_timeout(sink, message, kind, timeout).await
}

async fn send_ws_with_timeout<S>(
    sink: &mut S,
    message: Message,
    kind: &'static str,
    timeout: Duration,
) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    match tokio::time::timeout(timeout, sink.send(message)).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            warn!(target: NET, %error, kind, "WebSocket send failed");
            false
        }
        Err(_) => {
            warn!(target: NET, kind, "WebSocket send timed out");
            false
        }
    }
}

async fn next_with_liveness<R>(
    stream: &mut R,
    timeout: Duration,
) -> Result<
    Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    tokio::time::error::Elapsed,
>
where
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    tokio::time::timeout(timeout, stream.next()).await
}

/// The next Deck message for the dispatcher: from the control lane, or
/// forwarded from the bulk lane. Tagged with the lane it arrived on. Ends
/// when the control lane ends; a closed bulk forwarder is simply dropped.
async fn next_deck_message<R>(
    stream: &mut R,
    bulk: &mut Option<mpsc::Receiver<Message>>,
    timeout: Duration,
) -> Result<
    Option<(
        arcen_protocol::lanes::LaneRole,
        Result<Message, tokio_tungstenite::tungstenite::Error>,
    )>,
    tokio::time::error::Elapsed,
>
where
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    tokio::time::timeout(timeout, async {
        loop {
            tokio::select! {
                biased;
                message = stream.next() => {
                    return message.map(|message| (arcen_protocol::lanes::LaneRole::Control, message));
                }
                message = async {
                    match bulk.as_mut() {
                        Some(receiver) => receiver.recv().await,
                        None => std::future::pending().await,
                    }
                } => match message {
                    Some(message) => {
                        return Some((arcen_protocol::lanes::LaneRole::BulkAux, Ok(message)));
                    }
                    None => *bulk = None,
                },
            }
        }
    })
    .await
}

/// The lane a Deck message belongs on, or `None` for transport-level
/// messages (ping, pong, close) that belong to whichever lane carries them.
fn deck_message_lane(message: &Message) -> Option<arcen_protocol::lanes::LaneRole> {
    match message {
        Message::Text(text) => Some(arcen_protocol::lanes::lane_for_session_text(text)),
        Message::Binary(bytes) => Some(
            arcen_protocol::lanes::lane_for_binary_message(bytes)
                .unwrap_or(arcen_protocol::lanes::LaneRole::Control),
        ),
        Message::Ping(_) | Message::Pong(_) | Message::Close(_) | Message::Frame(_) => None,
    }
}

async fn send_auth_result<S>(sink: &mut S, success: bool, message: &str) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_auth_result_with_resume(sink, success, message, None, None, false, None).await
}

/// Answers a signed-in Deck whose session this host will not start: an
/// unsuccessful `auth_result` with `session_setup_failed` and the refusal's
/// coded reason (`arcen_session::session_setup`).
async fn send_session_setup_refusal<S>(sink: &mut S, refusal: &SetupRefusal) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    match serde_json::to_string(&AuthResult::session_setup_refused(refusal.message())) {
        Ok(json) => send_critical_control(sink, Message::Text(json), "auth_result").await,
        Err(error) => {
            warn!(target: AUTH, %error, "failed to serialize auth_result");
            false
        }
    }
}

/// [`send_session_setup_refusal`], recorded as the sign-in's end.
async fn refuse_session_setup<S>(
    sink: &mut S,
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    remote_host: &str,
    refusal: &SetupRefusal,
) where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_session_setup_refusal(sink, refusal).await;
    emit_session_auth_fail(
        emitter,
        session_log_id,
        Some(remote_host),
        refusal.log_stage(),
        refusal.log_reason_class(),
    );
}

#[allow(clippy::too_many_arguments)]
async fn send_auth_result_with_resume<S>(
    sink: &mut S,
    success: bool,
    message: &str,
    resume_grant: Option<&arcen_identity::DirectResumeGrantToken>,
    resume_window_secs: Option<u32>,
    resumed: bool,
    error_code: Option<ResumeErrorCode>,
) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_auth_result_with_resume_timeout(
        sink,
        success,
        message,
        resume_grant,
        resume_window_secs,
        resumed,
        error_code,
        CRITICAL_CONTROL_TIMEOUT,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_auth_result_with_resume_timeout<S>(
    sink: &mut S,
    success: bool,
    message: &str,
    resume_grant: Option<&arcen_identity::DirectResumeGrantToken>,
    resume_window_secs: Option<u32>,
    resumed: bool,
    error_code: Option<ResumeErrorCode>,
    timeout: Duration,
) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let result = AuthResult {
        msg_type: AUTH_RESULT.to_string(),
        success,
        message: message.to_string(),
        resume_grant: resume_grant.map(|grant| grant.expose_for_transport().to_string()),
        resume_window_secs,
        resumed,
        error_code,
        session_setup_failed: false,
    };
    match serde_json::to_string(&result) {
        Ok(json) => {
            send_critical_control_with_timeout(sink, Message::Text(json), "auth_result", timeout)
                .await
        }
        Err(error) => {
            warn!(target: AUTH, %error, "failed to serialize auth_result");
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_successor_auth_result_or_drain<S>(
    sink: &mut S,
    message: &str,
    successor_grant: &arcen_identity::DirectResumeGrantToken,
    window_secs: u32,
    resumed: bool,
    timeout: Duration,
    registry: &resume::ResumeRegistry,
    active_session_id: &ActiveHostSessionId,
) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    if send_auth_result_with_resume_timeout(
        sink,
        true,
        message,
        Some(successor_grant),
        Some(window_secs),
        resumed,
        None,
        timeout,
    )
    .await
    {
        return true;
    }
    if let Err(error) = registry.begin_drain(active_session_id) {
        tracing::error!(
            target: SESSION,
            ?error,
            "successor delivery failure could not drain resume authority"
        );
    }
    false
}

async fn send_resume_rejection<S>(sink: &mut S, message: &str, error_code: ResumeErrorCode) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_auth_result_with_resume(sink, false, message, None, None, false, Some(error_code)).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthenticationRoute {
    ResumeRegistry,
    Pam,
}

fn authentication_route(response: &AuthResponse) -> AuthenticationRoute {
    if response.method == AUTH_METHOD_RESUME {
        AuthenticationRoute::ResumeRegistry
    } else {
        AuthenticationRoute::Pam
    }
}

fn clear_resume_secrets(response: &mut AuthResponse) {
    response.credential.zeroize();
    if let Some(holder_nonce) = &mut response.resume_holder_nonce {
        holder_nonce.zeroize();
    }
    if let Some(grant) = &mut response.resume_grant {
        grant.zeroize();
    }
    response.resume_holder_nonce = None;
    response.resume_grant = None;
}

fn build_auth_request(
    disclaimer: Option<&PreparedDisclaimer>,
    resume_supported: bool,
    detached_resume: bool,
    multi_monitor_v1: Option<arcen_protocol::messages::AuthMultiMonitorOfferMsg>,
) -> AuthRequest {
    AuthRequest {
        msg_type: AUTH_REQUEST.to_string(),
        auth_methods: vec!["pam".to_string()],
        challenge: String::new(),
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

/// Builds this connection's `multi_monitor_v1` operator gate from `cfg`.
///
/// `cfg.multi_monitor.heads` (duplicate/unrecognized head rejection) and the
/// `cfg.encoder` vs. `cfg.multi_monitor.advertise_enabled` policy conflict
/// (`Auto`/`MediaFoundationHardware` cannot ever back an advertised offer)
/// are both already validated and rejected at CLI/config-load time (see
/// `cli::parse`'s end-of-parse `validate-config` checks), so a build
/// failure here should never happen in practice; it is still handled
/// defensively (fully disabled, logged once) rather than panicking, in case
/// a future hot-reload path ever bypasses that earlier validation.
fn multi_monitor_gate(cfg: &Config) -> multi_monitor::MultiMonitorGate {
    if cfg.desktop_provider == arcen_session::desktop_provider::DesktopProvider::Wayland {
        let virtual_outputs = cfg.multi_monitor_virtual_outputs();
        let gate = multi_monitor::MultiMonitorGate::wayland(
            &cfg.multi_monitor,
            cfg.resolved_multi_monitor_encoder(),
            virtual_outputs,
        );
        info!(
            target: SESSION,
            advertise_enabled = cfg.multi_monitor.advertise_enabled,
            backend = "virtual_outputs",
            output_mode = virtual_outputs.map_or("unqualified", |gate| gate.mode.token()),
            effective_max_monitors = virtual_outputs.map_or(0, |gate| gate.max_outputs),
            nvenc_session_limit = ?cfg.multi_monitor.nvenc_session_limit,
            allow_software_fallback = cfg.multi_monitor.allow_software_fallback,
            multi_monitor_encoder = ?cfg.resolved_multi_monitor_encoder(),
            reason = match virtual_outputs {
                None => "no valid Wayland qualification record",
                Some(gate) if !gate.serves_several() => {
                    "the qualification record proves one output; run `arcen-pier wayland qualify --write` to prove several"
                }
                Some(_) => "served",
            },
            "effective Linux multi-monitor admission policy"
        );
        return gate;
    }
    if cfg.joins_console() {
        // While a Deck that matches its layout is attached, the console's
        // own outputs take its monitors, one stream each (ADR 0025 §6). The
        // GPU's heads bound the offer; the launcher lays the plan on the
        // console's connected outputs, and a console with too few ends the
        // sign-in with the reason the Deck offers Primary Display Only for.
        let gate = multi_monitor::MultiMonitorGate::console(
            &cfg.multi_monitor,
            cfg.resolved_multi_monitor_encoder(),
        )
        .unwrap_or_else(|error| {
            warn!(
                target: SESSION,
                %error,
                "multi_monitor_v1 head configuration is invalid; the console's monitors are served as one picture"
            );
            multi_monitor::MultiMonitorGate::disabled()
        });
        info!(
            target: SESSION,
            backend = "console_outputs",
            advertise_enabled = gate.advertise_enabled,
            heads = ?gate.inventory.as_ref().map(|inventory| inventory.len()),
            multi_monitor_encoder = ?cfg.resolved_multi_monitor_encoder(),
            "effective Linux multi-monitor admission policy: a Deck's layout is laid on the console's outputs"
        );
        return gate;
    }
    let gate = multi_monitor::MultiMonitorGate::from_config(
        &cfg.multi_monitor,
        cfg.resolved_multi_monitor_encoder(),
    )
    .unwrap_or_else(
        |error| {
            warn!(
                target: SESSION,
                %error,
                "multi_monitor_v1 head configuration is invalid; disabling advertisement for this connection"
            );
            multi_monitor::MultiMonitorGate::disabled()
        },
    );
    info!(
        target: SESSION,
        advertise_enabled = cfg.multi_monitor.advertise_enabled,
        configured_heads = cfg.multi_monitor.heads.len(),
        effective_max_monitors = gate.inventory.as_ref().map_or(0, |inventory| inventory.len()),
        nvenc_session_limit = ?cfg.multi_monitor.nvenc_session_limit,
        nvenc_capacity_policy = if cfg.multi_monitor.nvenc_session_limit.is_some() {
            "operator_ceiling_then_runtime_probe"
        } else {
            "runtime_probe"
        },
        allow_software_fallback = cfg.multi_monitor.allow_software_fallback,
        configured_encoder = ?cfg.encoder,
        multi_monitor_encoder = ?cfg.resolved_multi_monitor_encoder(),
        "effective Linux multi-monitor admission policy"
    );
    gate
}

/// A joined console's multi-monitor offer and plan come from the
/// console's live X server, read for each connection (ADR 0025 §6): the
/// outputs that can take a monitor, or, on a desktop another product owns,
/// the outputs it shows now. A probe X server cannot run while another
/// holds the GPU, and outputs change after the Pier started (a GDM restart,
/// another product's server). Without a console X server the start-time
/// heads stay (a host whose login session Arcen starts itself).
async fn with_live_console_heads(cfg: Arc<Config>) -> Arc<Config> {
    if !cfg.joins_console() || !cfg.multi_monitor.advertise_enabled {
        return cfg;
    }
    match cached_live_console().await {
        Ok(live) => {
            info!(
                target: SESSION,
                session_id = %live.session_id,
                origin = live.origin.token(),
                outputs = ?live.outputs,
                monitors = live.monitors,
                "console outputs read from the console's X server for this sign-in"
            );
            let mut config = (*cfg).clone();
            // The discovered names, so a plan built on this inventory never
            // names a head the board lacks.
            config.multi_monitor.heads = arcen_outputs::console_layout::console_inventory_heads(
                live.monitors,
                &cfg.multi_monitor.gpu_heads,
            );
            Arc::new(config)
        }
        Err(error) => {
            info!(
                target: SESSION,
                %error,
                start_time_heads = ?cfg.multi_monitor.heads,
                "no console X server answers; the multi-monitor offer keeps the start-time heads"
            );
            cfg
        }
    }
}

/// The console's live outputs, read at most once per
/// [`LIVE_CONSOLE_REUSE`]: the read happens before a peer authenticates, so
/// any number of connections costs one read per period.
async fn cached_live_console() -> Result<crate::session::console_layout::LiveConsole, String> {
    type Cached = (
        Instant,
        Result<crate::session::console_layout::LiveConsole, String>,
    );
    static LAST: tokio::sync::Mutex<Option<Cached>> = tokio::sync::Mutex::const_new(None);
    let mut last = LAST.lock().await;
    if let Some((at, result)) = last.as_ref() {
        if at.elapsed() < LIVE_CONSOLE_REUSE {
            return result.clone();
        }
    }
    let result = crate::session::console_layout::live_console().await;
    *last = Some((Instant::now(), result.clone()));
    result
}

/// How long one reading of the console's live outputs is reused.
const LIVE_CONSOLE_REUSE: Duration = Duration::from_secs(5);

struct AuthenticatedConnection {
    response: AuthResponse,
    display_plan: auth::SessionDisplayPlan,
    multi_monitor_outcome: multi_monitor::MultiMonitorOutcome,
    launcher: AuthenticatedLauncher,
    session_config: Config,
}

/// A joined console's outputs are asked for the refresh each monitor's
/// served rate needs (`cli::xorg_head_refresh_hz`: twice the rate where an
/// output can run it), not the Deck display's own: a 30 Hz Deck display's
/// monitor gets a 60 Hz head, so the desktop's animations are not held at
/// 30 Hz. The console's mode nearest to that is taken; what it really runs
/// at caps the served rate (`console_refresh_caps`). Other plans keep their
/// requested refresh.
fn with_console_head_refresh(
    cfg: &Config,
    mut plan: crate::display::topology::LinuxTopologyPlan,
) -> crate::display::topology::LinuxTopologyPlan {
    if plan.backend != crate::display::topology::LinuxTopologyBackend::ConsoleOutputs {
        return plan;
    }
    for monitor in &mut plan.monitors {
        let refresh_hz = crate::cli::xorg_head_refresh_hz(
            monitor.width,
            monitor.height,
            cfg.monitor_fps(&monitor.client_display_id),
            monitor.refresh_hz,
        );
        if refresh_hz != monitor.refresh_hz {
            info!(
                target: SESSION,
                client_display_id = %monitor.client_display_id,
                display_refresh_hz = monitor.refresh_hz,
                refresh_hz,
                "a console head is asked for the paced refresh of its monitor's served rate"
            );
            monitor.refresh_hz = refresh_hz;
        }
    }
    plan
}

/// `cfg` capped by what a joined console's outputs refresh at
/// (`Config::capture_refresh_caps`), read from its X server now (after the
/// launcher applied any layout): each monitor of a console multi-monitor
/// plan by the output that shows it (by name for a console shown as it is,
/// else by RandR order, the order the launcher lays the plan out in), a
/// single stream by the primary output (else the fastest). Unreadable
/// outputs leave `cfg` as it is, and say so.
async fn console_refresh_caps(cfg: Arc<Config>, lease: &SessionLease) -> Arc<Config> {
    use crate::cli::CaptureRefreshCap;
    use crate::display::topology::LinuxTopologyBackend;
    let shown = match crate::session::console_layout::shown_outputs(
        &lease.metadata.session_id,
        lease.metadata.uid,
    )
    .await
    {
        Ok(shown) => shown,
        Err(error) => {
            warn!(
                target: SESSION,
                %error,
                "the console's outputs could not be read; the served rate is not capped by their refresh"
            );
            return cfg;
        }
    };
    let refresh_hz = |output: &arcen_outputs::console_layout::ShownOutput| {
        (output.refresh_mhz > 0).then(|| output.refresh_mhz.saturating_add(500) / 1000)
    };
    let caps: Vec<CaptureRefreshCap> = match lease
        .metadata
        .multi_monitor_plan
        .as_ref()
        .filter(|plan| plan.backend == LinuxTopologyBackend::ConsoleOutputs)
    {
        Some(plan) => plan
            .monitors
            .iter()
            .enumerate()
            .filter_map(|(index, monitor)| {
                let output = match lease.metadata.console_shown_outputs.as_ref() {
                    Some(names) => names
                        .get(index)
                        .and_then(|name| shown.iter().find(|output| &output.name == name)),
                    None => shown.get(index),
                }?;
                Some(CaptureRefreshCap {
                    client_display_id: Some(monitor.client_display_id.clone()),
                    refresh_hz: refresh_hz(output)?.max(1),
                })
            })
            .collect(),
        None => shown
            .iter()
            .find(|output| output.primary)
            .and_then(refresh_hz)
            .or_else(|| shown.iter().filter_map(refresh_hz).max())
            .map(|refresh_hz| CaptureRefreshCap {
                client_display_id: None,
                refresh_hz: refresh_hz.max(1),
            })
            .into_iter()
            .collect(),
    };
    info!(
        target: SESSION,
        outputs = ?shown
            .iter()
            .map(|output| format!("{}@{}mHz", output.name, output.refresh_mhz))
            .collect::<Vec<_>>(),
        caps = ?caps,
        "a joined console is served no faster than its outputs refresh"
    );
    Arc::new((*cfg).clone().with_capture_refresh_caps(caps))
}

/// Each monitor's own rate in a committed multi-monitor plan
/// (`Config::monitor_fps`). A dedicated multi-head Xorg desktop's heads run
/// the driver's default mode (`nvidia-auto-select`, which planning does not
/// fit to a refresh), so no monitor there is promised more than
/// [`crate::display::topology::DEDICATED_XORG_HEAD_REFRESH_HZ`].
fn monitor_rates(
    cfg: &Config,
    plan: &crate::display::topology::LinuxTopologyPlan,
) -> Vec<(String, u32)> {
    use crate::display::topology::{LinuxTopologyBackend, DEDICATED_XORG_HEAD_REFRESH_HZ};
    plan.monitors
        .iter()
        .map(|monitor| {
            let rate = cfg.monitor_frame_rate(&monitor.client_display_id);
            let rate = if plan.backend == LinuxTopologyBackend::DedicatedXorg {
                rate.narrow(
                    DEDICATED_XORG_HEAD_REFRESH_HZ,
                    arcen_media::video::FrameRateBasis::CaptureSource,
                )
            } else {
                rate
            };
            info!(
                target: SESSION,
                client_display_id = %monitor.client_display_id,
                fps = rate.fps,
                display_refresh_hz = ?rate.display_refresh_hz,
                fps_basis = rate.basis.token(),
                "monitor frame rate"
            );
            (monitor.client_display_id.clone(), rate.fps)
        })
        .collect()
}

fn config_with_initial_video_request(
    config: &Config,
    response: &AuthResponse,
) -> Result<Config, String> {
    config_with_initial_video_request_as(config, response, true)
}

/// [`config_with_initial_video_request`] for a session served as
/// `multi_monitor` (a committed multi-monitor plan: the rate follows the
/// fastest requested display, and each monitor its own) or as one stream
/// (the rate follows the display that shows it).
fn config_with_initial_video_request_as(
    config: &Config,
    response: &AuthResponse,
    multi_monitor: bool,
) -> Result<Config, String> {
    let mut resolved = config.clone();
    resolved.deck_display_refresh_hz = if multi_monitor {
        response.display_refresh_hz()
    } else {
        response.stream_display_refresh_hz()
    };
    resolved.deck_monitor_refresh_hz = if multi_monitor {
        response.monitor_display_refreshes()
    } else {
        Vec::new()
    };
    if let Some(request) = response.initial_video.as_ref() {
        resolved.apply_initial_video_request(request)?;
    }
    resolved.deck_refine = response.lossless_refine_v1.clone();
    resolved.deck_canvas = response.canvas_v1.clone();
    Ok(resolved)
}

/// Once the desktop is chosen, asks capenc which codecs NVENC lists on its
/// capture GPU (`capenc::nvenc_codecs`, once per GPU in this process) and
/// moves this sign-in to the codec its request resolves to among them, so
/// Auto on a GPU without an AV1 encoder starts with HEVC instead of failing
/// AV1 first (#555). `base` is the configuration the request was first
/// resolved against. Without an answer nothing changes: the encoder's own
/// fallback decides, as before.
async fn measure_capture_gpu_codecs(
    base: &Config,
    response: &AuthResponse,
    lease: &crate::session::lifecycle::SessionLease,
    session_log_id: &CorrelationId,
    session: &mut Config,
) {
    let Some(request) = response.initial_video.as_ref() else {
        return;
    };
    if session.session_encoder() == EncoderRequest::SoftwareH264
        || session.codec_pinned
        || session.variant_pinned
    {
        return;
    }
    let Some(binary) = session.resolve_capenc_binary() else {
        return;
    };
    let Some(probe) = nvenc_probe_config(
        session,
        binary,
        &lease.execution,
        lease.metadata.wayland.as_ref(),
        session_log_id,
    ) else {
        info!(
            target: CAPENC,
            "the Wayland hand-off names no encoder GPU; the NVENC codec probe is skipped and the encoder's own fallback decides"
        );
        return;
    };
    let started = std::time::Instant::now();
    let found = match capenc::nvenc_codecs(&probe).await {
        Ok(found) => found,
        Err(error) => {
            info!(
                target: CAPENC,
                %error,
                took_ms = started.elapsed().as_millis(),
                "NVENC codec probe did not answer; the encoder's own fallback decides"
            );
            return;
        }
    };
    info!(
        target: CAPENC,
        gpu = found.gpu.as_deref().unwrap_or("unknown"),
        codecs = %found
            .codecs
            .iter()
            .map(|codec| codec.token())
            .collect::<Vec<_>>()
            .join(","),
        cached = found.cached,
        took_ms = started.elapsed().as_millis(),
        "NVENC encoder codecs on the capture GPU"
    );
    let Some((unmeasured, codec, chroma)) =
        base.hardware_codec_choice(request, arcen_media::CodecSet::from_slice(&found.codecs))
    else {
        return;
    };
    // Only the host's own first choice moves; a codec another rule already
    // changed for this session stays.
    if session.codec == unmeasured.token() {
        info!(
            target: CAPENC,
            requested_codec = %session.codec,
            selected_codec = codec.token(),
            "the capture GPU's NVENC does not list the requested codec; starting with the next codec instead"
        );
        session.codec = codec.token().to_string();
        session.chroma = chroma.token().to_string();
    }
}

/// The capenc configuration the NVENC codec probe of a desktop runs with:
/// the session's own `execution` context with the hand-off its capture is
/// given (`wayland`, for a Wayland desktop), so the probe opens exactly the GPU the capture will. A Wayland
/// session's encoder GPU arrives only with its capture hand-off
/// ([`follow_wayland_outputs`]); when that hand-off names none (and no
/// operator CUDA device does), which GPU capture will use is not known, so
/// there is no probe (`None`).
fn nvenc_probe_config(
    session: &Config,
    binary: std::path::PathBuf,
    execution: &crate::session::identity::UserExecution,
    wayland: Option<&crate::session::wayland::WaylandAgentReady>,
    session_log_id: &CorrelationId,
) -> Option<capenc::CapencConfig> {
    let mut execution = execution.clone();
    if let Some(ready) = wayland {
        follow_wayland_outputs(&mut execution, ready, None);
    }
    let probe = session.capenc_config(
        binary,
        Some(execution),
        session_log_id.clone(),
        arcen_protocol::messages::CursorMode::Local,
    );
    if wayland.is_some() && capenc::named_capture_gpu(&probe).is_none() {
        return None;
    }
    Some(probe)
}

/// The session configuration of a sign-in attached to a dedicated Xorg
/// desktop of `depth`, resolved again from its request: a plan deeper than
/// the desktop is served visibly as Auto.
fn config_on_attached_desktop(
    config: &Config,
    response: &AuthResponse,
    depth: arcen_media::video::DesktopDepth,
    multi_monitor: bool,
) -> Result<Config, String> {
    let mut attached = config.clone();
    attached.attached_desktop_depth = Some(depth);
    config_with_initial_video_request_as(&attached, response, multi_monitor)
}

/// The session configuration of a sign-in attached to a headless Wayland
/// desktop composed in `composition`, resolved again from its request: a
/// ten-bit plan on an SDR-composed desktop is served visibly as Auto.
fn config_on_attached_wayland_desktop(
    config: &Config,
    response: &AuthResponse,
    composition: arcen_media::video::compositor_fidelity::DesktopComposition,
    multi_monitor: bool,
) -> Result<Config, String> {
    let mut attached = config.clone();
    attached.attached_wayland_composition = Some(composition);
    config_with_initial_video_request_as(&attached, response, multi_monitor)
}

/// The session configuration a sign-in whose Wayland multi-monitor
/// topology was planned resolves to when it asked for a wide contract
/// (Grading or HDR): resolved again with [`Config::wayland_multi_output`],
/// which serves it as Auto. `None` when nothing changes.
fn wayland_multi_output_config(
    config: &Config,
    response: &AuthResponse,
    outcome: &multi_monitor::MultiMonitorOutcome,
) -> Option<Result<Config, String>> {
    let multi_output = matches!(
        outcome,
        multi_monitor::MultiMonitorOutcome::Planned { plan, .. }
            if plan.backend == crate::display::topology::LinuxTopologyBackend::VirtualOutputs
    );
    let wide = multi_output
        && config_with_initial_video_request(config, response).is_ok_and(|resolved| {
            matches!(
                resolved.requested_pipeline,
                Some(arcen_media::video::PipelineId::Grading | arcen_media::video::PipelineId::Hdr)
            )
        });
    wide.then(|| {
        let mut multi = config.clone();
        multi.wayland_multi_output = true;
        config_with_initial_video_request(&multi, response)
    })
}

/// Whether the Deck asked for Grading or HDR (named, or a colour-fidelity
/// request the Pier reads as one, as its fallbacks do) and this sign-in
/// resolved to a 4:2:0 stream instead (a Wayland desktop that proves no
/// wide composition, or proves it for one output only): a Deck marks every
/// display full-colour (4:4:4) for those presets, so those marks went with
/// the preset.
fn wide_preset_served_narrower(response: &AuthResponse, session_config: &Config) -> bool {
    let wide = response
        .initial_video
        .as_ref()
        .and_then(|request| arcen_media::video::resolve_client_video_request(request).ok())
        .is_some_and(|request| {
            matches!(
                request.pipeline,
                Some(arcen_media::video::PipelineId::Grading | arcen_media::video::PipelineId::Hdr)
            )
        });
    wide && session_config.chroma != "yuv444"
}

/// The chroma the session's resolved contract serves.
fn served_chroma(config: &Config) -> ChromaSubsampling {
    if config.wire_yuv444() {
        ChromaSubsampling::Yuv444
    } else {
        ChromaSubsampling::Yuv420
    }
}

/// The planned topology of a Grading or HDR request served as a 4:2:0
/// stream ([`wide_preset_served_narrower`]): each display the Deck marked
/// full-colour for the preset takes the host default. Left as they were,
/// the session was refused for "full-color 4:4:4" or, once the multi-output
/// fallback had run, the encoder admission planned 4:4:4 on the Auto
/// capture path and closed the session ("encoder capacity admission
/// rejected") instead of serving it visibly as Auto.
fn without_wide_full_color_requirement(
    outcome: multi_monitor::MultiMonitorOutcome,
    session_log_id: &CorrelationId,
) -> multi_monitor::MultiMonitorOutcome {
    let multi_monitor::MultiMonitorOutcome::Planned { plan, carrier } = outcome else {
        return outcome;
    };
    let (plan, relaxed) =
        multi_monitor::plan_under_served_contract(&plan, ChromaSubsampling::Yuv420);
    if relaxed > 0 {
        info!(
            target: AUTH,
            sid = %session_log_id,
            displays = relaxed,
            "Grading or HDR is served as a 4:2:0 stream here: the displays marked full-colour for it take the host default"
        );
    }
    multi_monitor::MultiMonitorOutcome::Planned { plan, carrier }
}

#[derive(Debug)]
struct AcknowledgedDisclaimer {
    disclaimer: Arc<PreparedDisclaimer>,
    accepted_at: u64,
}

fn validated_requested_timezone(cfg: &Config, response: &AuthResponse) -> Option<IanaTimeZone> {
    if cfg.auth_mode != AuthMode::Pam || !cfg.timezone_redirection {
        return None;
    }
    let Some(requested) = response.timezone.as_deref() else {
        warn!(
            target: SESSION,
            "timezone redirection enabled but client timezone is absent; continuing without redirection"
        );
        return None;
    };
    match validate_zoneinfo_timezone(&cfg.zoneinfo_root, requested) {
        Ok(timezone) => Some(timezone),
        Err(error) => {
            warn!(
                target: SESSION,
                %error,
                "client timezone failed host zoneinfo validation; continuing without redirection"
            );
            None
        }
    }
}

fn resolve_session_log_id(value: Option<&str>) -> Result<(CorrelationId, bool), String> {
    if let Some(value) = value {
        if let Ok(id) = CorrelationId::parse_uuid(value) {
            return Ok((id, false));
        }
    }
    Ok((fallback_session_log_id()?, true))
}

fn fallback_session_log_id() -> Result<CorrelationId, String> {
    let mut bytes = [0_u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| format!("generate session log id fallback: {error}"))?;
    Ok(CorrelationId::from_uuid_v4_bytes(bytes))
}

/// Emits `SESSION_AUTH_FAIL` (1101) at one final PAM/validation/timeout
/// refusal boundary. Never carries the client's username, credential, or a
/// raw PAM/transport error string in structured `fields` — the claimed
/// username is never authenticated at this boundary, so top-level `user`
/// always stays `None` here. `peer_addr`, unlike identity, is a transport
/// fact known regardless of auth outcome, so it is still supplied when the
/// caller has one.
fn emit_session_auth_fail(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    peer_addr: Option<&str>,
    stage: &'static str,
    reason_class: &'static str,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert("auth_method", FieldValue::String("pam".to_string()));
    let _ = fields.insert("stage", FieldValue::String(stage.to_string()));
    let _ = fields.insert("reason_class", FieldValue::String(reason_class.to_string()));
    let context =
        emitter.session_context(session_log_id, None, peer_addr.map(str::to_string), None);
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::SessionAuthFail,
        context,
        fields,
    );
    super::setup_watch::settled();
}

/// Emits `SESSION_AUTH_OK` (1100) once PAM, uid/gid bind, and logind
/// graphical-session readiness are all confirmed. Carries the now-
/// authenticated top-level `user` and the connection's `peer_addr`; the
/// nested `fields` set never repeats identity.
fn emit_session_auth_ok(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    user: &str,
    peer_addr: Option<&str>,
    os_session_id: Option<i64>,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert("auth_method", FieldValue::String("pam".to_string()));
    let _ = fields.insert(
        "identity_binding",
        FieldValue::String("uid_gid_logind_bound".to_string()),
    );
    if let Some(os_session_id) = os_session_id {
        let _ = fields.insert("os_session_id", FieldValue::Integer(os_session_id));
    }
    let context = emitter.session_context(
        session_log_id,
        Some(user.to_string()),
        peer_addr.map(str::to_string),
        None,
    );
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::SessionAuthOk,
        context,
        fields,
    );
}

/// The connecting Deck's build, as its hello advertises it, for the log.
fn peer_deck_build(hello: &ClientHelloMsg) -> String {
    match hello.build_identity() {
        Ok(Some(identity)) => format!(
            "{} {} build {} rev {} ({}, {}, {})",
            identity.product,
            identity.version,
            identity.build_id,
            identity.source_revision,
            identity.build_profile,
            identity.feature_profile,
            identity
                .signing_state
                .as_deref()
                .unwrap_or("signing unknown"),
        ),
        Ok(None) => "not advertised".to_string(),
        Err(_) => "malformed build identity".to_string(),
    }
}

/// Safe, closed reason-class mapping for [`LauncherError`]. Never carries
/// its `Display` text (which may include raw PAM/child diagnostics) into a
/// native lifecycle event.
/// Says at start when SSSD's Active Directory Group Policy access control
/// would not weigh one of Arcen's sign-in services as an interactive logon
/// (domain accounts are then refused), and when Arcen's SSSD snippet is
/// missing or shadows a later change to a domain's own list.
#[cfg(target_os = "linux")]
fn warn_unweighed_domain_logons(pam_service: &str) {
    use arcen_session::console_session::domain_logon::{
        domain_logons, drop_in_is_current, DomainLogon,
    };
    let files = crate::session::console::sssd_files();
    let arcen_services = [
        arcen_session::console_session::greeter_token::PAM_SERVICE,
        arcen_session::console_session::login_session::PAM_SERVICE,
    ];
    if !drop_in_is_current(&files, &arcen_services) {
        warn!(
            target: SESSION,
            "Arcen's SSSD snippet (/etc/sssd/conf.d/90-arcen-interactive-logon.conf) is missing or no longer matches the domains' own ad_gpo_map_interactive lists; rerun the installer"
        );
    }
    for service in std::iter::once(pam_service).chain(arcen_services) {
        for (domain, logon) in domain_logons(&files, service) {
            let refused = match &logon {
                DomainLogon::Unmapped { .. } | DomainLogon::RemovedByAdministrator => true,
                DomainLogon::MappedByAdministrator { map } => map == "ad_gpo_map_deny",
                DomainLogon::NotGpo | DomainLogon::Interactive => false,
            };
            if refused {
                warn!(
                    target: SESSION,
                    %domain,
                    pam_service = service,
                    decision = ?logon,
                    "SSSD's Active Directory Group Policy access control does not weigh this sign-in service as an interactive logon; domain accounts are refused (rerun the installer, or map it in ad_gpo_map_interactive)"
                );
            }
        }
    }
}

/// What a Deck is told when a sign-in is refused at authentication: the
/// same words for a wrong password and for an account the host's policy
/// does not let sign in here, so the answer never confirms a password.
const AUTH_FAILED_REASON: &str = "Authentication failed: wrong user name or password, or this account may not sign in at this workstation.";

fn launcher_error_reason_class(error: &LauncherError) -> &'static str {
    match error {
        LauncherError::BinaryUnavailable => "binary_unavailable",
        LauncherError::Rejected => "rejected",
        LauncherError::AuthUnavailable => "auth_unavailable",
        LauncherError::Protocol => "protocol_error",
        LauncherError::Timeout => "timeout",
        LauncherError::Io(_) => "io_error",
        LauncherError::Identity(_) => "identity_invalid",
        LauncherError::Agent(_) => "agent_error",
        LauncherError::PamInitialization => "pam_init_failed",
        LauncherError::PamSession => "pam_session_failed",
        LauncherError::LogindSession => "logind_session_missing",
        LauncherError::RootRequired => "root_required",
        LauncherError::XorgConfig => "xorg_config_invalid",
        LauncherError::XorgStart => "xorg_start_failed",
        LauncherError::XorgVerify => "xorg_verify_failed",
        LauncherError::XorgRelease => "xorg_release_failed",
        LauncherError::LogindActivation => "logind_activation_failed",
        LauncherError::SeatOccupied => "seat_occupied",
        LauncherError::SeatOccupiedOtherProduct(_) => "seat_occupied_other_product",
        LauncherError::Console(reason) => reason.token(),
        LauncherError::LogindUnlock => "logind_unlock_failed",
        LauncherError::Deskside => "deskside_refused",
        LauncherError::WaylandUnavailable => "wayland_unavailable",
        LauncherError::WaylandStart => "wayland_start_failed",
        LauncherError::LocalPlaybackRefused => "local_playback_refused",
        LauncherError::WaylandRelease => "wayland_release_failed",
        LauncherError::SelinuxContext => "selinux_context_refused",
        LauncherError::PolkitUnprotected(reason) => reason.token(),
        LauncherError::NativeSeatUnavailable(_) => "native_seat_unavailable",
    }
}

/// Records why an authenticated sign-in got no desktop, at every logging
/// profile: `SESSION_AUTH_FAIL` (stage `desktop`) with the closed reason
/// class, and an error line with the same class. A failure that left no
/// line in a `critical` log (field, 2026-11-16) cannot be diagnosed.
fn record_desktop_failure(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    remote_host: &str,
    username: &str,
    error: &LifecycleError,
) {
    let reason_class = match error {
        LifecycleError::Busy => DesktopBusyRefusal::PersistentSessionOwned.reason_class(),
        LifecycleError::Launcher(error) => launcher_error_reason_class(error),
        LifecycleError::TimezoneLease => "timezone_lease_failed",
        LifecycleError::ResumeAuthority => "resume_authority_failed",
        LifecycleError::NativeSessionChanged => "native_session_changed",
        LifecycleError::DisplayOwnership => "display_ownership_failed",
    };
    // The other remote-desktop service a refusal names, as the host
    // reported it: recorded at every log profile with the refusal.
    let service = match error {
        LifecycleError::Launcher(LauncherError::Console(notice)) => notice.service(),
        LifecycleError::Launcher(LauncherError::SeatOccupiedOtherProduct(service)) => {
            service.as_ref()
        }
        _ => None,
    };
    record_desktop_refusal(
        emitter,
        session_log_id,
        remote_host,
        username,
        reason_class,
        service,
    );
}

/// Records a sign-in refused because another Deck holds the session slot,
/// at every profile (ADR 0025 §11): `SESSION_HANDOVER` (`remote_busy`, an
/// Arcen client attached) for the authenticated account, and the desktop
/// failure (`session_busy`). A connection to a Pier that authenticates
/// nobody (`auth_mode` none, `authenticated` is `None`) is no sign-in: it
/// gets the error line only, never `SESSION_AUTH_FAIL`.
fn record_session_busy(
    emitter: &LifecycleEmitter,
    session_log_id: &CorrelationId,
    remote_host: &str,
    authenticated: Option<(&crate::session::identity::UserIdentity, bool)>,
) {
    use arcen_session::session_handover::{HandoverRefusal, RemoteClient};
    let refusal = HandoverRefusal::Busy(RemoteClient::Arcen);
    if let Some((identity, deck_switch)) = authenticated {
        super::account_switch::Requester {
            identity,
            session_log_id,
            remote_host,
            emitter,
            deck_switch,
        }
        .record(refusal.reason(), Some(RemoteClient::Arcen));
    }
    let reason_class = DesktopBusyRefusal::AnotherDeckAttached.reason_class();
    match authenticated {
        Some((identity, _)) => record_desktop_refusal(
            emitter,
            session_log_id.clone(),
            remote_host,
            identity.username.as_str(),
            reason_class,
            None,
        ),
        None => error!(
            target: SESSION,
            reason_class,
            "a connection without authentication got no desktop"
        ),
    }
}

/// The record of a sign-in that got no desktop: an error line and
/// `SESSION_AUTH_FAIL` (stage `desktop`) with the reason class, and the
/// other remote-desktop service the refusal names, if any.
fn record_desktop_refusal(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    remote_host: &str,
    username: &str,
    reason_class: &'static str,
    service: Option<&arcen_session::console_session::ForeignService>,
) {
    error!(
        target: SESSION,
        %username,
        reason_class,
        pam_service = service.and_then(|s| s.pam_service()).unwrap_or(""),
        unit = service.and_then(|s| s.unit()).unwrap_or(""),
        process = service.and_then(|s| s.process()).unwrap_or(""),
        "authenticated sign-in got no desktop"
    );
    emit_session_auth_fail(
        emitter,
        session_log_id,
        Some(remote_host),
        "desktop",
        reason_class,
    );
}

/// Records a connection that ended before its client sent a sign-in:
/// `SESSION_PREAUTH_END` (1110), never `SESSION_AUTH_FAIL`. Nothing was
/// checked; a Deck's connection test ends this way every time (#503).
/// `connection` is the QUIC connection, whose close reason says whether it
/// was a connection test, the client leaving, or a lost connection.
fn emit_session_preauth_end(
    emitter: &LifecycleEmitter,
    peer_addr: &str,
    stage: &'static str,
    connection: Option<&quinn::Connection>,
) {
    let end = arcen_transport::quic::preauth_end(
        connection
            .and_then(quinn::Connection::close_reason)
            .as_ref(),
    );
    let Some(fields) = arcen_telemetry::lifecycle_fields::session_preauth_end(stage, end) else {
        return;
    };
    let context = emitter.session_context(
        eventlog::random_correlation_id(),
        None,
        Some(peer_addr.to_owned()),
        None,
    );
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::SessionPreauthEnd,
        context,
        fields,
    );
    super::setup_watch::settled();
}

#[allow(clippy::too_many_arguments)] // Per-connection context threaded from `run_ws`.
async fn receive_auth_response<S>(
    socket: &mut S,
    cfg: &Config,
    resume_supported: bool,
    detached_resume: bool,
    emitter: &LifecycleEmitter,
    remote_host: &str,
    connection: Option<&quinn::Connection>,
) -> Result<(AuthResponse, CorrelationId), ()>
where
    S: futures_util::Sink<Message>
        + futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
    S::Error: std::fmt::Display,
{
    let multi_monitor_offer = multi_monitor::build_offer(&multi_monitor_gate(cfg));
    let request = build_auth_request(
        cfg.disclaimer.as_deref(),
        resume_supported,
        detached_resume,
        multi_monitor_offer,
    );
    let request_json = serde_json::to_string(&request).map_err(|error| {
        warn!(target: AUTH, %error, "failed to serialize auth_request");
    })?;
    if !send_critical_control(socket, Message::Text(request_json), "auth_request").await {
        emit_session_preauth_end(emitter, remote_host, "send_auth_request", connection);
        return Err(());
    }

    let auth_response_timeout = if cfg.disclaimer.is_some() {
        INTERACTIVE_AUTH_RESPONSE_TIMEOUT
    } else {
        AUTH_RESPONSE_TIMEOUT
    };
    let incoming = tokio::time::timeout(auth_response_timeout, socket.next())
        .await
        .map_err(|_| {
            warn!(target: AUTH, "timed out waiting for auth_response");
            emit_session_auth_fail(
                emitter,
                eventlog::random_correlation_id(),
                Some(remote_host),
                "await_auth_response",
                "timeout",
            );
        })?;
    // The auth response carries the password: wipe the frame once parsed.
    let text = match incoming {
        Some(Ok(Message::Text(text))) => Zeroizing::new(text),
        // A close record: the client left deliberately (a Deck that closed
        // its sign-in), not a protocol error.
        Some(Ok(Message::Close(_))) => {
            emit_session_preauth_end(emitter, remote_host, "await_auth_response", connection);
            return Err(());
        }
        Some(Ok(_)) => {
            warn!(target: AUTH, "expected text auth_response");
            send_auth_result(socket, false, "Authentication failed").await;
            emit_session_auth_fail(
                emitter,
                eventlog::random_correlation_id(),
                Some(remote_host),
                "await_auth_response",
                "protocol_error",
            );
            return Err(());
        }
        // Only the connection's own end is a departure; a lane that broke
        // while the connection stayed up (a partial, oversized or malformed
        // frame, a reset) is still a failed sign-in.
        Some(Err(error)) => {
            use crate::session::resume::{control_lane_end, ControlLaneEnd};
            let reason_class = match control_lane_end(&error) {
                Some(ControlLaneEnd::ConnectionLost) => {
                    debug!(
                        target: AUTH,
                        %error,
                        "connection ended while waiting for auth_response"
                    );
                    emit_session_preauth_end(
                        emitter,
                        remote_host,
                        "await_auth_response",
                        connection,
                    );
                    return Err(());
                }
                Some(ControlLaneEnd::Malformed) => "protocol_error",
                Some(ControlLaneEnd::Failed) | None => "transport_error",
            };
            warn!(
                target: AUTH,
                %error,
                reason_class,
                "control lane failed while waiting for auth_response"
            );
            emit_session_auth_fail(
                emitter,
                eventlog::random_correlation_id(),
                Some(remote_host),
                "await_auth_response",
                reason_class,
            );
            return Err(());
        }
        // The control lane ended cleanly: the client finished its side, or
        // closed the connection in order after everything it sent.
        None => {
            emit_session_preauth_end(emitter, remote_host, "await_auth_response", connection);
            return Err(());
        }
    };

    let mut response = match serde_json::from_str::<AuthResponse>(&text) {
        Ok(response) => response,
        Err(error) => {
            warn!(target: AUTH, %error, "invalid auth_response");
            send_auth_result(socket, false, "Authentication failed").await;
            emit_session_auth_fail(
                emitter,
                eventlog::random_correlation_id(),
                Some(remote_host),
                "parse_auth_response",
                "protocol_error",
            );
            return Err(());
        }
    };
    let (session_log_id, replaced) =
        match resolve_session_log_id(response.session_log_id.as_deref()) {
            Ok(resolved) => resolved,
            Err(error) => {
                warn!(target: SESSION, %error, "failed to resolve session log id");
                emit_session_auth_fail(
                    emitter,
                    eventlog::random_correlation_id(),
                    Some(remote_host),
                    "resolve_session_log_id",
                    "internal_error",
                );
                clear_resume_secrets(&mut response);
                return Err(());
            }
        };
    if replaced {
        warn!(
            target: SESSION,
            sid = %session_log_id,
            "client session log id was absent or invalid; generated host fallback"
        );
    }
    drop(text);
    Ok((response, session_log_id))
}

/// Moves the sign-in password out of `response` into a buffer wiped on drop,
/// leaving the response without it.
fn take_pam_credential(response: &mut AuthResponse) -> Zeroizing<String> {
    Zeroizing::new(std::mem::take(&mut response.credential))
}

async fn authenticate_pam_response<S>(
    sink: &mut S,
    cfg: &Config,
    pam_slots: Arc<Semaphore>,
    remote_host: &str,
    emitter: &LifecycleEmitter,
    mut response: AuthResponse,
    session_log_id: CorrelationId,
) -> Result<AuthenticatedConnection, ()>
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    // First: every refusal below drops the response, and the password must
    // not outlive it unwiped.
    let password = take_pam_credential(&mut response);
    let acknowledged_disclaimer =
        match validate_disclaimer_acknowledgment(cfg.disclaimer.clone(), &response) {
            Ok(acknowledged) => acknowledged,
            Err(reason_class) => {
                warn!(target: AUTH, "rejected disclaimer acknowledgment");
                send_auth_result(sink, false, "Authentication failed").await;
                emit_session_auth_fail(
                    emitter,
                    session_log_id,
                    Some(remote_host),
                    "validate_disclaimer",
                    reason_class,
                );
                return Err(());
            }
        };
    if let Err(error) = auth::validate_pam_request(&response, &password) {
        warn!(target: AUTH, %error, "rejected invalid PAM auth_response");
        send_auth_result(sink, false, "Authentication failed").await;
        emit_session_auth_fail(
            emitter,
            session_log_id,
            Some(remote_host),
            "validate_request",
            "invalid_request",
        );
        return Err(());
    }
    let display_plan = match auth::session_display_plan(&response) {
        Ok(plan) => plan,
        Err(error) => {
            warn!(target: AUTH, %error, "rejected unsupported client display request");
            send_auth_result(sink, false, &error).await;
            emit_session_auth_fail(
                emitter,
                session_log_id,
                Some(remote_host),
                "validate_display_request",
                "invalid_request",
            );
            return Err(());
        }
    };
    let username = response.username.clone();
    let throttle_attempt = match AUTH_THROTTLE.begin(
        arcen_session::auth_throttle::peer_address(remote_host),
        &username,
    ) {
        Ok(attempt) => attempt,
        Err(refusal) => {
            warn!(
                target: AUTH,
                peer = remote_host,
                retry_after_secs = refusal.retry_after.as_secs(),
                "sign-in refused without checking the password: too many recent failures"
            );
            send_auth_result(sink, false, THROTTLED_MESSAGE).await;
            emit_session_auth_fail(
                emitter,
                session_log_id,
                Some(remote_host),
                "throttle",
                "too_many_attempts",
            );
            return Err(());
        }
    };
    let pam_permit = match tokio::time::timeout(PAM_QUEUE_TIMEOUT, pam_slots.acquire_owned()).await
    {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => {
            warn!(target: AUTH, "PAM operation semaphore closed");
            send_auth_result(sink, false, SIGN_IN_SERVICE_UNAVAILABLE).await;
            emit_session_auth_fail(
                emitter,
                session_log_id,
                Some(remote_host),
                "acquire_pam_slot",
                "pam_unavailable",
            );
            return Err(());
        }
        Err(_) => {
            // Every PAM slot is held by a check that has not finished: the
            // sign-in service is not answering (#562).
            warn!(target: AUTH, "PAM operation capacity exhausted");
            send_auth_result(sink, false, SIGN_IN_SERVICE_UNAVAILABLE).await;
            emit_session_auth_fail(
                emitter,
                session_log_id,
                Some(remote_host),
                "acquire_pam_slot",
                "pam_busy",
            );
            return Err(());
        }
    };
    let launcher_binary = match cfg.resolve_session_launcher_binary() {
        Some(binary) => binary,
        None => {
            warn!(target: AUTH, "privileged session-launcher binary is unavailable");
            send_auth_result(sink, false, SIGN_IN_SERVICE_UNAVAILABLE).await;
            emit_session_auth_fail(
                emitter,
                session_log_id,
                Some(remote_host),
                "resolve_binaries",
                "binary_unavailable",
            );
            return Err(());
        }
    };
    let agent_binary = match cfg.resolve_session_agent_binary() {
        Some(binary) => binary,
        None => {
            warn!(target: AUTH, "session-agent binary is unavailable");
            send_auth_result(sink, false, SIGN_IN_SERVICE_UNAVAILABLE).await;
            emit_session_auth_fail(
                emitter,
                session_log_id,
                Some(remote_host),
                "resolve_binaries",
                "binary_unavailable",
            );
            return Err(());
        }
    };
    let launcher_config = LauncherConfig {
        binary: launcher_binary,
        pam_service: cfg.pam_service.clone(),
        display: cfg.session_display.clone(),
        gpu_head: cfg.session_gpu_head.clone(),
        gpu_heads: cfg.multi_monitor.gpu_heads.clone(),
        xorg_binary: cfg.xorg_bin.clone(),
        xorg_config_template: cfg.xorg_config_template.clone(),
        runtime_root: cfg.session_runtime_root.clone(),
        agent_binary,
        desktop: cfg.desktop_session.clone(),
        default_desktop: cfg.default_desktop.clone(),
        default_desktop_from: cfg.default_desktop_from.clone(),
        login_display: cfg.effective_login_display().display,
        deskside: cfg.deskside.clone(),
        desk_privacy: cfg.desk_privacy,
        provider: cfg.desktop_provider,
        x11_apps: cfg.wayland_x11_apps_enabled(),
        audio: crate::session::agent::AgentAudioArguments {
            local_playback: cfg.local_playback,
            pactl: cfg.pactl_bin.clone(),
        },
        first_login_setup: cfg.first_login_setup,
        desktop_mode: cfg.desktop_mode,
        guest_layout: cfg.guest_layout,
    };
    let launcher_result = tokio::time::timeout(
        CREDENTIAL_CHECK_TIMEOUT,
        AuthenticatedLauncher::authenticate(
            &launcher_config,
            &username,
            password,
            remote_host,
            pam_permit,
            session_log_id.clone(),
        ),
    )
    .await;
    throttle_attempt.finish(throttle_outcome(&launcher_result));
    match launcher_result {
        Err(_) => {
            warn!(target: AUTH, %username, service = %cfg.pam_service, "PAM authentication timed out");
            send_auth_result(sink, false, launcher_failure_reason(None)).await;
            emit_session_auth_fail(
                emitter,
                session_log_id,
                Some(remote_host),
                "pam_authenticate",
                "timeout",
            );
            Err(())
        }
        Ok(Ok(mut launcher)) => {
            // The video request, only now that the password is proved and
            // before the Deck is answered (`arcen_session::session_setup`): a
            // request this host cannot serve is refused with its reason and
            // is not a failed sign-in.
            let session_config = match config_with_initial_video_request(cfg, &response) {
                Ok(config) => config,
                Err(error) => {
                    warn!(
                        target: AUTH,
                        %error,
                        "auth-time video request rejected before display or encoder creation"
                    );
                    refuse_session_setup(
                        sink,
                        emitter,
                        session_log_id,
                        remote_host,
                        &SetupRefusal::video_request(error),
                    )
                    .await;
                    return Err(());
                }
            };
            if let Some(requested) = response.multi_monitor_v1.as_ref() {
                let full_color_required = requested
                    .requested_topology()
                    .monitors()
                    .iter()
                    .filter(|monitor| {
                        monitor.quality_intent
                            == arcen_protocol::messages::MonitorQualityIntentMsg::FullColorRequired
                    })
                    .count();
                if full_color_required > 0
                    && session_config.chroma != "yuv444"
                    && !wide_preset_served_narrower(&response, &session_config)
                {
                    let error = format!(
                        "multi-monitor quality admission failed: {full_color_required} display(s) \
                         require full-color 4:4:4, but this host profile is configured for yuv420"
                    );
                    warn!(target: AUTH, %error, "rejected multi-monitor quality request");
                    refuse_session_setup(
                        sink,
                        emitter,
                        session_log_id,
                        remote_host,
                        &SetupRefusal::multi_monitor(error),
                    )
                    .await;
                    return Err(());
                }
            }
            let multi_monitor_gate = multi_monitor_gate(&session_config);
            let multi_monitor_offer = multi_monitor::build_offer(&multi_monitor_gate);
            let multi_monitor_outcome = multi_monitor::admit_requested_topology(
                &multi_monitor_gate,
                multi_monitor_offer.as_ref(),
                response.multi_monitor_v1.as_ref(),
            );
            // A Grading or HDR request on a multi-monitor Wayland desktop: the
            // record's wide proof is a single-output one, so the session is
            // resolved again and served visibly as Auto.
            let session_config = match wayland_multi_output_config(
                cfg,
                &response,
                &multi_monitor_outcome,
            ) {
                Some(Ok(config)) => config,
                Some(Err(error)) => {
                    warn!(target: AUTH, %error, "auth-time video request rejected for a multi-monitor Wayland desktop");
                    refuse_session_setup(
                        sink,
                        emitter,
                        session_log_id,
                        remote_host,
                        &SetupRefusal::video_request(error),
                    )
                    .await;
                    return Err(());
                }
                None => session_config,
            };
            let multi_monitor_outcome = if wide_preset_served_narrower(&response, &session_config) {
                without_wide_full_color_requirement(multi_monitor_outcome, &session_log_id)
            } else {
                multi_monitor_outcome
            };
            // A multi-monitor request served as one stream (not admitted)
            // follows the display that shows it, not its fastest display.
            let session_config = if response.multi_monitor_v1.is_some()
                && !matches!(
                    &multi_monitor_outcome,
                    multi_monitor::MultiMonitorOutcome::Planned { .. }
                ) {
                config_with_initial_video_request_as(cfg, &response, false)
                    .unwrap_or(session_config)
            } else {
                session_config
            };
            if let multi_monitor::MultiMonitorOutcome::Planned { plan, .. } = &multi_monitor_outcome
            {
                if let Err(error) = multi_capenc::validate_monitor_resource_policy(
                    plan,
                    session_config.multi_monitor.nvenc_session_limit,
                    session_config.multi_monitor.allow_software_fallback
                        && session_config.exact_pins_allow_software_h264(),
                ) {
                    let error = format!("multi-monitor resource admission failed: {error}");
                    warn!(target: AUTH, %error, "rejected multi-monitor resource request");
                    refuse_session_setup(
                        sink,
                        emitter,
                        session_log_id,
                        remote_host,
                        &SetupRefusal::multi_monitor(error),
                    )
                    .await;
                    return Err(());
                }
            }
            launcher.set_timezone(validated_requested_timezone(cfg, &response));
            launcher.set_deck_desk_privacy(
                arcen_session::console_session::desk_privacy::DeckDeskPrivacy::from_request(
                    response.desk_privacy_request.as_deref(),
                ),
            );
            info!(
                target: AUTH,
                username = %launcher.identity.username,
                uid = launcher.identity.uid,
                service = %cfg.pam_service,
                "session launcher accepted PAM authentication for OS user"
            );
            if let Some(acknowledged) = &acknowledged_disclaimer {
                let acceptance =
                    DisclaimerAcceptance::new(&acknowledged.disclaimer, acknowledged.accepted_at);
                info!(
                    target: SESSION,
                    sid = %session_log_id,
                    disclaimer_locale = acceptance.locale().as_str(),
                    disclaimer_sha256 = %acceptance.digest().to_lower_hex(),
                    disclaimer_accepted_at = acceptance.accepted_at_epoch_seconds(),
                    success = true,
                    "disclaimer acceptance recorded"
                );
            }
            Ok(AuthenticatedConnection {
                response,
                display_plan,
                multi_monitor_outcome,
                launcher,
                session_config,
            })
        }

        Ok(Err(LauncherError::Console(notice))) => {
            warn!(
                target: AUTH,
                %username,
                service = %cfg.pam_service,
                reason_class = notice.token(),
                "PAM account check refused the sign-in"
            );
            // The Deck is not told the password was right: the account
            // policy's refusal reads like any failed sign-in, and only this
            // log says which it was.
            send_auth_result(sink, false, AUTH_FAILED_REASON).await;
            emit_session_auth_fail(
                emitter,
                session_log_id,
                Some(remote_host),
                "pam_acct_mgmt",
                notice.token(),
            );
            Err(())
        }
        Ok(Err(LauncherError::Rejected)) => {
            warn!(target: AUTH, %username, service = %cfg.pam_service, "PAM authentication rejected");
            send_auth_result(sink, false, AUTH_FAILED_REASON).await;
            emit_session_auth_fail(
                emitter,
                session_log_id,
                Some(remote_host),
                "pam_authenticate",
                "rejected",
            );
            Err(())
        }
        Ok(Err(error)) => {
            warn!(target: AUTH, %username, service = %cfg.pam_service, %error, "PAM authentication error");
            send_auth_result(sink, false, launcher_failure_reason(Some(&error))).await;
            emit_session_auth_fail(
                emitter,
                session_log_id,
                Some(remote_host),
                "pam_authenticate",
                launcher_error_reason_class(&error),
            );
            Err(())
        }
    }
}

fn validate_disclaimer_acknowledgment(
    disclaimer: Option<Arc<PreparedDisclaimer>>,
    response: &AuthResponse,
) -> Result<Option<AcknowledgedDisclaimer>, &'static str> {
    let Some(disclaimer) = disclaimer else {
        return Ok(None);
    };
    let Some(acknowledgment) = response.disclaimer_acceptance_sha256.as_deref() else {
        return Err("acknowledgment_missing");
    };
    match disclaimer.matches_acknowledgment(acknowledgment) {
        Ok(true) => {}
        Ok(false) => return Err("acknowledgment_mismatch"),
        Err(_) => return Err("acknowledgment_invalid"),
    }
    let accepted_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "clock_invalid")?
        .as_secs();
    Ok(Some(AcknowledgedDisclaimer {
        disclaimer,
        accepted_at,
    }))
}

/// Typed classification of why the frame relay/dispatch race ended,
/// replacing the previous reason-discarding `tokio::select!` outcome so the
/// teardown path can emit `SESSION_END` (clean) or `SESSION_INTERRUPTED`
/// (everything else) with an accurate stage/reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionEndReason {
    /// The client sent an explicit WebSocket close frame.
    ClientClosed,
    /// The client's read-liveness deadline elapsed.
    ReadLivenessTimeout,
    /// The WebSocket transport failed or ended without a close frame.
    TransportError,
    /// The client sent an invalid in-session control message.
    ProtocolError,
    /// The capenc frame channel closed unexpectedly.
    MediaEnded,
    /// The outbound sender failed to write to the client.
    WriterEnded,
    /// Pier shutdown or a terminal resume-authority command ended the attachment.
    HostShutdown,
    /// Attached grant generation or signing failed and requires terminal drain.
    ResumeAuthorityFailure,
    /// The session-bound input injector was lost for good (superseded, or
    /// its session could not be reached again).
    InputLost,
    /// The joined desktop belongs to another remote-desktop product whose
    /// own client connected: one remote product at a time (ADR 0025 §8).
    ConsoleTakenOver,
    /// The administrator requires desk privacy and the joined console's
    /// desk is no longer private (ADR 0025 §5).
    DeskPrivacyLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AttachmentEnd {
    reason: SessionEndReason,
    transport_loss_observed_at: Option<MonotonicMillis>,
    /// `true` only once this attachment reached the point where the session
    /// is genuinely usable: applied `ServerHello` (with its multi-monitor
    /// capability, when committed) sent, `ClientHello`/initial quality
    /// settings accepted, and the frame pump/mux/sender/dispatcher started
    /// serving — i.e. every earlier admission/capenc/READY/capability/mux
    /// construction step already succeeded. `false` for every early return
    /// out of `run_attachment` (constructed via [`Self::terminal`]) that
    /// happens before that point, including every multi-monitor
    /// capenc/READY/applied-capability/mux-construction failure. The
    /// non-resumable caller uses this to distinguish "this one attempt hit
    /// an ordinary mid/end-of-session condition" from "a committed,
    /// fixed-for-the-desktop's-lifetime multi-monitor topology could not
    /// even be brought up" — the latter must never be treated as safe to
    /// `disconnect`-and-retry with the exact same broken plan.
    reached_usable: bool,
}

impl AttachmentEnd {
    const fn terminal(reason: SessionEndReason) -> Self {
        Self {
            reason,
            transport_loss_observed_at: None,
            reached_usable: false,
        }
    }
}

impl SessionEndReason {
    /// An orderly end, recorded as `SESSION_END`: the Deck closed, or the
    /// Pier ended it (a service stop, as the Windows Pier records it, or its
    /// resume owner). Everything else is `SESSION_INTERRUPTED`.
    const fn is_clean(self) -> bool {
        matches!(self, Self::ClientClosed | Self::HostShutdown)
    }

    const fn stage(self) -> &'static str {
        match self {
            Self::ClientClosed => "client_close",
            Self::ReadLivenessTimeout => "read_liveness",
            Self::TransportError => "transport",
            Self::ProtocolError => "protocol",
            Self::MediaEnded => "media",
            Self::WriterEnded => "writer",
            Self::HostShutdown => "host_shutdown",
            Self::ResumeAuthorityFailure => "resume_authority",
            Self::InputLost => "input",
            Self::ConsoleTakenOver => "console",
            Self::DeskPrivacyLost => "desk_privacy",
        }
    }

    const fn reason_class(self) -> &'static str {
        match self {
            Self::ClientClosed => "client_closed",
            Self::ReadLivenessTimeout => "read_liveness_timeout",
            Self::TransportError => "transport_error",
            Self::ProtocolError => "protocol_error",
            Self::MediaEnded => "media_ended",
            Self::WriterEnded => "writer_failed",
            Self::HostShutdown => "host_shutdown",
            Self::ResumeAuthorityFailure => "resume_authority_failure",
            Self::InputLost => "input_lost",
            Self::ConsoleTakenOver => "console_taken_over",
            Self::DeskPrivacyLost => "desk_privacy_lost",
        }
    }
}

fn aggregate_plan_acceleration<'a>(
    plans: impl IntoIterator<Item = &'a ResolvedMediaPlan>,
) -> Option<arcen_media::video::AcceleratorClass> {
    arcen_media::video::aggregate_plan_encoder_backend(plans)
}

fn aggregate_encoder_backend_label(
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

fn served_stream_pipeline_for_backend(
    cfg: &Config,
    media_plan: &ResolvedMediaPlan,
    motion_priority: arcen_media::video::MotionPriority,
    aggregate_backend: Option<arcen_media::video::AcceleratorClass>,
) -> arcen_protocol::messages::ServedStreamPipeline {
    arcen_media::video::served_pipeline(
        cfg.requested_pipeline,
        media_plan.video,
        media_plan.fps,
        motion_priority,
        arcen_media::video::ServedPipelineContext {
            backend: aggregate_backend,
            exact_or_admin_override: cfg.codec_pinned
                || cfg.variant_pinned
                || cfg.requested_pipeline.is_none(),
        },
    )
}

/// What the Deck is told, right after the hello, when this sign-in's plan
/// served less than it asked for before any capture started: the served
/// pipeline with the stable reason and, when someone can act on it, the
/// remedy (`eight_bit_source` on a desktop started at eight bits,
/// `sdr_source` for HDR on an SDR Xorg desktop, a Wayland record's gap).
fn served_downgrade_message(
    cfg: &Config,
    served: &arcen_protocol::messages::ServedStreamPipeline,
    backend: Option<arcen_media::video::AcceleratorClass>,
) -> Option<arcen_protocol::messages::ServedPipelineMsg> {
    let downgrade = cfg.served_downgrade.as_ref()?;
    let message = arcen_protocol::messages::ServedPipelineMsg::new(
        served.clone(),
        backend.map_or("unknown", arcen_media::video::AcceleratorClass::token),
        Some(downgrade.reason.clone()),
    );
    Some(match downgrade.detail {
        Some(detail) => message.with_detail(detail),
        None => message,
    })
}

/// The served-pipeline label: an admitted capture's served contract when
/// the source stated one, otherwise the request-and-plan resolution.
fn served_pipeline_from_admission(
    admitted: Option<arcen_media::video::AdmittedEpoch>,
    resolve: impl FnOnce() -> arcen_protocol::messages::ServedStreamPipeline,
) -> arcen_protocol::messages::ServedStreamPipeline {
    admitted.map_or_else(resolve, |epoch| epoch.pipeline.served_wire())
}

/// The runtime guard of an admitted Wayland Speed epoch, and the epoch's
/// own once-a-second delivered/encoded counts it reads.
struct SpeedGuardWatch {
    guard: arcen_media::video::SpeedRuntimeGuard,
    stats: tokio::sync::watch::Receiver<Option<capenc::PipelineStatsSample>>,
}

/// A guard for `handle` when it is a single capture whose source admitted
/// Speed on a copying route (a Wayland session), and the attachment has not
/// already fallen back to Auto. Zero-copy and Xorg epochs make no admission
/// of their own and are not guarded.
fn speed_guard_for(
    handle: Option<&CapencHandle>,
    config: &capenc::CapencConfig,
) -> Option<SpeedGuardWatch> {
    use arcen_media::video::{pipeline_contract, PipelineId};
    let Some(CapencHandle::Single(session)) = handle else {
        return None;
    };
    if config.speed_runtime_shortfall {
        return None;
    }
    let notice = session.capture_admission()?;
    let served = notice.served()?;
    if served.pipeline != PipelineId::Speed || notice.copy_path.zero_copy() {
        return None;
    }
    let floor = arcen_session::wayland_qualification::speed_minimum_fps(
        pipeline_contract(PipelineId::Speed).max_fps,
    );
    Some(SpeedGuardWatch {
        guard: arcen_media::video::SpeedRuntimeGuard::new(floor),
        stats: session.pipeline_stats(),
    })
}

/// The live captures' per-second content proofs, one per monitor pipeline,
/// followed across capture restarts so the health tick judges frame rate
/// against the content each capture saw over the whole health window. A
/// multi-monitor pipeline's carries its monitor and that monitor's own
/// served rate; the single capture's carries `None` (the session's rate,
/// which the governor may lower).
type ContentStatsCell =
    Arc<Mutex<Vec<(Option<(SessionMonitorId, u32)>, capenc::ContentWindowCell)>>>;

/// Points the health tick at `handle`'s stats: the single capture's, or
/// every monitor pipeline's of a multi-monitor supervisor, whose frames the
/// health tick counts together.
fn follow_content_stats(cell: &ContentStatsCell, handle: Option<&CapencHandle>) {
    let stats = match handle {
        Some(CapencHandle::Single(session)) => vec![(None, session.content_window())],
        Some(CapencHandle::Multi(supervisor)) => supervisor
            .content_windows()
            .into_iter()
            .map(|(monitor, fps, window)| (Some((monitor, fps)), window))
            .collect(),
        None => Vec::new(),
    };
    *lock_recover(cell) = stats;
}

/// The live capture's once-a-second encoded/delivered counts, followed
/// across capture restarts, for the frame-rate governor of the rate loop.
type PipelineStatsCell =
    Arc<Mutex<Option<tokio::sync::watch::Receiver<Option<capenc::PipelineStatsSample>>>>>;

/// Points the rate loop's governor at `handle`'s counts. A multi-monitor
/// supervisor's children report only their own output, so it is not
/// governed.
fn follow_pipeline_stats(cell: &PipelineStatsCell, handle: Option<&CapencHandle>) {
    let stats = match handle {
        Some(CapencHandle::Single(session)) => Some(session.pipeline_stats()),
        Some(CapencHandle::Multi(_)) | None => None,
    };
    *lock_recover(cell) = stats;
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

/// The latest second the followed capture reported, once per new line.
fn take_pipeline_second(cell: &PipelineStatsCell) -> Option<capenc::PipelineStatsSample> {
    let mut guard = lock_recover(cell);
    let receiver = guard.as_mut()?;
    if !receiver.has_changed().unwrap_or(false) {
        return None;
    }
    let second = *receiver.borrow_and_update();
    second
}

/// What the live captures proved over the health window since the last
/// tick, each output only when every stats second in it did
/// (`arcen_telemetry::ContentWindow`), each owing at most its own served
/// rate (`session_fps` for the single capture), combined for
/// `QosSample::fps_content` and the window's target
/// (`arcen_telemetry::outputs_content`).
///
/// Also returns each multi-monitor pipeline's own evidence, for its line in
/// `health_stats` (`arcen_observability::MonitorRates`).
fn current_content(
    cell: &ContentStatsCell,
    session_fps: u32,
) -> (
    arcen_telemetry::OutputsContent,
    Vec<(SessionMonitorId, u32, Option<u32>)>,
) {
    let windows = lock_recover(cell);
    let outputs: Vec<(Option<SessionMonitorId>, u32, Option<u32>)> = windows
        .iter()
        .map(|(monitor, content)| {
            (
                monitor.map(|(id, _)| id),
                monitor.map_or(session_fps, |(_, fps)| fps).max(1),
                lock_recover(content).take_fps(),
            )
        })
        .collect();
    (
        arcen_telemetry::outputs_content(
            outputs
                .iter()
                .map(|(_, target, content)| (*target, *content)),
        ),
        outputs
            .into_iter()
            .filter_map(|(id, target, content)| Some((id?, target, content)))
            .collect(),
    )
}

/// The guard's verdict, once the epoch's counts give one; pending without a
/// guard or once the epoch stops reporting.
async fn next_speed_guard_verdict(
    watch: &mut Option<SpeedGuardWatch>,
) -> arcen_media::video::SpeedGuardVerdict {
    let Some(watch) = watch.as_mut() else {
        return std::future::pending().await;
    };
    loop {
        if watch.stats.changed().await.is_err() {
            return std::future::pending().await;
        }
        let Some(sample) = *watch.stats.borrow_and_update() else {
            continue;
        };
        if let Some(verdict) = watch.guard.observe(sample.encoded, sample.source) {
            return verdict;
        }
    }
}

/// What the stream-start event names as served.
struct ServedStreamLabels {
    pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
    /// `nvctrl` for the dedicated Xorg display, `wayland` for a headless
    /// Wayland session's compositor-owned output.
    display_backend: &'static str,
    /// The served frame rate and what decided it.
    frame_rate: Option<arcen_media::video::SessionFrameRate>,
}

fn emit_session_stream_start(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    media_plan: &ResolvedMediaPlan,
    aggregate_backend: Option<arcen_media::video::AcceleratorClass>,
    labels: ServedStreamLabels,
    user: Option<&str>,
    peer_addr: Option<&str>,
) {
    super::setup_watch::settled();
    let ServedStreamLabels {
        pipeline,
        display_backend,
        frame_rate,
    } = labels;
    let encoder = aggregate_encoder_backend_label(media_plan, aggregate_backend);
    let Some(fields) = media_plan.stream_start_fields(
        &encoder,
        pipeline.as_ref().map(|pipeline| pipeline.token()),
        display_backend,
        frame_rate,
    ) else {
        return;
    };
    let context = emitter.session_context(
        session_log_id,
        user.map(str::to_string),
        peer_addr.map(str::to_string),
        None,
    );
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::SessionStreamStart,
        context,
        fields,
    );
}

fn emit_encoder_admission_fps_reduced(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    stepdown: arcen_media::EncoderFpsStepdown,
    selected_candidate_index: usize,
    monitor_count: usize,
    user: Option<&str>,
    peer_addr: Option<&str>,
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
    let context = emitter.session_context(
        session_log_id,
        user.map(str::to_string),
        peer_addr.map(str::to_string),
        None,
    );
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::EncoderAdmissionFpsReduced,
        context,
        fields,
    );
}

/// Emits `COLOR_PLAN_RESOLVED` (1107) at level 3: what the client asked for,
/// what the host granted, and whether anything was reduced.
///
/// `QualitySettings::bit_depth` already promises that the host "serves the
/// deepest depth it can that is no deeper than this, and reports any reduction
/// rather than applying it silently" — but nothing structured did the
/// reporting. Without it a session granted exactly what it asked for is
/// indistinguishable from one that was quietly reduced, which is how an 8-bit
/// session went unnoticed on a pipeline believed to be 10-bit.
fn emit_color_plan_resolved(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    requested: &arcen_protocol::messages::QualitySettings,
    media_plan: &ResolvedMediaPlan,
    user: Option<&str>,
    peer_addr: Option<&str>,
) {
    let granted_depth = media_plan.bit_depth_token();
    let granted_chroma = media_plan.chroma_token();
    let granted_codec = media_plan.codec_token();
    let granted_transfer = media_plan.transfer_token();
    let granted_primaries = media_plan.primaries_token();
    // Compared as tokens because that is what both sides speak; an unknown
    // requested token is a difference, which is the safe reading.
    //
    // Transfer and primaries are in this comparison because leaving them out
    // is how the first version of this event reported `degraded=false` for a
    // session that asked for PQ over BT.2020 and was served BT.709 -- the
    // exact silent reduction the event exists to catch, missed by the event
    // itself.
    let degraded = requested.bit_depth != granted_depth
        || requested.chroma != granted_chroma
        || requested.codec != granted_codec
        || requested.transfer != granted_transfer
        || requested.color_primaries != granted_primaries;

    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "requested_bit_depth",
        FieldValue::String(requested.bit_depth.clone()),
    );
    let _ = fields.insert(
        "granted_bit_depth",
        FieldValue::String(granted_depth.to_string()),
    );
    let _ = fields.insert("degraded", FieldValue::Boolean(degraded));
    let _ = fields.insert(
        "requested_chroma",
        FieldValue::String(requested.chroma.clone()),
    );
    let _ = fields.insert(
        "granted_chroma",
        FieldValue::String(granted_chroma.to_string()),
    );
    let _ = fields.insert(
        "requested_codec",
        FieldValue::String(requested.codec.clone()),
    );
    let _ = fields.insert(
        "granted_codec",
        FieldValue::String(granted_codec.to_string()),
    );
    let context = emitter.session_context(
        session_log_id,
        user.map(str::to_string),
        peer_addr.map(str::to_string),
        None,
    );
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::ColorPlanResolved,
        context,
        fields,
    );
}

/// Why an attachment ended once the service is stopping: the stop closes
/// the QUIC endpoint and systemd stops the capture and session processes in
/// the same moment, so the transport, writer or media may end first. Any of
/// those during a stop is the stop (`host_shutdown`, as on the Windows
/// Pier), never a transport loss to hold the desktop for (#464). A Deck
/// that closed, or a session-policy end, keeps its own reason.
fn during_service_stop(reason: SessionEndReason, stopping: bool) -> SessionEndReason {
    match reason {
        SessionEndReason::TransportError
        | SessionEndReason::ReadLivenessTimeout
        | SessionEndReason::WriterEnded
        | SessionEndReason::MediaEnded
            if stopping =>
        {
            SessionEndReason::HostShutdown
        }
        other => other,
    }
}

/// Emits `SESSION_END` (1103) for a clean client close or `SESSION_INTERRUPTED`
/// (1104) for every other termination reason, once cleanup has already
/// gathered the final frame counters.
#[allow(clippy::too_many_arguments)]
fn emit_session_end_or_interrupted(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    reason: SessionEndReason,
    duration: Duration,
    frames_sent: u64,
    frames_dropped: u64,
    user: Option<&str>,
    peer_addr: Option<&str>,
    client_network: Option<&arcen_protocol::messages::ClientNetworkSnapshotMsg>,
    summary: &arcen_telemetry::SessionSummary,
) {
    super::setup_watch::settled();
    let duration_ms = i64::try_from(duration.as_millis()).unwrap_or(i64::MAX);
    let frames_sent = i64::try_from(frames_sent).unwrap_or(i64::MAX);
    let frames_dropped = i64::try_from(frames_dropped).unwrap_or(i64::MAX);
    let context = emitter.session_context(
        session_log_id,
        user.map(str::to_string),
        peer_addr.map(str::to_string),
        None,
    );
    if reason.is_clean() {
        let mut fields = StructuredFields::default();
        let _ = fields.insert(
            "reason_class",
            FieldValue::String(reason.reason_class().to_string()),
        );
        let _ = fields.insert("duration_ms", FieldValue::Integer(duration_ms));
        let _ = fields.insert("frames_sent", FieldValue::Integer(frames_sent));
        let _ = fields.insert("frames_dropped", FieldValue::Integer(frames_dropped));
        arcen_observability::session_health::insert_client_network_fields(
            &mut fields,
            client_network,
        );
        summary.insert_into(&mut fields);
        crate::emit_lifecycle_event_with_context(
            emitter,
            LifecycleEventKind::SessionEnd,
            context,
            fields,
        );
    } else {
        let mut fields = StructuredFields::default();
        let _ = fields.insert("stage", FieldValue::String(reason.stage().to_string()));
        let _ = fields.insert(
            "reason_class",
            FieldValue::String(reason.reason_class().to_string()),
        );
        let _ = fields.insert("duration_ms", FieldValue::Integer(duration_ms));
        let _ = fields.insert("frames_sent", FieldValue::Integer(frames_sent));
        let _ = fields.insert("frames_dropped", FieldValue::Integer(frames_dropped));
        arcen_observability::session_health::insert_client_network_fields(
            &mut fields,
            client_network,
        );
        summary.insert_into(&mut fields);
        crate::emit_lifecycle_event_with_context(
            emitter,
            LifecycleEventKind::SessionInterrupted,
            context,
            fields,
        );
    }
}

/// Emits `RESUME_HOLD_ENDED` (1108): the Pier let go of the desktop it held
/// since `held_since` for its Deck's resume, and why, at every log profile.
fn emit_resume_hold_ended(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    end: arcen_session::direct_reconnect::ResumeHoldEnd,
    held_since: std::time::Instant,
    user: &str,
    peer_addr: &str,
) {
    tracing::info!(
        target: SESSION,
        reason_class = end.token(),
        held_ms = u64::try_from(held_since.elapsed().as_millis()).unwrap_or(u64::MAX),
        "the resume hold ended; Arcen let go of the desktop"
    );
    let Some(fields) = end.fields(held_since.elapsed()) else {
        return;
    };
    let context = emitter.session_context(
        session_log_id,
        Some(user.to_owned()),
        Some(peer_addr.to_owned()),
        None,
    );
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::ResumeHoldEnded,
        context,
        fields,
    );
}

/// Safe, closed reason-class mapping for a startup `std::io::Error`. Never
/// carries the raw OS error string into a lifecycle event.
fn startup_failure_reason_class(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::AddrInUse => "address_in_use",
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        std::io::ErrorKind::InvalidInput => "invalid_tls_config",
        std::io::ErrorKind::NotFound => "not_found",
        _ => "io_error",
    }
}

fn emit_service_failed(emitter: &LifecycleEmitter, stage: &'static str, error: &std::io::Error) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert("component", FieldValue::String("arcen-pier".to_string()));
    let _ = fields.insert("stage", FieldValue::String(stage.to_string()));
    let _ = fields.insert(
        "reason_class",
        FieldValue::String(startup_failure_reason_class(error).to_string()),
    );
    crate::emit_lifecycle_event(
        emitter,
        LifecycleEventKind::ServiceFailed,
        eventlog::random_correlation_id(),
        fields,
    );
}

fn emit_service_start(emitter: &LifecycleEmitter) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert("component", FieldValue::String("arcen-pier".to_string()));
    let _ = fields.insert("version", FieldValue::String(crate::VERSION.to_string()));
    let _ = fields.insert("pid", FieldValue::Integer(i64::from(std::process::id())));
    crate::emit_lifecycle_event(
        emitter,
        LifecycleEventKind::ServiceStart,
        eventlog::random_correlation_id(),
        fields,
    );
}

fn emit_service_stop(emitter: &LifecycleEmitter, uptime: Duration) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert("component", FieldValue::String("arcen-pier".to_string()));
    let _ = fields.insert(
        "reason_class",
        FieldValue::String("signal_shutdown".to_string()),
    );
    let _ = fields.insert(
        "uptime_ms",
        FieldValue::Integer(i64::try_from(uptime.as_millis()).unwrap_or(i64::MAX)),
    );
    crate::emit_lifecycle_event(
        emitter,
        LifecycleEventKind::ServiceStop,
        eventlog::random_correlation_id(),
        fields,
    );
}

/// Bounded per-sink wait applied at every step of the post-`SERVICE_STOP`
/// shutdown drain below.
const SHUTDOWN_OBSERVABILITY_FLUSH_TIMEOUT: Duration = Duration::from_secs(3);

/// Orderly shutdown drain (finding #3), run once, immediately after
/// `SERVICE_STOP`: a bounded flush makes `SERVICE_STOP` durable, then any
/// sink-loss deltas accumulated since the last heartbeat drain
/// (`emit_service_loss_notices`) are emitted as origin-excluding
/// `TELEMETRY_DROPPED` notices — covering a service that stops well before
/// its next periodic heartbeat, so that loss is never silently dropped
/// just because the process is exiting — and flushed in turn. A final
/// bounded delta check then confirms nothing further slipped in during
/// this exact sequence.
///
/// Every phase below runs unconditionally: a failure in one bounded phase
/// (for example, one unhealthy sink's flush erroring) never skips the
/// later phases, because a flush failure on sink A must never prevent a
/// healthy sink B from still receiving the loss notices this drain is
/// responsible for reporting. Each phase's own error is recorded, not
/// returned immediately; all recorded errors are aggregated into one
/// final `Err` (or `Ok(())` if every phase succeeded and nothing is
/// unreported).
///
/// Joining the sink worker threads themselves is deliberately not this
/// function's job: `main`'s `flush_logging_before_exit` already calls
/// `LogController::shutdown` exactly once, unconditionally, in both the
/// `Ok` and `Err` arms of its match on `serve`'s result, immediately after
/// `serve` returns — duplicating that here would join the same workers
/// twice.
///
/// # Errors
///
/// Returns every bounded-phase failure — instead of silently discarding
/// the loss — aggregated into one message: either bounded flush's
/// failure, or a sink-loss delta that remains unreported after the
/// notice-emission-and-flush sequence above. This propagates out of
/// `serve` so `main` reports `ExitCode::FAILURE` instead of a falsely
/// clean shutdown.
fn drain_final_loss_before_stop(
    emitter: &LifecycleEmitter,
    handle: &arcen_observability::ObservabilityHandle,
    timeout_per_sink: Duration,
) -> Result<(), String> {
    let mut errors = Vec::new();

    if let Err(error) = handle.flush(timeout_per_sink) {
        errors.push(format!("flush before shutdown loss drain: {error}"));
    }

    // Unconditional: a failed first flush above (recorded, not returned)
    // must not skip draining and emitting whatever loss deltas already
    // exist — including any `FlushFailure` delta the flush attempt itself
    // just produced for the unhealthy sink — to every other, healthy,
    // non-origin sink.
    emitter.emit_loss_notices();

    if let Err(error) = handle.flush(timeout_per_sink) {
        errors.push(format!("flush shutdown loss notices: {error}"));
    }

    if let Err(error) = unreported_loss_error(handle.drain_loss_deltas().len()) {
        errors.push(error);
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Pure decision for `drain_final_loss_before_stop`'s last step: a nonzero
/// residual after the notice-emission-and-flush sequence means some loss
/// could not be reported before shutdown, and must surface as an explicit
/// error rather than being silently discarded.
fn unreported_loss_error(residual_count: usize) -> Result<(), String> {
    if residual_count == 0 {
        Ok(())
    } else {
        Err(format!(
            "{residual_count} sink-loss delta(s) remained unreported after the shutdown drain"
        ))
    }
}

/// Emits `EFFECTIVE_PROFILE` (1805, always delivered at `Critical`/Level0)
/// reporting the currently active `OperationalProfile` and how it was
/// resolved (`cli_override` / `config_level` / `config_legacy_verbosity` /
/// `production_default`). Called once at startup after `emit_service_start`
/// and again after every successful SIGHUP reload, so an operator can always
/// see what took effect without inferring it from verbosity of output.
/// Builds the closed `EFFECTIVE_PROFILE` field set for one `(profile,
/// source)` pair. Pulled out of `emit_effective_profile` so the field
/// mapping is directly unit-testable without constructing a `LogController`.
fn effective_profile_fields(
    profile: OperationalProfile,
    source: &str,
    settings: StructuredFields,
) -> StructuredFields {
    let mut fields = settings;
    let _ = fields.insert(
        "profile_level",
        FieldValue::Integer(i64::from(u8::from(profile))),
    );
    let _ = fields.insert(
        "profile_name",
        FieldValue::String(profile.as_str().to_string()),
    );
    let _ = fields.insert("profile_source", FieldValue::String(source.to_string()));
    fields
}

/// Emits `EFFECTIVE_PROFILE` (1805, always delivered at `Critical`/Level0)
/// reporting the currently active `OperationalProfile` and how it was
/// resolved (`cli_override` / `config_level` / `config_legacy_verbosity` /
/// `production_default`). Called once at startup after `emit_service_start`
/// and again after every successful SIGHUP reload, so an operator can always
/// see what took effect without inferring it from verbosity of output.
///
/// At start, `settings` carries the effective operator settings
/// (`multi_monitor`, `log_policy`); a reload sends none.
fn emit_effective_profile(
    emitter: &LifecycleEmitter,
    log_controller: &LogController,
    settings: StructuredFields,
) {
    let (Ok(profile), Ok(source)) = (
        log_controller.profile(),
        log_controller.profile_source_name(),
    ) else {
        // Only fails if the runtime has already been shut down; nothing to
        // report in that case.
        return;
    };
    crate::emit_lifecycle_event(
        emitter,
        LifecycleEventKind::EffectiveProfile,
        eventlog::random_correlation_id(),
        effective_profile_fields(profile, source, settings),
    );
}

/// Maps a `HealthState` to its rank (higher = worse), for the 10-second
/// window's worst tick.
fn health_state_rank(state: arcen_telemetry::HealthState) -> u8 {
    match state {
        arcen_telemetry::HealthState::Ok => 1,
        arcen_telemetry::HealthState::Degraded => 2,
        arcen_telemetry::HealthState::Critical => 3,
    }
}

/// Accumulates one health tick's already-computed per-tick sample deltas
/// into the Level2 (Info) 10s aggregation window.
///
/// `sample.frames_sent`/`frames_dropped`/`input_events` are each the tick's
/// own delta (`HealthObservation::sample`, already `saturating_sub`-computed
/// by `SessionHealth::observe`), never the raw cumulative `HostCounters`
/// totals — accumulating a cumulative total across every tick would make
/// the reported 10s sum grow unbounded with session lifetime instead of
/// reflecting only the last five 2s ticks.
fn accumulate_health_window(
    window_frames_sent: &mut u64,
    window_frames_dropped: &mut u64,
    window_input_events: &mut u64,
    window_worst_overall: &mut Option<arcen_telemetry::HealthState>,
    sample: &QosSample,
    overall: Option<arcen_telemetry::HealthState>,
) {
    *window_frames_sent = window_frames_sent.saturating_add(sample.frames_sent.unwrap_or(0));
    *window_frames_dropped =
        window_frames_dropped.saturating_add(sample.frames_dropped.unwrap_or(0));
    *window_input_events = window_input_events.saturating_add(sample.input_events.unwrap_or(0));
    if let Some(state) = overall {
        *window_worst_overall = Some(match *window_worst_overall {
            Some(worst) if health_state_rank(worst) >= health_state_rank(state) => worst,
            _ => state,
        });
    }
}

/// Emits the service-level `HEALTH_SNAPSHOT` (1806, always delivered at
/// `Critical`/Level0): the worst state any session committed since the
/// previous 60-second tick, by the shared rule
/// ([`arcen_observability::ServiceHealth`]).
fn emit_service_health_snapshot(
    emitter: &LifecycleEmitter,
    service_health: &arcen_observability::ServiceHealth,
) {
    crate::emit_lifecycle_event(
        emitter,
        LifecycleEventKind::HealthSnapshot,
        eventlog::random_correlation_id(),
        service_health.take_snapshot_fields(),
    );
}

/// Drains every registered sink's complete loss deltas (queue-full,
/// queue-closed, delivery-failure, and flush-failure, each counted from the
/// previous complete drain, across the canonical file sink and the
/// journald/syslog native sink) and routes one canonical `TELEMETRY_DROPPED`
/// record per delta, excluding the delta's own origin.
///
/// Called from the service heartbeat (`serve`'s own independent timer)
/// rather than from any one session's health tick: loss is a process-level
/// fact, not a per-session one, so anchoring the drain to the service
/// cadence guarantees it happens on a fixed schedule regardless of whether
/// any session is active, and a session that ends well before the service's
/// next tick still has its counted loss reported instead of silently lost.
fn emit_service_loss_notices(emitter: &LifecycleEmitter) {
    emitter.emit_loss_notices();
}

/// Build TLS before binding, then serve QUIC connections until SIGINT/SIGTERM.
///
/// `signals` were installed before start-up (`ServiceSignals::install`), so a
/// stop requested while the Pier was still starting is honoured here at once.
pub async fn serve(
    cfg: Arc<Config>,
    log_controller: Arc<LogController>,
    admission_runtime: Arc<SessionAdmissionRuntime>,
    mut signals: crate::service_signals::ServiceSignals,
) -> std::io::Result<()> {
    let started_at = Instant::now();
    let emitter =
        eventlog::LifecycleEmitter::new(log_controller.handle(), eventlog::local_hostname());
    #[cfg(target_os = "linux")]
    let sighup = signals.take_hangup();
    let quic_port = cfg.direct_quic_port();
    let addr = format!("{}:{quic_port}", cfg.host);
    let operator_settings = arcen_session::operator_policy::effective_settings_fields(
        &cfg.multi_monitor_policy,
        &cfg.log_policy,
    );
    if cfg.unsafe_remote_no_auth() {
        warn!(
            target: NET,
            %addr,
            "UNSAFE DEVELOPMENT MODE: exposing an unauthenticated host to remote clients"
        );
    }
    let source = tls::source_from_config(&cfg).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "direct QUIC requires TLS certificate and key material",
        )
    })?;
    let tls_lifecycle = match tls::TlsLifecycle::load(source).map(Arc::new) {
        Ok(lifecycle) => {
            lifecycle.emit_startup(&emitter);
            lifecycle
        }
        Err(error) => {
            let error = std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string());
            emit_service_failed(&emitter, "tls_config", &error);
            return Err(error);
        }
    };
    let quic_addr = arcen_transport::quic::resolve_pier_bind_address(&cfg.host, quic_port)
        .await
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, error))?;
    let quic_config = tls_lifecycle
        .rustls_server_config_for_quic()
        .map_err(|error| format!("build QUIC rustls config: {error}"))
        .and_then(arcen_transport::quic::pier_server_config)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    let quic_endpoint = match quinn::Endpoint::server(quic_config, quic_addr) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            let error = format!("bind QUIC endpoint: {error}");
            let error = std::io::Error::new(std::io::ErrorKind::AddrInUse, error);
            emit_service_failed(&emitter, "quic_bind", &error);
            return Err(error);
        }
    };
    info!(
        target: NET,
        addr = %quic_addr,
        transport = "quic",
        tls = true,
        codec = %cfg.codec,
        chroma = %cfg.chroma,
        "arcen-host QUIC endpoint bound"
    );

    // Resolve capenc up-front for a clear operator error (spawn is per-connection).
    match cfg.resolve_capenc_binary() {
        Some(p) => info!(target: CAPENC, path = %p.display(), "capenc binary resolved"),
        None => warn!(
            target: CAPENC,
            "current arcen-pier executable could not be resolved for capenc dispatch"
        ),
    }

    // A console a previous Pier left private (killed before its launcher
    // handed it back) is locked and given its monitors back now.
    // One that cannot be locked yet is kept unusable and tried again.
    #[cfg(target_os = "linux")]
    {
        crate::session::console::recover_console().await;
        tokio::spawn(crate::session::console::guard_unsecured_console());
        if cfg.watches_console_login_screen() {
            tokio::spawn(crate::session::console::guard_login_screen());
        }
        warn_unweighed_domain_logons(&cfg.pam_service);
    }

    let shutdown = signals.stopped();
    tokio::pin!(shutdown);
    let session_slot = Arc::new(Semaphore::new(1));
    let session_registry = SessionRegistry::new(cfg.disconnected_idle_lifetime)
        .map_err(|_| std::io::Error::other("initialize process-local resume authority"))?;
    let preauth_slots = Arc::new(PreauthAdmission::default());
    let pam_slots = Arc::new(Semaphore::new(PAM_OPERATION_CAPACITY));
    let (connection_shutdown_tx, connection_shutdown_rx) = watch::channel(false);
    let service_health = Arc::new(arcen_observability::ServiceHealth::new());
    let qos_targets = Arc::new(RwLock::new(
        log_controller
            .qos_targets()
            .unwrap_or_else(|_| cfg.logging.qos_targets),
    ));
    let state = ServerState {
        cfg,
        tls_lifecycle: Arc::clone(&tls_lifecycle),
        preauth_slots,
        pam_slots,
        session_slot,
        session_registry,
        emitter: emitter.clone(),
        shutdown: connection_shutdown_rx,
        service_health: Arc::clone(&service_health),
        qos_targets: Arc::clone(&qos_targets),
        admission_runtime: Arc::clone(&admission_runtime),
        incumbent: Arc::new(arcen_transport::quic::IncumbentAttachment::new()),
    };
    let mut connections = JoinSet::new();
    let mut tls_health_interval = tokio::time::interval(Duration::from_secs(60));
    tls_health_interval.tick().await;

    #[cfg(target_os = "linux")]
    let reload_task = sighup.map(|signal| {
        tokio::spawn(sighup_reload_loop(
            signal,
            Arc::clone(&log_controller),
            Some(Arc::clone(&tls_lifecycle)),
            emitter.clone(),
            Arc::clone(&qos_targets),
        ))
    });
    #[cfg(not(target_os = "linux"))]
    let _ = &log_controller;

    // Readiness: the listener is bound and every startup dependency (TLS
    // config) is loaded — only now is the process truly "running".
    emit_service_start(&emitter);
    emit_effective_profile(&emitter, &log_controller, operator_settings);

    loop {
        tokio::select! {
            incoming = quic_endpoint.accept() => {
                if let Some(incoming) = incoming {
                    let state = state.clone();
                    connections.spawn(async move {
                        let peer = incoming.remote_address();
                        if let Err(error) = handle_quic_connection(incoming, state).await {
                            debug!(target: NET, %peer, %error, "QUIC connection ended with error");
                        }
                    });
                } else {
                    warn!(target: NET, "QUIC endpoint closed; stopping accept loop");
                    break;
                }
            }
            joined = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = joined {
                    warn!(target: NET, %error, "connection task failed");
                }
            }
            _ = tls_health_interval.tick() => {
                tls_lifecycle.check_and_emit_status(&emitter);
                emit_service_health_snapshot(&emitter, &service_health);
                emit_service_loss_notices(&emitter);
            }
            signal = &mut shutdown => {
                info!(target: NET, signal, "shutdown signal received — stopping accept loop");
                break;
            }
        }
    }
    // Every attachment hears of the stop before its connection closes, so
    // the session it ends is reported as `host_shutdown`, never as the
    // transport error the endpoint's close would otherwise read as (#464).
    let _ = connection_shutdown_tx.send(true);
    state.session_registry.request_shutdown();
    quic_endpoint.close(0u32.into(), b"host shutdown");
    quic_endpoint.wait_idle().await;
    drain_connections_and_display(&mut connections, state.session_slot.clone()).await;
    match crate::microphone_input::wait_for_cleanup(SHUTDOWN_DISPLAY_DRAIN_TIMEOUT).await {
        crate::microphone_input::MicrophoneCleanupDrain::Drained => {}
        crate::microphone_input::MicrophoneCleanupDrain::Failed => {
            tracing::error!(
                target: AUDIO,
                "microphone cleanup finished without verified restoration; journal retained"
            );
        }
        crate::microphone_input::MicrophoneCleanupDrain::TimedOut => {
            tracing::error!(
                target: AUDIO,
                timeout_ms = SHUTDOWN_DISPLAY_DRAIN_TIMEOUT.as_millis() as u64,
                "timed out waiting for microphone lease restoration"
            );
        }
    }
    state.session_registry.shutdown().await;
    crate::usb_bridge::shutdown_bridges().await;
    #[cfg(target_os = "linux")]
    {
        if let Some(reload_task) = reload_task {
            reload_task.abort();
            let _ = reload_task.await;
        }
    }

    emit_service_stop(&emitter, started_at.elapsed());
    drain_final_loss_before_stop(
        &emitter,
        &log_controller.handle(),
        SHUTDOWN_OBSERVABILITY_FLUSH_TIMEOUT,
    )
    .map_err(std::io::Error::other)?;
    Ok(())
}

async fn initialize_tls_before_bind<T, U, Load, Ready, Bind, BindFuture>(
    load: Load,
    ready: Ready,
    bind: Bind,
) -> std::io::Result<(T, U)>
where
    Load: FnOnce() -> std::io::Result<T>,
    Ready: FnOnce(&T),
    Bind: FnOnce() -> BindFuture,
    BindFuture: std::future::Future<Output = std::io::Result<U>>,
{
    let tls = load()?;
    ready(&tls);
    let listener = bind().await?;
    Ok((tls, listener))
}

/// Publishes the reloaded QoS/hysteresis thresholds (and the effective
/// profile they came from) to `qos_targets` whenever `logging_outcome`
/// (`LogController::handle_sighup`'s structured result) reports the
/// profile/QoS state was actually committed, independent of TLS or any
/// other combined SIGHUP maintenance outcome — including a managed-log
/// reopen or archive-cleanup failure *in the same `handle_sighup` call*,
/// which must never suppress an otherwise-successful state commit. Returns
/// `true` if the shared cell was updated.
///
/// `LogController::qos_targets` only ever reflects a state that
/// `handle_sighup` itself already committed
/// (`SighupOutcome::state_committed`), so gating on that flag alone can
/// never publish a stale or partially-applied value, and a session-visible
/// reload is never blocked by an unrelated TLS reload or reopen/cleanup
/// failure.
fn publish_qos_targets_if_logging_reloaded(
    logging_outcome: &crate::logging::SighupOutcome,
    emitter: &LifecycleEmitter,
    log_controller: &LogController,
    qos_targets: &RwLock<QosTargets>,
) -> bool {
    if !logging_outcome.state_committed() {
        return false;
    }
    emit_effective_profile(emitter, log_controller, StructuredFields::default());
    match log_controller.qos_targets() {
        Ok(fresh) => {
            if let Ok(mut shared) = qos_targets.write() {
                *shared = fresh;
                true
            } else {
                warn!(
                    target: NET,
                    "qos_targets shared cell is poisoned; active sessions keep prior thresholds"
                );
                false
            }
        }
        Err(error) => {
            warn!(target: NET, %error, "failed to read reloaded qos_targets");
            false
        }
    }
}

#[cfg(target_os = "linux")]
async fn sighup_reload_loop(
    mut hangup: tokio::signal::unix::Signal,
    log_controller: Arc<LogController>,
    tls_lifecycle: Option<Arc<tls::TlsLifecycle>>,
    emitter: LifecycleEmitter,
    qos_targets: Arc<RwLock<QosTargets>>,
) {
    let mut last_error = None;
    while hangup.recv().await.is_some() {
        let worker_log_controller = Arc::clone(&log_controller);
        let worker_tls_lifecycle = tls_lifecycle.clone();
        let worker_emitter = emitter.clone();
        // `handle_sighup` is called exactly once and its structured
        // `SighupOutcome` reused for both the combined report below and the
        // QoS-targets/profile publish gate (`state_committed`, independent
        // of any reopen/archive/TLS failure), so logging's own outcome is
        // never re-derived and TLS's independent success/failure can never
        // influence it.
        let result = tokio::task::spawn_blocking(move || {
            let logging_outcome = worker_log_controller.handle_sighup();
            let logging_result_for_report = logging_outcome.error_message().map_or(Ok(()), Err);
            let combined = tls::coordinate_sighup(
                move || logging_result_for_report,
                || {
                    worker_tls_lifecycle.as_ref().map_or(Ok(()), |lifecycle| {
                        lifecycle
                            .reload(&worker_emitter)
                            .map_err(|error| error.reason_class().to_string())
                    })
                },
            );
            (logging_outcome, combined)
        })
        .await;
        match result {
            Ok((logging_outcome, combined)) => {
                let _ = publish_qos_targets_if_logging_reloaded(
                    &logging_outcome,
                    &emitter,
                    &log_controller,
                    &qos_targets,
                );
                match combined {
                    Ok(()) => {
                        last_error = None;
                        info!(target: NET, "SIGHUP logging and TLS reload completed");
                    }
                    Err(error) => {
                        if last_error.as_deref() != Some(error.as_str()) {
                            warn!(
                                target: NET,
                                %error,
                                "SIGHUP maintenance partially failed; last good state retained"
                            );
                            last_error = Some(error);
                        }
                    }
                }
            }
            Err(error) => {
                let error = format!("SIGHUP maintenance task failed: {error}");
                if last_error.as_deref() != Some(error.as_str()) {
                    warn!(target: NET, %error);
                    last_error = Some(error);
                }
            }
        }
    }
}

async fn drain_connections_and_display(
    connections: &mut JoinSet<()>,
    session_slot: Arc<Semaphore>,
) {
    drain_connections_and_display_with_timeout(
        connections,
        session_slot,
        SHUTDOWN_DISPLAY_DRAIN_TIMEOUT,
    )
    .await;
}

async fn drain_connections_and_display_with_timeout(
    connections: &mut JoinSet<()>,
    session_slot: Arc<Semaphore>,
    timeout: Duration,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !connections.is_empty() {
        match tokio::time::timeout_at(deadline, connections.join_next()).await {
            Ok(Some(Ok(()))) => {}
            Ok(Some(Err(error))) => {
                if !error.is_cancelled() {
                    warn!(target: NET, %error, "connection task failed during shutdown");
                }
            }
            Ok(None) => break,
            Err(_) => {
                connections.abort_all();
                while connections.join_next().await.is_some() {}
                break;
            }
        }
    }

    match tokio::time::timeout(timeout, session_slot.acquire()).await {
        Ok(Ok(permit)) => {
            drop(permit);
            info!(target: DISPLAY, "display restoration drained before shutdown");
        }
        Ok(Err(_)) => {
            warn!(target: DISPLAY, "display session semaphore closed during shutdown");
        }
        Err(_) => {
            tracing::error!(
                target: DISPLAY,
                timeout_ms = timeout.as_millis() as u64,
                "timed out waiting for display restoration during shutdown"
            );
        }
    }
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(MAX_INBOUND_WS_MESSAGE),
        max_frame_size: Some(MAX_INBOUND_WS_MESSAGE),
        ..WebSocketConfig::default()
    }
}

/// Per-connection: optional TLS handshake, WS upgrade, then run the relay.
#[derive(Clone)]
struct ServerState {
    cfg: Arc<Config>,
    tls_lifecycle: Arc<tls::TlsLifecycle>,
    preauth_slots: Arc<PreauthAdmission>,
    pam_slots: Arc<Semaphore>,
    session_slot: Arc<Semaphore>,
    session_registry: Arc<SessionRegistry>,
    emitter: LifecycleEmitter,
    shutdown: watch::Receiver<bool>,
    /// Worst per-session overall health observed since the last service-level
    /// `HEALTH_SNAPSHOT` (0 = none reported, 1 = ok, 2 = degraded, 3 =
    /// critical). Read-and-reset every 60s in `serve`'s main select loop so a
    /// session that already ended cannot leave the service snapshot stuck at
    /// a stale severity.
    service_health: Arc<arcen_observability::ServiceHealth>,
    /// Validated QoS/hysteresis thresholds, refreshed atomically on a
    /// successful SIGHUP reload (`sighup_reload_loop`). Every session reads
    /// this shared cell on each health tick rather than a config snapshot
    /// captured at attach time, so already-running sessions observe the
    /// same reloaded thresholds as sessions started afterward.
    qos_targets: Arc<RwLock<QosTargets>>,
    /// Capacity-one local session admission gate. Consulted on every
    /// new-session admission (see `run_ws`) and held through reconnect.
    admission_runtime: Arc<SessionAdmissionRuntime>,
    /// The connection holding the session slot, so a same-user newcomer can
    /// prove a vanished Deck silent (`arcen_transport::liveness`).
    incumbent: Arc<arcen_transport::quic::IncumbentAttachment>,
}

/// Extracts a peer's `SocketAddrV6` zone/scope id, if any, before it is
/// lost by stringifying the address into `remote_host` (`IpAddr`/
/// `Ipv6Addr` carry no scope id at all — only `SocketAddrV6` does). A
/// link-local peer's network probe otherwise cannot resolve its owning
/// interface unambiguously, since the same `fe80::/10` prefix is typically
/// valid, and present, on every interface (re-review finding: preserve
/// `SocketAddrV6` scope_id through peer route resolution). Scope id `0`
/// means "unspecified"/absent per RFC 4007 and is normalized to `None`.
fn peer_scope_id(peer: SocketAddr) -> Option<u32> {
    match peer {
        SocketAddr::V6(v6) if v6.scope_id() != 0 => Some(v6.scope_id()),
        _ => None,
    }
}

async fn handle_quic_connection(
    incoming: quinn::Incoming,
    state: ServerState,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let peer = incoming.remote_address();
    let preauth_permit = match state
        .preauth_slots
        .try_enter_unproved(peer.ip(), incoming.remote_address_validated())
    {
        Ok(place) => place,
        Err(PreauthRefusal::AddressUnproved) => {
            // A stateless Retry: a forged source cannot answer it, so it
            // cannot hold another machine's pre-sign-in places.
            if let Err(error) = incoming.retry() {
                error.into_incoming().refuse();
            }
            return Ok(());
        }
        Err(refusal) => {
            info!(target: NET, %peer, reason = refusal.as_str(), "QUIC connection refused before TLS: {refusal}");
            incoming.refuse();
            return Ok(());
        }
    };
    let selected_host_identity = state
        .tls_lifecycle
        .host_identity()
        .map_err(|_| "TLS host identity unavailable")?;
    let connection = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, incoming)
        .await
        .map_err(|_| "QUIC TLS handshake timed out")??;
    let current_host_identity = state
        .tls_lifecycle
        .host_identity()
        .map_err(|_| "TLS host identity unavailable")?;
    if selected_host_identity != current_host_identity {
        connection.close(0_u32.into(), b"TLS host identity changed during handshake");
        return Err("TLS host identity changed during QUIC handshake".into());
    }
    // The shared lane adapter keeps the video backlog out of QUIC for this
    // Deck's whole connection (`keep_send_window_interactive`; resumes arrive
    // on new connections and pass here too) and waits for the Deck's control
    // lane. A pre-lane Deck is closed by the lane runtime with the
    // version-mismatch code before that.
    let probe = connection.clone();
    // Lane refusals, failures and starvation are reported under a
    // connection-scoped id until authentication binds the session's own.
    let lane_sink = fallback_session_log_id().ok().and_then(|connection_id| {
        state.emitter.lane_sink(state.emitter.session_context(
            connection_id,
            None,
            Some(peer.ip().to_string()),
            None,
        ))
    });
    let mut lane_config =
        arcen_transport::quic::LaneRuntimeConfig::new(arcen_protocol::lanes::LaneEndpoint::Pier);
    if let Some(sink) = &lane_sink {
        lane_config = lane_config
            .with_telemetry(Arc::clone(sink) as Arc<dyn arcen_transport::quic::LaneTelemetrySink>);
    }
    let (lanes, control) = match arcen_transport::quic::accept_session_lanes(
        connection,
        lane_config,
        WEBSOCKET_HANDSHAKE_TIMEOUT,
    )
    .await
    {
        Ok(accepted) => accepted,
        Err(arcen_transport::quic::SessionLaneSetupError::Mismatch(mismatch)) => {
            // The lane runtime told the Deck why (a pre-lane Deck reads it
            // as a WebSocket close reason) and closed with
            // `LANE_VERSION_MISMATCH_CLOSE_CODE`.
            warn!(
                target: NET,
                %peer,
                reason = %mismatch,
                "refused a Deck running an incompatible Arcen release"
            );
            return Err(format!("QUIC control lane: {mismatch}").into());
        }
        Err(error) => {
            info!(
                target: NET,
                %peer,
                %error,
                close = ?probe.close_reason(),
                "QUIC connection ended before its control lane"
            );
            return Err(format!("QUIC control lane: {error}").into());
        }
    };
    let feedback = arcen_transport::quic::FeedbackSnapshot::from_connection(lanes.connection());
    debug!(
        target: NET,
        %peer,
        rtt_us = u64::try_from(feedback.rtt.as_micros()).unwrap_or(u64::MAX),
        current_mtu = feedback.current_mtu,
        congestion_window_bytes = feedback.congestion_window,
        "QUIC path established"
    );
    let ws = arcen_transport::quic::SessionLaneSocket::new(lanes, control);
    info!(target: NET, %peer, "client connected (QUIC+TLS)");
    let span = tracing::info_span!("linux_connection", sid = tracing::field::Empty);
    let remote_scope_id = peer_scope_id(peer);
    super::setup_watch::scope(run_ws(
        DirectSessionSocket::quic(ws),
        state.cfg.clone(),
        preauth_permit,
        state.pam_slots.clone(),
        state.session_slot.clone(),
        state.session_registry.clone(),
        state.emitter.clone(),
        peer.ip().to_string(),
        remote_scope_id,
        current_host_identity,
        state.shutdown.clone(),
        Arc::clone(&state.service_health),
        Arc::clone(&state.qos_targets),
        Arc::clone(&state.admission_runtime),
        Arc::clone(&state.incumbent),
        lane_sink,
    ))
    .instrument(span)
    .await;
    debug!(target: NET, %peer, "QUIC connection closed");
    Ok(())
}

/// Releases the exact non-cloneable capacity-one local session admission lease
/// terminally, however `run_ws` returns. `run_resumable_session` loops through
/// detach/reconnect/reattach internally, so this guard remains held through the
/// bounded direct reconnect window and releases only after terminal drain.
struct SessionAdmissionGuard {
    runtime: Arc<SessionAdmissionRuntime>,
    lease: Option<SessionAdmissionLease>,
}

impl Drop for SessionAdmissionGuard {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            let _ = self.runtime.complete(&lease);
        }
    }
}

/// Drive one WebSocket session: capenc READY → truthful server_hello → frame
/// relay + control dispatch, with graceful teardown when any half ends.
#[allow(clippy::too_many_arguments)] // Per-connection context threaded from `ServerState`.
async fn run_ws(
    mut ws: DirectSessionSocket,
    cfg: Arc<Config>,
    preauth_permit: PreauthPlace,
    pam_slots: Arc<Semaphore>,
    session_slot: Arc<Semaphore>,
    session_registry: Arc<SessionRegistry>,
    emitter: LifecycleEmitter,
    remote_host: String,
    remote_scope_id: Option<u32>,
    current_host_identity: HostIdentity,
    mut shutdown: watch::Receiver<bool>,
    service_health: Arc<arcen_observability::ServiceHealth>,
    qos_targets: Arc<RwLock<QosTargets>>,
    admission_runtime: Arc<SessionAdmissionRuntime>,
    incumbent: Arc<arcen_transport::quic::IncumbentAttachment>,
    lane_sink: Option<Arc<arcen_transport::quic::ObservabilityLaneSink>>,
) {
    let cfg = if cfg.auth_mode == AuthMode::None {
        cfg
    } else {
        with_live_console_heads(cfg).await
    };
    let (authenticated, session_log_id) = if cfg.auth_mode == AuthMode::None {
        let session_log_id = match fallback_session_log_id() {
            Ok(value) => value,
            Err(error) => {
                warn!(target: SESSION, %error, "failed to generate no-auth session log id");
                return;
            }
        };
        info!(
            target: SESSION,
            sid = %session_log_id,
            "using host-generated session log id for legacy-compatible no-auth handshake"
        );
        (None, session_log_id)
    } else {
        let resume_supported = cfg.reconnect_window_secs > 0;
        let detached_resume = session_registry
            .resume()
            .resume_handshake_available()
            .unwrap_or_else(|registry_error| {
                error!(
                    target: SESSION,
                    ?registry_error,
                    "resume authority availability check failed closed"
                );
                false
            });
        let connection = ws.path_signal_connection();
        let (mut response, session_log_id) = match receive_auth_response(
            &mut ws,
            &cfg,
            resume_supported,
            detached_resume,
            &emitter,
            &remote_host,
            connection.as_ref(),
        )
        .await
        {
            Ok(value) => value,
            Err(()) => return,
        };
        tracing::Span::current().record("sid", tracing::field::display(&session_log_id));
        if authentication_route(&response) == AuthenticationRoute::ResumeRegistry {
            if !resume_supported {
                clear_resume_secrets(&mut response);
                send_resume_rejection(
                    &mut ws,
                    "session resume is unavailable",
                    ResumeErrorCode::Unsupported,
                )
                .await;
                return;
            }
            // A Deck is never resumed into a session being signed out, nor
            // before the requester of a completed change of account signed
            // in (ADR 0025 §13). Read without changing anything: only an
            // authenticated resume may withdraw an offer (below).
            let held = {
                use arcen_session::session_handover::consent::ConsoleHold;
                let connection = session_registry.next_handover_connection();
                let handover = session_registry.handover();
                matches!(
                    handover.ledger.hold(connection),
                    ConsoleHold::SigningOut(_) | ConsoleHold::Entering(_)
                )
            };
            if held {
                warn!(
                    target: SESSION,
                    "a change of account holds the console; the resume is refused"
                );
                clear_resume_secrets(&mut response);
                send_resume_rejection(
                    &mut ws,
                    "the console is changing account",
                    ResumeErrorCode::SessionGone,
                )
                .await;
                return;
            }
            let prepared = session_registry.resume().prepare_resume(
                &response,
                &current_host_identity,
                &session_log_id,
            );
            clear_resume_secrets(&mut response);
            // The returning Deck plans its own attachment's desk privacy.
            let deck_desk_privacy =
                arcen_session::console_session::desk_privacy::DeckDeskPrivacy::from_request(
                    response.desk_privacy_request.as_deref(),
                );
            match prepared {
                Ok(permit) => {
                    // The resume authenticated: a returning Deck withdraws an
                    // open offer to sign its session out.
                    // A logout or sign-in that started since the check
                    // above still refuses it: the withdrawal and this
                    // check are one ledger call.
                    {
                        use arcen_session::session_handover::consent::ClientReturn;
                        let returned = session_registry.handover().ledger.remote_client_returned();
                        if matches!(
                            returned,
                            ClientReturn::LogoutInFlight | ClientReturn::EntryPending
                        ) {
                            warn!(
                                target: SESSION,
                                "a change of account began meanwhile; the resume is refused"
                            );
                            drop(permit);
                            send_resume_rejection(
                                &mut ws,
                                "the console is changing account",
                                ResumeErrorCode::SessionGone,
                            )
                            .await;
                            return;
                        }
                        session_registry.note_attachment();
                        if returned == ClientReturn::OfferWithdrawn {
                            info!(
                                target: SESSION,
                                reason_class = arcen_session::session_handover::HandoverReason::SwitchStale.token(),
                                "a returning Deck withdrew the open change-of-account offer"
                            );
                        }
                    }
                    if let Err((socket, rejection)) = session_registry.resume().handoff(
                        permit,
                        ws,
                        session_log_id,
                        deck_desk_privacy,
                    ) {
                        let mut socket = *socket;
                        rejection.notify_terminal_owner();
                        send_resume_rejection(&mut socket, rejection.message, rejection.code).await;
                    }
                }
                Err(rejection) => {
                    rejection.notify_terminal_owner();
                    send_resume_rejection(&mut ws, rejection.message, rejection.code).await;
                }
            }
            return;
        }
        // A detached session may be taken over by a fresh sign-in of its own
        // user (after full authentication, below). With a sign-in disclaimer
        // configured the detached request carried none to acknowledge, so
        // only a resume may continue such a session.
        if detached_resume && cfg.disclaimer.is_some() {
            clear_resume_secrets(&mut response);
            send_resume_rejection(
                &mut ws,
                "active session requires resume authentication",
                ResumeErrorCode::Unsupported,
            )
            .await;
            return;
        }
        let authenticated = match authenticate_pam_response(
            &mut ws,
            &cfg,
            pam_slots,
            &remote_host,
            &emitter,
            response,
            session_log_id.clone(),
        )
        .await
        {
            Ok(value) => value,
            Err(()) => return,
        };
        if detached_resume {
            // The password was right: say why the desktop is not available
            // rather than failing the sign-in.
            if let Err(refusal) =
                take_over_detached_session(&session_registry, &authenticated.launcher.identity)
                    .await
            {
                send_critical_control(
                    &mut ws,
                    close_with_reason(refusal.deck_reason()),
                    "detached_takeover_refused_close",
                )
                .await;
                return;
            }
        }
        (Some(authenticated), session_log_id)
    };
    tracing::Span::current().record("sid", tracing::field::display(&session_log_id));
    info!(target: SESSION, "session log correlation bound");
    if let Some(sink) = &lane_sink {
        sink.bind(
            emitter.session_context(
                session_log_id.clone(),
                authenticated
                    .as_ref()
                    .map(|authenticated| authenticated.launcher.identity.username.clone()),
                Some(remote_host.clone()),
                None,
            ),
        );
    }
    drop(preauth_permit);
    // The incumbent is keyed by the account the operating system resolved,
    // never by the name the Deck typed (which may be an alias).
    let claimant = authenticated
        .as_ref()
        .map(|authenticated| account_key(&authenticated.launcher.identity));
    let mut session_permit = match acquire_session_slot(
        &session_slot,
        &incumbent,
        claimant.as_deref(),
        session_registry.resume().resuming(),
    )
    .await
    {
        Some(permit) => Some(permit),
        None => {
            record_session_busy(
                &emitter,
                &session_log_id,
                &remote_host,
                authenticated.as_ref().map(|authenticated| {
                    (
                        &authenticated.launcher.identity,
                        authenticated.response.account_switch_v1,
                    )
                }),
            );
            send_critical_control(
                &mut ws,
                close_with_reason(SESSION_BUSY_REASON),
                "session_busy_close",
            )
            .await;
            return;
        }
    };
    let incumbent_registration = match (claimant.as_deref(), ws.path_signal_connection()) {
        (Some(owner), Some(connection)) => Some(incumbent.register(owner, connection)),
        _ => None,
    };
    // Capacity-one local session admission: a new authenticated session must
    // hold a non-cloneable admission lease for the physical desktop it owns.
    // Denial only means another session already owns the host display/input
    // plane, so reject with the same closed posture as `session_busy_close`.
    let admission_lease = match admit_after_slot(&admission_runtime).await {
        Ok(lease) => lease,
        Err(error) => {
            warn!(
                target: SESSION,
                %error,
                "rejecting new session: session admission denied"
            );
            send_critical_control(&mut ws, Message::Close(None), "session_admission_close").await;
            return;
        }
    };
    let _session_admission_guard = SessionAdmissionGuard {
        runtime: Arc::clone(&admission_runtime),
        lease: Some(admission_lease),
    };
    let negotiated_display_plan = authenticated
        .as_ref()
        .map(|authenticated| authenticated.display_plan);
    let negotiated_display_mode =
        negotiated_display_plan.map_or(auth::SessionDisplayMode::Windowed, |plan| plan.mode);
    // For the session summary on SESSION_END (#467).
    let monitors_requested = authenticated
        .as_ref()
        .map(|authenticated| authenticated.response.requested_monitor_count());
    if let Some(authenticated) = &authenticated {
        let response = &authenticated.response;
        let display_plan = authenticated.display_plan;
        info!(
            target: SESSION,
            username = %response.username,
            client_w = response.screen_width,
            client_h = response.screen_height,
            monitors = response.monitors.len(),
            displays_mode = %response.displays_mode,
            resolved_displays_mode = display_plan.mode.as_str(),
            session_w = display_plan.width,
            session_h = display_plan.height,
            "authenticated client display request received"
        );
        let multi_monitor_planned = matches!(
            &authenticated.multi_monitor_outcome,
            multi_monitor::MultiMonitorOutcome::Planned { .. }
        );
        if !multi_monitor_planned {
            if let Some(auth::SessionDisplayDegradation::MultiMonitorMatchLayout {
                requested_monitors,
            }) = display_plan.degradation
            {
                warn!(
                    target: SESSION,
                    username = %response.username,
                    requested_displays_mode = %response.displays_mode,
                    requested_monitors,
                    served_client_monitor_id = ?display_plan.served_monitor_id,
                    served_w = display_plan.width,
                    served_h = display_plan.height,
                    "multi-monitor Match-My-Layout was not admitted; serving the primary client monitor instead"
                );
            }
        }
        match &authenticated.multi_monitor_outcome {
            multi_monitor::MultiMonitorOutcome::NotRequested => {}
            multi_monitor::MultiMonitorOutcome::Degraded(reason) => {
                warn!(
                    target: SESSION,
                    username = %response.username,
                    %reason,
                    "multi_monitor_v1 requested topology was not admitted; the legacy single-primary session behavior applies instead"
                );
            }
            multi_monitor::MultiMonitorOutcome::Planned { plan, carrier } => {
                info!(
                    target: SESSION,
                    username = %response.username,
                    generation = plan.generation.get(),
                    monitors = plan.monitors.len(),
                    virtual_w = plan.virtual_width,
                    virtual_h = plan.virtual_height,
                    %carrier,
                    "multi_monitor_v1 requested topology was fully planned and will be applied"
                );
            }
        }
    }

    let mut session_config = (*cfg).clone();
    // Armed once the desktop exists: from then on no exit leaves the
    // `critical` log without a record (`setup_watch`).
    let mut _setup_watch: Option<super::setup_watch::SetupWatch> = None;
    let (mut auth_response, session_lease): (Option<AuthResponse>, Option<SessionLease>) =
        match authenticated {
            Some(authenticated) => {
                let AuthenticatedConnection {
                    response,
                    mut launcher,
                    multi_monitor_outcome,
                    session_config: mut authenticated_config,
                    display_plan,
                    ..
                } = authenticated;
                launcher.set_stream_cursor_mode(
                    authenticated_config.wayland_stream_cursor_mode(&response),
                );
                // A headless Wayland session opened for Grading or HDR on a
                // host whose record proves a wide composition starts its
                // compositor in that colour state; every other session keeps
                // the compositor's default.
                launcher.set_wayland_fidelity_route(authenticated_config.wayland_fidelity_route());
                // Lab (`wayland.lab_seat_pen`): a headless Wayland desktop
                // this sign-in creates gets its own pen on its own seat.
                launcher.set_lab_seat_pen(
                    authenticated_config.wayland_lab_seat_pen
                        && authenticated_config.desktop_provider
                            == arcen_session::desktop_provider::DesktopProvider::Wayland,
                );
                // `wayland.session_mode`: a Wayland desktop runs natively on
                // its own seat (real pen) when the host proved it, one per
                // host; otherwise it is headless and says why.
                launcher.set_desktop_seat_plan(authenticated_config.desktop_seat_plan());
                launcher.set_seat_pen_pressure(authenticated_config.seat_pen_pressure());
                // A dedicated Xorg desktop this sign-in creates gets its
                // depth now, for its whole life: ten bits only for ten-bit
                // work, so every other desktop's applications keep the GPU.
                if authenticated_config.desktop_provider
                    != arcen_session::desktop_provider::DesktopProvider::Wayland
                    && !launcher.joins_console()
                {
                    let decision = authenticated_config.new_x11_desktop_depth();
                    info!(
                        target: SESSION,
                        username = %response.username,
                        depth = decision.depth.x11_depth(),
                        reason = decision.reason.token(),
                        policy = authenticated_config.x11_desktop_depth.token(),
                        "a new Xorg desktop for this sign-in is created at this depth (a reattachment keeps its own)"
                    );
                    launcher.set_x11_desktop_depth(decision.depth);
                }
                // A single-head session's head takes the served Deck
                // display's EDID; a multi-head plan keeps its own heads.
                if !matches!(
                    multi_monitor_outcome,
                    multi_monitor::MultiMonitorOutcome::Planned { .. }
                ) {
                    let served = display_plan
                        .served_monitor_id
                        .and_then(|id| response.monitors.iter().find(|monitor| monitor.id == id));
                    // A Wayland host that serves software only creates the
                    // output at a size OpenH264 encodes; the Deck is told the
                    // served size like any fitted session.
                    let (session_width, session_height) = authenticated_config
                        .wayland_session_size(display_plan.width, display_plan.height);
                    if (session_width, session_height) != (display_plan.width, display_plan.height)
                    {
                        info!(
                            target: CAPENC,
                            requested_w = display_plan.width,
                            requested_h = display_plan.height,
                            session_w = session_width,
                            session_h = session_height,
                            "Wayland session output fitted to the software encoder's limits"
                        );
                    }
                    let mut xorg_head_refresh_hz = None;
                    // A Deck that matches its layout with one display: a
                    // joined console another product owns takes that
                    // display's layout too (shared `connect_layout`).
                    launcher.set_match_layout(
                        display_plan.mode == auth::SessionDisplayMode::MatchLayout,
                    );
                    launcher.set_session_display(served.map(|monitor| {
                        let served_display = crate::session::launcher::SessionDisplayMsg::served(
                            monitor,
                            session_width,
                            session_height,
                        );
                        // A headless Wayland session created for Speed runs
                        // its output at the paced refresh the host's record
                        // qualified; anything else keeps the display's rate.
                        let refresh_hz = authenticated_config.wayland_session_refresh_hz(
                            session_width,
                            session_height,
                            served_display.refresh_hz(),
                        );
                        // A dedicated Xorg head runs at the shared paced
                        // refresh for the requested preset's rate.
                        let refresh_hz = authenticated_config.xorg_session_refresh_hz(
                            session_width,
                            session_height,
                            refresh_hz,
                        );
                        if authenticated_config.desktop_provider
                            == arcen_session::desktop_provider::DesktopProvider::Xorg
                        {
                            xorg_head_refresh_hz = Some(refresh_hz);
                        }
                        if authenticated_config.wayland_speed_unqualified(
                            display_plan.width,
                            display_plan.height,
                            served_display.refresh_hz(),
                        ) {
                            crate::session::wayland::note_unqualified_speed_display(
                                &authenticated_config.wayland_qualification_target,
                                display_plan.width,
                                display_plan.height,
                                served_display.refresh_hz(),
                                arcen_session::wayland_qualification::QUALIFY_CODECS[0],
                            );
                        }
                        if refresh_hz != served_display.refresh_hz() {
                            info!(
                                target: SESSION,
                                display_refresh_hz = served_display.refresh_hz(),
                                refresh_hz,
                                width = session_width,
                                height = session_height,
                                provider = authenticated_config.desktop_provider.token(),
                                "a new desktop's head runs at the paced refresh for the requested preset (a reattachment keeps its own)"
                            );
                        }
                        served_display.with_refresh_hz(refresh_hz)
                    }));
                    // A new Xorg head delivers at most its refresh: a rate the
                    // head cannot run (an EDID timing too fast for the size)
                    // is served at the head's, with the capture as the reason.
                    // A joined console is capped by what its outputs really
                    // run at, once attached (`console_refresh_caps`).
                    if let Some(refresh_hz) =
                        xorg_head_refresh_hz.filter(|_| !launcher.joins_console())
                    {
                        authenticated_config =
                            authenticated_config.with_capture_refresh_caps(vec![
                                crate::cli::CaptureRefreshCap {
                                    client_display_id: None,
                                    refresh_hz,
                                },
                            ]);
                    }
                }
                let admitted_monitor_count = match &multi_monitor_outcome {
                    multi_monitor::MultiMonitorOutcome::Planned { plan, .. } => {
                        Some(plan.monitors.len())
                    }
                    multi_monitor::MultiMonitorOutcome::NotRequested
                    | multi_monitor::MultiMonitorOutcome::Degraded(_) => None,
                };
                let planned = multi_monitor_outcome.into_planned().map(|(plan, carrier)| {
                    (
                        with_console_head_refresh(&authenticated_config, plan),
                        carrier,
                    )
                });
                // A console sign-in is decided against the change-of-account
                // ledger first (ADR 0025 §13): it may be refused, or offered
                // a confirmed sign-out of another account's session.
                let identity = launcher.identity.clone();
                let requester = super::account_switch::Requester {
                    identity: &identity,
                    session_log_id: &session_log_id,
                    remote_host: &remote_host,
                    emitter: &emitter,
                    deck_switch: response.account_switch_v1,
                };
                let admission = if launcher.joins_console() {
                    let connection = session_registry.next_handover_connection();
                    super::account_switch::admit(&mut ws, &session_registry, connection, &requester)
                        .await
                } else {
                    super::account_switch::Admission::Proceed(None)
                };
                let (acquired, permit) = match admission {
                    super::account_switch::Admission::Closed => return,
                    super::account_switch::Admission::Refused(notice) => (
                        Err(LifecycleError::Launcher(LauncherError::Console(notice))),
                        None,
                    ),
                    super::account_switch::Admission::Proceed(permit) => (
                        session_registry
                            .acquire(launcher, planned, response.replace_incompatible_desktop)
                            .await,
                        permit,
                    ),
                };
                if let Some(permit) = permit {
                    super::account_switch::login_finished(
                        &session_registry,
                        &requester,
                        permit,
                        acquired.is_ok(),
                    );
                }
                if let Err(error) = &acquired {
                    record_desktop_failure(
                        &emitter,
                        session_log_id.clone(),
                        &remote_host,
                        &response.username,
                        error,
                    );
                }
                let lease = match acquired {
                    Ok(lease) => lease,
                    Err(LifecycleError::Launcher(LauncherError::Console(notice))) => {
                        send_critical_control(
                            &mut ws,
                            close_with_reason(&notice.deck_reason()),
                            "console_refused_close",
                        )
                        .await;
                        return;
                    }
                    Err(LifecycleError::Launcher(LauncherError::SeatOccupiedOtherProduct(
                        service,
                    ))) => {
                        send_critical_control(
                            &mut ws,
                            close_with_reason(&arcen_session::x11_seat::deck_reason_other_product(
                                service.as_ref(),
                            )),
                            "seat_occupied_close",
                        )
                        .await;
                        return;
                    }
                    Err(LifecycleError::Busy) => {
                        warn!(
                            target: SESSION,
                            username = %response.username,
                            "authenticated user cannot replace the persistent graphical session"
                        );
                        send_critical_control(
                            &mut ws,
                            close_with_reason(PERSISTENT_SESSION_BUSY_REASON),
                            "persistent_session_busy_close",
                        )
                        .await;
                        return;
                    }
                    Err(LifecycleError::Launcher(LauncherError::LocalPlaybackRefused)) => {
                        warn!(
                            target: SESSION,
                            username = %response.username,
                            local_playback = cfg.local_playback.token(),
                            "the host could not prove its own speakers silent; the session is refused (audio.local_playback)"
                        );
                        send_critical_control(
                            &mut ws,
                            close_with_reason(arcen_session::local_playback::DECK_REASON_NOT_MUTED),
                            "local_playback_refused_close",
                        )
                        .await;
                        return;
                    }
                    Err(LifecycleError::Launcher(LauncherError::PolkitUnprotected(reason))) => {
                        warn!(
                            target: SESSION,
                            username = %response.username,
                            reason = reason.token(),
                            "polkit would give this remote desktop the console's rights; the sign-in is refused"
                        );
                        send_critical_control(
                            &mut ws,
                            close_with_reason(
                                arcen_session::polkit_remote::DECK_REASON_POLKIT_UNPROTECTED,
                            ),
                            "polkit_unprotected_close",
                        )
                        .await;
                        return;
                    }
                    Err(LifecycleError::Launcher(LauncherError::SeatOccupied)) => {
                        warn!(
                            target: SESSION,
                            username = %response.username,
                            "another remote desktop holds this host's X11 seat; one X11 desktop per host, so the sign-in is refused"
                        );
                        send_critical_control(
                            &mut ws,
                            close_with_reason(arcen_session::x11_seat::DECK_REASON_SEAT_OCCUPIED),
                            "seat_occupied_close",
                        )
                        .await;
                        return;
                    }
                    Err(error) => {
                        warn!(
                            target: SESSION,
                            username = %response.username,
                            %error,
                            "authenticated graphical session setup failed"
                        );
                        send_critical_control(
                            &mut ws,
                            close_with_reason(&format!("graphical session setup failed: {error}")),
                            "graphical_session_setup_close",
                        )
                        .await;
                        return;
                    }
                };
                // The desktop exists: from here no exit leaves the `critical`
                // log without a record (`setup_watch`).
                _setup_watch = Some(super::setup_watch::SetupWatch::arm(
                    &emitter,
                    session_log_id.clone(),
                    &response.username,
                    &remote_host,
                ));
                if lease.metadata.console
                    && admitted_monitor_count.is_some()
                    && lease.metadata.multi_monitor_plan.is_none()
                {
                    // A joined console that could not take the Deck's layout
                    // (the launcher logged why): a Deck that matches its
                    // layout never takes a subset, so the sign-in ends with
                    // the reason it recognises and offers Primary Display
                    // Only for (ADR 0025 §6). The lease hands the console
                    // back.
                    error!(
                        target: SESSION,
                        username = %response.username,
                        session_id = %lease.metadata.session_id,
                        admitted_monitors = admitted_monitor_count.unwrap_or(0),
                        guest = lease.metadata.console_guest,
                        "the console could not take the Deck's layout; the sign-in ends with the reason, and Primary Display Only is offered"
                    );
                    emit_session_auth_fail(
                        &emitter,
                        session_log_id.clone(),
                        Some(&remote_host),
                        "desktop",
                        if lease.metadata.console_guest {
                            "console_layout_differs"
                        } else {
                            "console_layout_unsupported"
                        },
                    );
                    send_critical_control(
                        &mut ws,
                        close_with_reason(
                            arcen_protocol::messages::CONSOLE_LAYOUT_UNSUPPORTED_REASON,
                        ),
                        "console_layout_unsupported_close",
                    )
                    .await;
                    return;
                } else if admitted_multi_monitor_topology_was_discarded(
                    admitted_monitor_count,
                    lease.metadata.multi_monitor_plan.as_ref(),
                ) {
                    warn!(
                        target: SESSION,
                        username = %response.username,
                        session_id = %lease.metadata.session_id,
                        reconnected = lease.metadata.reconnected,
                        admitted_monitors = admitted_monitor_count.unwrap_or(0),
                        "multi_monitor_v1 topology was admitted but this attachment reattached to a persistent desktop created without one; refusing rather than silently serving the single-primary subset"
                    );
                    send_critical_control(
                        &mut ws,
                        close_with_reason(MULTI_MONITOR_REATTACH_REFUSAL),
                        "multi_monitor_reattach_refused_close",
                    )
                    .await;
                    return;
                }
                // The desktop's depth is fixed: a ten-bit request reattaching
                // to an eight-bit desktop is resolved again and served
                // visibly as Auto, before any display or encoder exists.
                authenticated_config.attached_desktop_depth = lease.metadata.x11_desktop_depth;
                if let Some(depth) = lease.metadata.x11_desktop_depth {
                    info!(
                        target: SESSION,
                        username = %response.username,
                        session_id = %lease.metadata.session_id,
                        reconnected = lease.metadata.reconnected,
                        desktop_depth = depth.x11_depth(),
                        console = lease.metadata.console,
                        "attached to an Xorg desktop (console: the user's own session)"
                    );
                    if authenticated_config.exceeds_desktop_depth(depth) {
                        match config_on_attached_desktop(
                            &cfg,
                            &response,
                            depth,
                            lease.metadata.multi_monitor_plan.is_some(),
                        ) {
                            Ok(config) => {
                                let caps = authenticated_config.capture_refresh_caps.clone();
                                authenticated_config = config.with_capture_refresh_caps(caps);
                            }
                            Err(error) => {
                                warn!(
                                    target: AUTH,
                                    %error,
                                    "the video request could not be resolved for this eight-bit desktop"
                                );
                                send_session_setup_refusal(
                                    &mut ws,
                                    &SetupRefusal::video_request(error),
                                )
                                .await;
                                return;
                            }
                        }
                    }
                }
                // A headless Wayland desktop's colour state is fixed by the
                // sign-in that started it: a ten-bit request on a desktop
                // composed in SDR (started by Auto, or by several displays)
                // is resolved again and served visibly as Auto, never handed
                // to a wide capture that finds no wide format.
                authenticated_config.attached_wayland_composition = lease
                    .metadata
                    .wayland
                    .as_ref()
                    .and_then(|ready| ready.composition);
                if let Some(composition) = authenticated_config.attached_wayland_composition {
                    info!(
                        target: SESSION,
                        username = %response.username,
                        session_id = %lease.metadata.session_id,
                        reconnected = lease.metadata.reconnected,
                        desktop_composition = composition.token(),
                        "attached to a headless Wayland desktop"
                    );
                    if authenticated_config.exceeds_desktop_composition(composition) {
                        match config_on_attached_wayland_desktop(
                            &cfg,
                            &response,
                            composition,
                            lease.metadata.multi_monitor_plan.is_some(),
                        ) {
                            Ok(config) => {
                                let caps = authenticated_config.capture_refresh_caps.clone();
                                authenticated_config = config.with_capture_refresh_caps(caps);
                            }
                            Err(error) => {
                                warn!(
                                    target: AUTH,
                                    %error,
                                    "the video request could not be resolved for this SDR-composed Wayland desktop"
                                );
                                send_session_setup_refusal(
                                    &mut ws,
                                    &SetupRefusal::video_request(error),
                                )
                                .await;
                                return;
                            }
                        }
                    }
                }
                // A joined console is unlocked by its launcher, only once the
                // desk is private again (ADR 0025): never before.
                let unlocked = if lease.metadata.console {
                    Ok(())
                } else {
                    unlock_logind_session_id(&lease.metadata.session_id).await
                };
                if let Err(error) = unlocked {
                    warn!(
                        target: SESSION,
                        username = %response.username,
                        session_id = %lease.metadata.session_id,
                        %error,
                        "authenticated graphical session unlock failed"
                    );
                    send_critical_control(
                        &mut ws,
                        close_with_reason("graphical session unlock failed"),
                        "graphical_session_unlock_close",
                    )
                    .await;
                    return;
                }
                emit_session_auth_ok(
                    &emitter,
                    session_log_id.clone(),
                    &response.username,
                    Some(&remote_host),
                    lease.metadata.session_id.parse::<i64>().ok(),
                );

                log_lifecycle(
                    &lease.metadata.session_id,
                    "authenticated",
                    LIFECYCLES.authenticated(&lease.metadata.session_id),
                );
                measure_capture_gpu_codecs(
                    &cfg,
                    &response,
                    &lease,
                    &session_log_id,
                    &mut authenticated_config,
                )
                .await;
                session_config = authenticated_config;
                (Some(response), Some(lease))
            }
            None => (None, None),
        };

    if let Some(lease) = &session_lease {
        session_config.display = lease.metadata.display.clone();
        session_config.xauthority = lease
            .execution
            .environment
            .get("XAUTHORITY")
            .map(str::to_string);
        session_config.monitor = 1;
    }
    let cursor_preference = auth_response
        .as_ref()
        .map_or(CursorMode::Local, |response| response.cursor_preference);
    // A committed `multi_monitor_v1` plan means `DedicatedXorg` already
    // applied and RandR-verified this session's exact multi-head raster
    // (`session::xorg_multihead` + `session::randr_verify`) at admission
    // time (`SessionRegistry::acquire`), and — per the doc comment on
    // `resolve_input_raster` — that dedicated X display never holds a
    // `MetaModeGuard`. This branch is what makes that true: it must run
    // identically on a fresh attach *and* a reconnect (both reach this same
    // `run_ws` code path with the lease's persisted `multi_monitor_plan`),
    // skipping the legacy single-viewport resize entirely rather than
    // letting it clobber the verified multi-head topology with a
    // primary-monitor-only `MetaModeGuard::apply_with_hold` viewport
    // MetaMode. `display_guard` stays `None`, so
    // `HeldDisplayResources::raster_size()`/`resolution()` correctly report
    // nothing held and `resolve_input_raster` falls through to the plan's
    // own combined virtual raster. Legacy single-monitor sessions (no
    // committed plan) are unaffected and take the `else` branch unchanged.
    let multi_monitor_plan_committed = skip_metamode_resize_for_multi_monitor(
        session_lease
            .as_ref()
            .and_then(|lease| lease.metadata.multi_monitor_plan.as_ref()),
    );
    let mut display_guard = None;
    // A headless Wayland session's virtual output was created at the served
    // display's size when the session started; there is no X screen to
    // resize, and the stream it captures has exactly the output's size.
    let wayland_stream_size = session_lease
        .as_ref()
        .and_then(|lease| lease.metadata.wayland.as_ref())
        .and_then(|ready| {
            let stream = ready.streams.first()?;
            let output = ready.outputs.first()?;
            Some((stream.width, stream.height, output.refresh_hz))
        });
    if multi_monitor_plan_committed {
        // Intentionally empty: see comment above. No MetaMode resize, no
        // `session_permit` consumption — it is carried through unchanged
        // into `HeldDisplayResources::new` below.
    } else if let Some((width, height, refresh_hz)) = wayland_stream_size {
        info!(
            target: DISPLAY,
            width,
            height,
            refresh_hz,
            "Wayland session: the virtual output already has the served size; no display resize"
        );
        session_config.width = width;
        session_config.height = height;
        session_config.wayland_output_refresh_hz = Some(refresh_hz);
    } else if session_lease
        .as_ref()
        .is_some_and(|lease| lease.metadata.console)
    {
        // The user's own console keeps its monitors' modes (ADR 0025): a
        // resize would move the windows the person at the desk left, and
        // outlive the attachment. Capture serves the screen at its size;
        // the Deck scales it.
        info!(
            target: DISPLAY,
            "console session: served at its monitors' own size; the console's resolution is never changed"
        );
        session_config.width = 0;
        session_config.height = 0;
    } else if let Some(display_plan) = negotiated_display_plan {
        match nvctrl::requested_resolution(display_plan.width, display_plan.height) {
            Ok(Some(mut resolution)) => {
                // The session display is mutated once, here, before any encoder
                // exists. If we already know the encode path is software, the
                // requested geometry has to be fitted to what that encoder can
                // accept now, because there is no second modeset later: arming
                // 1800x1168 and only then discovering OpenH264 tops out at
                // 1920x1080 leaves capenc capturing a rectangle it must reject.
                // A ten-bit session is fitted the same way to the depth-30
                // XShm path's pixel budget (a 5K Deck display is served at
                // 3840x2160 rather than refused).
                let capture_bit_depth = session_config.capture_bit_depth();
                let (fitted_width, fitted_height) = crate::media::capenc::fit_to_capture_limits(
                    session_config.encoder,
                    capture_bit_depth,
                    resolution.width,
                    resolution.height,
                );
                if (fitted_width, fitted_height) != (resolution.width, resolution.height) {
                    info!(
                        target: CAPENC,
                        requested_w = resolution.width,
                        requested_h = resolution.height,
                        session_w = fitted_width,
                        session_h = fitted_height,
                        bit_depth = capture_bit_depth.token(),
                        "session display fitted to the encoder's and capture path's limits"
                    );
                }
                session_config.width = fitted_width;
                session_config.height = fitted_height;
                // The modeset below is driven by `resolution`, so fitting only
                // `session_config` would leave the display armed at a geometry
                // the encoder must then reject.
                resolution = match nvctrl::Resolution::new(fitted_width, fitted_height) {
                    Ok(fitted) => fitted,
                    Err(error) => {
                        warn!(
                            target: DISPLAY,
                            %error,
                            fitted_width,
                            fitted_height,
                            "fitted session geometry is not a valid resolution"
                        );
                        send_critical_control(
                            &mut ws,
                            close_with_reason(CAPTURE_ENCODER_INIT_FAILED),
                            "fitted_resolution_invalid_close",
                        )
                        .await;
                        return;
                    }
                };
                let binary = match session_config.resolve_capenc_binary() {
                    Some(binary) => binary,
                    None => {
                        warn!(target: CAPENC, "no capenc binary — refusing display mutation");
                        send_critical_control(
                            &mut ws,
                            close_with_reason(CAPTURE_ENCODER_INIT_FAILED),
                            "capenc_preflight_missing_close",
                        )
                        .await;
                        return;
                    }
                };
                if let Err(error) = capenc::preflight(session_config.capenc_config(
                    binary,
                    session_lease.as_ref().map(|lease| lease.execution.clone()),
                    session_log_id.clone(),
                    cursor_preference,
                ))
                .await
                {
                    warn!(
                        target: CAPENC,
                        %error,
                        "media limits/backend preflight failed before display mutation"
                    );
                    send_critical_control(
                        &mut ws,
                        close_with_reason(capenc_start_close_reason(&error)),
                        "capenc_preflight_close",
                    )
                    .await;
                    return;
                }
                let controller = NvControl::new(
                    session_config.display.clone(),
                    session_config.xauthority.clone(),
                    session_lease
                        .as_ref()
                        .map(|lease| lease.execution.identity.uid),
                );
                let permit = session_permit
                    .take()
                    .expect("authenticated session permit available");
                match MetaModeGuard::apply_with_hold(
                    controller,
                    resolution,
                    permit,
                    emitter.clone(),
                    session_log_id.clone(),
                )
                .await
                {
                    Ok(guard) => {
                        display_guard = Some(guard);
                    }
                    Err(error) => {
                        warn!(target: DISPLAY, %error, "client resolution resize failed");
                        send_critical_control(
                            &mut ws,
                            close_with_reason(DISPLAY_RESIZE_FAILED_REASON),
                            "display_resize_close",
                        )
                        .await;
                        return;
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                warn!(target: DISPLAY, %error, "invalid authenticated client resolution");
                send_critical_control(
                    &mut ws,
                    close_with_reason(INVALID_RESOLUTION_REASON),
                    "invalid_resolution_close",
                )
                .await;
                return;
            }
        }
    }
    let cfg = Arc::new(session_config);
    let mut display_resources = Some(HeldDisplayResources::new(display_guard, session_permit));
    let mut session_lease = session_lease;
    let wants_resume = auth_response
        .as_ref()
        .is_some_and(|response| cfg.reconnect_window_secs > 0 && response.resume_requested);
    let resume_setup = if wants_resume {
        let response = auth_response.as_ref().expect("resume response present");
        let lease = session_lease.as_ref().expect("PAM session lease present");
        let setup = async {
            let bindings = build_linux_resume_bindings(
                response,
                lease,
                current_host_identity,
                cfg.disclaimer.as_deref(),
            )
            .map_err(|()| "bindings".to_owned())?;
            session_registry
                .validate_native_session(&lease.metadata)
                .await
                .map_err(|error| format!("native session: {error}"))?;
            let policy =
                ReconnectPolicy::new(cfg.reconnect_window_secs).map_err(|_| "policy".to_owned())?;
            let (owner, commands) = mpsc::unbounded_channel();
            let grant = session_registry
                .resume()
                .issue_initial(bindings, policy, owner, &session_log_id)
                .map_err(|error| format!("grant: {error:?}"))?;
            Ok::<_, String>((grant, commands))
        }
        .await;
        match setup {
            Ok(value) => Some(value),
            Err(stage) => {
                warn!(
                    target: SESSION,
                    stage = %stage,
                    "resume initialization failed; the sign-in is refused"
                );
                send_resume_rejection(
                    &mut ws,
                    "resume initialization failed",
                    ResumeErrorCode::InternalFailure,
                )
                .await;
                let pier_stopping = *shutdown.borrow();
                leave_created_desktop_before_attachment(
                    session_lease.take(),
                    display_resources.as_mut(),
                    pier_stopping,
                )
                .await;
                return;
            }
        }
    } else {
        None
    };

    if let Some(response) = auth_response.as_mut() {
        clear_resume_secrets(response);
        let grant = resume_setup.as_ref().map(|(grant, _)| grant);
        if !send_auth_result_with_resume(
            &mut ws,
            true,
            "Authenticated",
            grant,
            grant.map(|_| cfg.reconnect_window_secs),
            false,
            None,
        )
        .await
        {
            if let Some(lease) = session_lease.take() {
                if resume_setup.is_some() {
                    let active = active_session_id(&lease.metadata).ok();
                    if let Some(active) = &active {
                        if let Err(error) = session_registry.resume().begin_drain(active) {
                            tracing::error!(
                                target: SESSION,
                                ?error,
                                "initial resume slot drain failed"
                            );
                        }
                    }
                    let pier_stopping = *shutdown.borrow();
                    leave_created_desktop_before_attachment(
                        Some(lease),
                        display_resources.as_mut(),
                        pier_stopping,
                    )
                    .await;
                    if let Some(active) = &active {
                        if let Err(error) = session_registry.resume().complete_drain(active) {
                            tracing::error!(
                                target: SESSION,
                                ?error,
                                "initial resume slot drain completion failed"
                            );
                        }
                    }
                } else {
                    if let Some(resources) = display_resources.as_mut() {
                        resources.restore().await;
                    }
                    lease.disconnect();
                }
            }
            return;
        }
    }

    if let Some((_, mut commands)) = resume_setup {
        let Some(lease) = session_lease.take() else {
            error!(
                target: SESSION,
                "resume setup exists without an authenticated session lease"
            );
            return;
        };
        run_resumable_session(
            ws,
            cfg,
            emitter,
            session_registry,
            lease,
            display_resources.take().expect("display ownership present"),
            &mut commands,
            session_log_id,
            cursor_preference,
            negotiated_display_mode,
            monitors_requested,
            shutdown,
            &remote_host,
            remote_scope_id,
            Arc::clone(&service_health),
            Arc::clone(&qos_targets),
            incumbent_registration.as_ref(),
        )
        .await;
    } else {
        // Do not call `session_lease.take()` while merely deciding whether
        // resume was negotiated. A tuple-pattern version of this branch used
        // to consume the lease even when `resume_setup` was `None`, causing
        // legacy/non-resumable clients to lose the committed multi-monitor
        // topology and start the single-primary capenc path.
        let key = lifecycle_key(session_lease.as_ref(), &session_log_id);
        let end = run_attachment(
            ws,
            Arc::clone(&cfg),
            session_lease.as_ref(),
            &emitter,
            session_log_id,
            false,
            None,
            cursor_preference,
            negotiated_display_mode,
            monitors_requested,
            display_resources.as_mut(),
            &mut shutdown,
            &remote_host,
            remote_scope_id,
            Arc::clone(&service_health),
            Arc::clone(&qos_targets),
        )
        .await;
        log_lifecycle(&key, "ended", LIFECYCLES.ended(&key));
        if let Some(lease) = session_lease.as_ref() {
            // Locked while the session slot is still this attachment's.
            let detach = non_resumable_created_detach(
                incumbent_registration
                    .as_ref()
                    .is_some_and(arcen_transport::quic::IncumbentRegistration::displaced),
                multi_monitor_attachment_must_terminate_desktop(
                    end.reached_usable,
                    lease.multi_monitor_ever_usable(),
                    lease.metadata.multi_monitor_plan.as_ref(),
                ),
            );
            lock_created_desktop(lease, detach).await;
        }
        if let Some(resources) = display_resources.as_mut() {
            resources.restore().await;
        }
        if let Some(lease) = session_lease.take() {
            // Latch durable proof that this desktop's committed plan is
            // usable *before* reading it back below, so this same
            // attachment's own success is immediately reflected — see
            // `SessionLease::mark_multi_monitor_ever_usable` and
            // `multi_monitor_attachment_must_terminate_desktop`'s doc
            // comment for why a pre-usable multi-monitor failure must
            // terminate the whole persistent desktop rather than
            // `disconnect`-and-preserve it (with its now-proven-broken
            // committed plan) for reconnect — but only when this desktop
            // has never proven that plan usable before.
            if end.reached_usable {
                lease.mark_multi_monitor_ever_usable();
            }
            if multi_monitor_attachment_must_terminate_desktop(
                end.reached_usable,
                lease.multi_monitor_ever_usable(),
                lease.metadata.multi_monitor_plan.as_ref(),
            ) {
                warn!(
                    target: SESSION,
                    end_reason = ?end.reason,
                    "multi-monitor attachment failed before becoming usable; terminating the persistent desktop instead of preserving its committed topology for reconnect"
                );
                lease.terminate().await;
            } else {
                lease.disconnect();
            }
        }
        debug!(target: SESSION, end_reason = ?end.reason, "non-resumable attachment ended");
    }
}

fn build_linux_resume_bindings(
    response: &AuthResponse,
    lease: &SessionLease,
    host_identity: HostIdentity,
    disclaimer: Option<&PreparedDisclaimer>,
) -> Result<ResumeBindings, ()> {
    let holder_nonce = response
        .resume_holder_nonce
        .as_deref()
        .and_then(resume::decode_holder_nonce)
        .ok_or(())?;
    let logind_session_id =
        LogindSessionId::new(lease.metadata.session_id.clone()).map_err(|_| ())?;
    let active_session_id = active_session_id(&lease.metadata)?;
    let (disclaimer_digest, disclaimer_version) =
        resume::disclaimer_binding(disclaimer).map_err(|_| ())?;
    Ok(ResumeBindings {
        host_identity,
        active_session_id,
        native_principal: NativePrincipal::Linux {
            uid: lease.metadata.uid,
            logind_session_id,
        },
        holder_nonce,
        disclaimer_digest,
        disclaimer_version,
        topology: TopologyBinding::from_response(response).map_err(|_| ())?,
    })
}

fn active_session_id(
    metadata: &crate::session::lifecycle::SessionMetadata,
) -> Result<ActiveHostSessionId, ()> {
    ActiveHostSessionId::new(format!("linux-logind:{}", metadata.session_id)).map_err(|_| ())
}

fn resumable_transport_loss(reason: SessionEndReason) -> bool {
    matches!(
        reason,
        SessionEndReason::TransportError
            | SessionEndReason::ReadLivenessTimeout
            | SessionEndReason::WriterEnded
    )
}

/// Whether a just-ended non-resumable attachment must terminate/remove the
/// whole persistent desktop instead of the ordinary `lease.disconnect()`
/// (which merely marks the desktop `connected = false` and preserves it,
/// unchanged, for a future reconnect).
///
/// A committed multi-monitor plan is fixed for the desktop's entire
/// lifetime and carried forward *verbatim* into every future reconnect
/// (see `SessionMetadata::multi_monitor_plan` and
/// `SessionRegistry::acquire`'s `Reconnect` arm) — never recomputed. So an
/// attachment that failed before it ever reached a usable state
/// (`!reached_usable` — i.e. before capenc/READY/mux/applied-capability/
/// `ServerHello` all actually succeeded; see `AttachmentEnd::reached_usable`)
/// proves that *this exact committed plan* cannot currently be served at
/// all — but only when this desktop has *never* proven that plan usable in
/// any earlier attachment either (`!ever_usable`; see
/// `SessionLease::multi_monitor_ever_usable`). A later reconnect's own
/// early failure, on a desktop that already reached usable at least once
/// since this plan was committed, is far more likely to be an ordinary
/// transient condition (a race during Xorg/capenc restart, a momentary
/// resource contention, etc.) than proof the committed plan itself is
/// broken — that desktop is preserved via the existing `disconnect`
/// (persist for reconnect) policy exactly like a legacy session, so a
/// healthy, previously-proven desktop is never destroyed by one flaky
/// reconnect attempt. Only the very first attachment against a freshly
/// committed plan (`!ever_usable`) forces termination: persisting *that*
/// via `disconnect` would just repeat the identical failure on every
/// subsequent reconnect attempt forever, with no path to recovery short of
/// an operator manually killing the desktop — so it must terminate the
/// desktop instead, forcing the next connection attempt to perform a fresh
/// `Create` with a freshly (re)admitted topology.
///
/// Legacy single-monitor sessions (`committed_multi_monitor_plan: None`)
/// have no such committed, fixed, verbatim-reused state to poison — their
/// media plan is always recomputed fresh per attempt — so they always keep
/// the existing `disconnect` (persist desktop for reconnect) behavior,
/// regardless of `reached_usable` or `ever_usable`.
///
/// A virtual-output plan (a reconfigurable headless Wayland desktop) never
/// poisons its desktop either: the next sign-in moves the outputs to its own
/// topology in place before its first capture epoch, so terminating would
/// only cost the user their applications.
///
/// Extracted to exactly the three pieces of state the decision depends on
/// so it is directly unit-testable without a live session/lease.
fn multi_monitor_attachment_must_terminate_desktop(
    reached_usable: bool,
    ever_usable: bool,
    committed_multi_monitor_plan: Option<&LinuxTopologyPlan>,
) -> bool {
    !reached_usable
        && !ever_usable
        && committed_multi_monitor_plan.is_some_and(|plan| {
            plan.backend == crate::display::topology::LinuxTopologyBackend::DedicatedXorg
        })
}

/// The shared class of a terminal (not resume-held) attachment end. A Pier
/// that is stopping ends its desktops, whatever ended the attachment.
fn terminal_attachment_end(reason: SessionEndReason, pier_stopping: bool) -> TerminalAttachmentEnd {
    if pier_stopping {
        return TerminalAttachmentEnd::PierStopping;
    }
    match reason {
        SessionEndReason::ClientClosed => TerminalAttachmentEnd::ClientClosed,
        SessionEndReason::MediaEnded => TerminalAttachmentEnd::HostMediaFailure,
        _ => TerminalAttachmentEnd::Other,
    }
}

/// What a resumable session has learned about letting go of the desktop it
/// created; the decision itself is the shared `created_desktop_after`.
///
/// Every attachment end records whether the committed plan proved
/// unservable ([`multi_monitor_attachment_must_terminate_desktop`]) and the
/// departure so far; a hold that ends unresumed replaces only the departure,
/// so it can never undo that proof (a pre-usable loss on a fresh Xorg
/// multi-monitor plan still ends the desktop when its hold runs out).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CreatedDesktopFate {
    departure: CreatedDesktopDeparture,
    reason_class: &'static str,
    committed_plan_unservable: bool,
}

impl CreatedDesktopFate {
    /// After an attachment ended (terminal, or a loss held or not).
    fn after_attachment(
        end: AttachmentEnd,
        ever_usable: bool,
        committed_multi_monitor_plan: Option<&LinuxTopologyPlan>,
        pier_stopping: bool,
    ) -> Self {
        Self {
            departure: CreatedDesktopDeparture::Attachment(terminal_attachment_end(
                end.reason,
                pier_stopping,
            )),
            reason_class: end.reason.reason_class(),
            committed_plan_unservable: multi_monitor_attachment_must_terminate_desktop(
                end.reached_usable,
                ever_usable,
                committed_multi_monitor_plan,
            ),
        }
    }

    /// The hold for the Deck's resume ended unresumed.
    fn hold_ended(&mut self, end: ResumeHoldEnd) {
        self.departure = CreatedDesktopDeparture::Hold(end);
        self.reason_class = end.token();
    }

    fn keeps_desktop(self) -> bool {
        created_desktop_after(self.departure, self.committed_plan_unservable)
            == CreatedDesktopAfterEnd::KeepForSignIn
    }
}

/// Leaves the desktop of a resumable sign-in that ends before its
/// attachment starts (the grant could not be issued, or the Deck went before
/// it heard the result): locked and kept for the next sign-in, as without
/// the resume opt-in, unless the Pier is stopping (shared
/// `created_desktop_after_end`). The lock comes before the display (and the
/// session slot) is given back.
async fn leave_created_desktop_before_attachment(
    lease: Option<SessionLease>,
    display: Option<&mut HeldDisplayResources>,
    pier_stopping: bool,
) {
    let kept = created_desktop_after(
        CreatedDesktopDeparture::Attachment(if pier_stopping {
            TerminalAttachmentEnd::PierStopping
        } else {
            TerminalAttachmentEnd::Other
        }),
        false,
    ) == CreatedDesktopAfterEnd::KeepForSignIn;
    if kept {
        if let Some(lease) = lease.as_ref() {
            lock_created_desktop(
                lease,
                arcen_session::desktop_session::lock::CreatedDetach::KeptForSignIn,
            )
            .await;
        }
    }
    if let Some(resources) = display {
        resources.restore().await;
    }
    if let Some(lease) = lease {
        if kept {
            lease.disconnect();
        } else {
            lease.terminate().await;
        }
    }
}

/// How a non-resumable attachment left a desktop the Pier created: taken
/// over by a same-account newcomer, ended with a multi-monitor plan that
/// never worked, or kept for the next sign-in.
fn non_resumable_created_detach(
    displaced: bool,
    terminates: bool,
) -> arcen_session::desktop_session::lock::CreatedDetach {
    use arcen_session::desktop_session::lock::CreatedDetach;
    if displaced {
        CreatedDetach::HandedOver
    } else if terminates {
        CreatedDetach::Ends
    } else {
        CreatedDetach::KeptForSignIn
    }
}

fn attachment_requires_fresh_idr(resumed: bool) -> bool {
    resumed
}

/// Whether an attachment moves a headless Wayland desktop to its sign-in's
/// requested outputs first. A resume of the same lease after transport loss
/// does not: the live outputs (a mid-session resize included) are what the
/// resumed client was already being served.
fn aligns_outputs_at_attach(resumed: bool) -> bool {
    !resumed
}

/// Resolves the fixed raster the shared uinput absolute pointer/pen device
/// must be declared against for one attachment.
///
/// Priority order:
/// 1. A committed multi-monitor plan's own combined `(virtual_width,
///    virtual_height)` — its `DedicatedXorg` never holds a `MetaModeGuard`
///    (multi-monitor sessions are always fixed-topology, never
///    live-resized), so the absolute device must span the whole
///    RandR-verified combined desktop rather than just the primary
///    monitor's own footprint.
/// 2. The held display guard's own `raster_size()`, when one is present
///    (legacy single-shared-X-server sessions with live resize support).
/// 3. The negotiated media plan's `(width, height)` — legacy fallback when
///    neither of the above applies.
///
/// Relative motion is unaffected by any of this: it uses a separate device
/// with no raster dependency.
/// The output a single-display Deck is shown of another product's desktop
/// (`session_lease` a joined guest console without a multi-monitor plan),
/// with the X screen's size; `None` when the desktop shows one output (or
/// cannot be read: the whole screen is served, as before, and that is
/// logged).
async fn guest_single_picture(
    lease: &SessionLease,
) -> Option<(arcen_outputs::console_layout::ShownOutput, (u32, u32))> {
    match crate::session::console_layout::shown_desktop(
        &lease.metadata.session_id,
        lease.metadata.uid,
    )
    .await
    {
        Ok((shown, screen)) => {
            let output = arcen_outputs::console_layout::single_display_output(&shown)?.clone();
            info!(
                target: SESSION,
                output = %output.name,
                size = ?output.screen_extent(),
                at = ?(output.x, output.y),
                screen = ?screen,
                shown = shown.len(),
                "another product's desktop shows several outputs; a single-display Deck is shown the one its primary maps to"
            );
            Some((output, screen))
        }
        Err(error) => {
            warn!(
                target: SESSION,
                %error,
                "another product's desktop outputs could not be read; a single-display Deck is shown the whole screen"
            );
            None
        }
    }
}

fn resolve_input_raster(
    multi_monitor_virtual_size: Option<(u32, u32)>,
    display_raster_size: Option<(u32, u32)>,
    media_plan_size: (u32, u32),
) -> (u32, u32) {
    multi_monitor_virtual_size
        .or(display_raster_size)
        .unwrap_or(media_plan_size)
}

/// Whether `run_ws`'s legacy single-viewport `MetaModeGuard` resize step
/// must be skipped entirely for this attachment, in favor of leaving the
/// dedicated Xorg session's own RandR-verified multi-head raster untouched.
///
/// Extracted to exactly the one piece of state the decision actually
/// depends on — the committed plan from the session lease, if any — so it
/// is directly unit-testable against a real [`LinuxTopologyPlan`] without
/// needing a live `NvControl`/X display.
///
/// True for both a fresh attach and a reconnect: `session_lease` is built
/// identically on either path (`SessionRegistry::acquire` always carries
/// forward the original `Create`'s committed plan — see the doc comment on
/// `SessionMetadata::multi_monitor_plan`), so there is no separate
/// reconnect-specific decision to make here.
fn skip_metamode_resize_for_multi_monitor(
    committed_multi_monitor_plan: Option<&LinuxTopologyPlan>,
) -> bool {
    committed_multi_monitor_plan.is_some()
}

/// Whether this attachment just discarded a freshly admitted
/// `multi_monitor_v1` topology because `SessionRegistry::acquire` reattached
/// it to a persistent desktop that was created without one.
///
/// A desktop's committed topology is fixed for its lifetime (see the doc
/// comment on `SessionMetadata::multi_monitor_plan`), so a `Reconnect` inside
/// `reconnect_window_secs` keeps serving the *original* `Create`'s topology —
/// including `None`, which is what every legacy/single-primary connect (and
/// every capability-probe connect that authenticates without offering
/// `multi_monitor_v1`) commits. The dedicated Xorg was started with that
/// desktop's head layout baked in (`session::launcher` hands the plan to
/// `OutputTransaction::acquire` at open time), so this attachment cannot grow
/// a second head onto it, and it has no committed per-monitor raster to route
/// region input into: `build_server_hello` would truthfully report
/// `input_protocol_version = 4` with `input_capabilities.region_input =
/// Unavailable` while streaming the primary client monitor only.
///
/// ADR-0009 freezes multi-monitor admission as *atomic* — "either proves and
/// serves the full requested topology or fails Match My Layout with a
/// reconnect path. It must never silently serve a subset" — so `run_ws`
/// refuses the attachment here (see [`MULTI_MONITOR_REATTACH_REFUSAL`])
/// instead of quietly falling back to the legacy single-primary degradation
/// path. The persistent desktop itself is untouched: dropping the lease only
/// marks it disconnected, so the user's running applications survive and a
/// Primary-Display-Only reconnect still reattaches to them.
fn admitted_multi_monitor_topology_was_discarded(
    admitted_monitor_count: Option<usize>,
    committed_multi_monitor_plan: Option<&LinuxTopologyPlan>,
) -> bool {
    admitted_monitor_count.is_some() && committed_multi_monitor_plan.is_none()
}

/// Close reason sent when [`admitted_multi_monitor_topology_was_discarded`]
/// refuses an attachment.
///
/// The exact shared literal from `arcen_protocol`, so a client can recognise
/// this specific conflict and offer the two real recoveries -- reconnect to
/// the existing desktop as-is, or replace it via
/// `AuthResponse::replace_incompatible_desktop` -- instead of showing the
/// user a dead end.
///
/// It does not tell the user to sign out of the remote desktop by hand: a
/// desktop created without a committed topology must leave an in-app path
/// forward when it refuses a Match My Layout connect.
const MULTI_MONITOR_REATTACH_REFUSAL: &str =
    arcen_protocol::messages::MULTI_MONITOR_TOPOLOGY_CONFLICT_REASON;

fn retain_display_for_final_cleanup(
    display_resources: &mut Option<HeldDisplayResources>,
    resources: HeldDisplayResources,
) {
    debug_assert!(display_resources.is_none());
    *display_resources = Some(resources);
}

#[derive(Clone)]
struct ResumeRefreshContext {
    session_registry: Arc<SessionRegistry>,
    active_session_id: ActiveHostSessionId,
    window_secs: u32,
}

struct ResumableAttachment<'a> {
    owner_commands: &'a mut mpsc::UnboundedReceiver<OwnerCommand>,
    refresh: ResumeRefreshContext,
}

fn resume_refresh_interval(window_secs: u32) -> Duration {
    Duration::from_millis((u64::from(window_secs) * 1_000 / 2).max(1))
}

fn resumable_write_timeout(window_secs: u32) -> Duration {
    WS_SEND_TIMEOUT.min(resume_refresh_interval(window_secs))
}

#[allow(clippy::too_many_arguments)]
async fn run_resumable_session(
    mut ws: DirectSessionSocket,
    cfg: Arc<Config>,
    emitter: LifecycleEmitter,
    session_registry: Arc<SessionRegistry>,
    mut lease: SessionLease,
    display_resources: HeldDisplayResources,
    commands: &mut mpsc::UnboundedReceiver<OwnerCommand>,
    mut session_log_id: CorrelationId,
    cursor_preference: CursorMode,
    display_mode: auth::SessionDisplayMode,
    monitors_requested: Option<u32>,
    mut shutdown: watch::Receiver<bool>,
    remote_host: &str,
    remote_scope_id: Option<u32>,
    service_health: Arc<arcen_observability::ServiceHealth>,
    qos_targets: Arc<RwLock<QosTargets>>,
    incumbent: Option<&arcen_transport::quic::IncumbentRegistration>,
) {
    let active_session_id = match active_session_id(&lease.metadata) {
        Ok(value) => value,
        Err(()) => return,
    };
    let policy = ReconnectPolicy::new(cfg.reconnect_window_secs)
        .expect("CLI reconnect policy was validated");
    let mut reconnect = DirectReconnect::new(policy);
    let mut force_fresh_idr = false;
    let mut display_is_held = false;
    let mut display_resources = Some(display_resources);
    // While the desktop is held for the Deck's resume: since when, and why
    // the hold ends if it ends without a resume (`RESUME_HOLD_ENDED`).
    let mut held_since: Option<std::time::Instant> = None;
    let mut hold_end = ResumeHoldEnd::OwnerFailed;
    // What the desktop's fate rests on once the session lets go of it
    // (shared `created_desktop_after`).
    let mut fate;
    'session: loop {
        let end = run_attachment(
            ws,
            Arc::clone(&cfg),
            Some(&lease),
            &emitter,
            session_log_id.clone(),
            force_fresh_idr,
            Some(ResumableAttachment {
                owner_commands: commands,
                refresh: ResumeRefreshContext {
                    session_registry: Arc::clone(&session_registry),
                    active_session_id: active_session_id.clone(),
                    window_secs: cfg.reconnect_window_secs,
                },
            }),
            cursor_preference,
            display_mode,
            monitors_requested,
            display_resources.as_mut(),
            &mut shutdown,
            remote_host,
            remote_scope_id,
            Arc::clone(&service_health),
            Arc::clone(&qos_targets),
        )
        .await;
        if incumbent.is_some_and(arcen_transport::quic::IncumbentRegistration::displaced) {
            // A same-user newcomer proved this Deck silent and closed its
            // connection: no resume will come. Hand the desktop over instead
            // of holding it (and the session slot) for the reconnect window.
            tracing::info!(
                target: SESSION,
                "a same-user reattachment displaced this silent attachment; handing the desktop over"
            );
            let _ = reconnect.apply(
                ReconnectEvent::ExplicitDisconnect,
                session_registry.resume().monotonic_now(),
            );
            lock_created_desktop(
                &lease,
                arcen_session::desktop_session::lock::CreatedDetach::HandedOver,
            )
            .await;
            hand_over_displaced_session(
                session_registry.resume(),
                &active_session_id,
                display_resources.take(),
            )
            .await;
            log_lifecycle(
                &lease.metadata.session_id,
                "ended",
                LIFECYCLES.ended(&lease.metadata.session_id),
            );
            lease.disconnect();
            return;
        }
        // A joined Wayland session is never held for a resume: its lock
        // closes the sharing (`wayland_attach::AFTER_DECK_LEFT`); the
        // returning Deck signs in again and joins the same session.
        let joined_wayland = lease.metadata.console && lease.metadata.wayland.is_some();
        if !resumable_transport_loss(end.reason) || joined_wayland {
            let event = if end.reason == SessionEndReason::ClientClosed {
                ReconnectEvent::ExplicitDisconnect
            } else {
                ReconnectEvent::NativeSessionEnded
            };
            let _ = reconnect.apply(event, session_registry.resume().monotonic_now());
            if end.reached_usable {
                lease.mark_multi_monitor_ever_usable();
            }
            fate = CreatedDesktopFate::after_attachment(
                end,
                lease.multi_monitor_ever_usable(),
                lease.metadata.multi_monitor_plan.as_ref(),
                *shutdown.borrow(),
            );
            break;
        }

        // A loss the Pier cannot hold for the resume ends like any other
        // attachment; one it holds keeps what this attachment proved about
        // the committed plan for when the hold ends.
        if end.reached_usable {
            lease.mark_multi_monitor_ever_usable();
        }
        fate = CreatedDesktopFate::after_attachment(
            end,
            lease.multi_monitor_ever_usable(),
            lease.metadata.multi_monitor_plan.as_ref(),
            *shutdown.borrow(),
        );
        let loss_observed_at = end
            .transport_loss_observed_at
            .expect("resumable transport loss records its observation time");
        let actions = reconnect.apply(ReconnectEvent::UnexpectedLoss, loss_observed_at);
        if !actions.hold_restore_leases {
            break;
        }
        if session_registry
            .hold_display(
                lease.metadata.generation,
                &lease.metadata.username,
                display_resources
                    .take()
                    .expect("attached display ownership present"),
            )
            .is_err()
        {
            break;
        }
        display_is_held = true;
        // A joined console is handed back locked, with its sound, while the
        // Deck may resume; the hold ends early when the console is someone
        // else's again (ADR 0025 §4).
        session_registry.console_command(
            &lease.metadata,
            crate::session::launcher::ConsoleCommand::Detach,
        );
        let mut console_hold = if lease.metadata.console {
            Some(
                arcen_session::console_session::detached_hold::DetachedHold::from_read(
                    &lease.metadata.session_id,
                    lease.metadata.console_guest,
                    &crate::session::console::read_sessions().await,
                ),
            )
        } else {
            None
        };
        if let Err(error) = session_registry.resume().mark_detached(&active_session_id) {
            if *shutdown.borrow() {
                // The stop closed the resume registry: nothing to hold for.
                tracing::info!(
                    target: SESSION,
                    ?error,
                    "the service is stopping; the desktop is not held for a resume"
                );
            } else {
                tracing::error!(
                    target: SESSION,
                    ?error,
                    "detached resume slot transition failed closed"
                );
            }
            break;
        }
        // A created desktop is locked too, before any resume is read (one
        // that arrives meanwhile waits in `commands`).
        lock_created_desktop(
            &lease,
            arcen_session::desktop_session::lock::CreatedDetach::HeldForResume,
        )
        .await;
        held_since = Some(std::time::Instant::now());
        hold_end = ResumeHoldEnd::OwnerFailed;
        tracing::info!(
            target: SESSION,
            reason_class = end.reason.reason_class(),
            "direct transport detached; desktop, display, and timezone leases retained"
        );
        log_lifecycle(
            &lease.metadata.session_id,
            "transport_lost",
            LIFECYCLES.transport_lost(&lease.metadata.session_id),
        );

        loop {
            let (deadline, timer_generation) = match reconnect.state() {
                ReconnectState::Detached {
                    deadline,
                    timer_generation,
                }
                | ReconnectState::Resuming {
                    deadline,
                    timer_generation,
                } => (deadline, timer_generation),
                _ => break 'session,
            };
            let now = session_registry.resume().monotonic_now();
            if now >= deadline {
                let _ = reconnect.apply(ReconnectEvent::ExplicitDisconnect, now);
                hold_end = ResumeHoldEnd::WindowExpired;
                break 'session;
            }
            let remaining_ms = deadline.get().saturating_sub(now.get());
            let wait_ms = u64::try_from(remaining_ms).unwrap_or(u64::MAX);
            let mut monitor = tokio::time::interval(Duration::from_secs(2));
            monitor.tick().await;
            tokio::select! {
                biased;
                // A same-user newcomer proved this detached Deck gone (its
                // connection had already timed out): hand the desktop over
                // now, so the newcomer is admitted instead of waiting out
                // the reconnect window.
                () = wait_displaced(incumbent) => {
                    tracing::info!(
                        target: SESSION,
                        "a same-user reattachment displaced this detached attachment; handing the desktop over"
                    );
                    let _ = reconnect.apply(
                        ReconnectEvent::ExplicitDisconnect,
                        session_registry.resume().monotonic_now(),
                    );
                    if let Some(since) = held_since.take() {
                        emit_resume_hold_ended(
                            &emitter,
                            session_log_id.clone(),
                            ResumeHoldEnd::SameUserReattached,
                            since,
                            &lease.metadata.username,
                            remote_host,
                        );
                    }
                    hand_over_detached_session(&session_registry, lease, &active_session_id).await;
                    return;
                }
                _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {
                    let timer_now = session_registry.resume().monotonic_now();
                    let _ = reconnect.apply(ReconnectEvent::DeadlineReached { timer_generation }, timer_now);
                    hold_end = ResumeHoldEnd::WindowExpired;
                    break 'session;
                }
                command = commands.recv() => match command {
                    Some(OwnerCommand::Resume(handoff)) => {
                        let mut handoff = *handoff;
                        let deck_desk_privacy = handoff.deck_desk_privacy;
                        let resume_now = session_registry.resume().monotonic_now();
                        if resume_now >= deadline {
                            send_resume_rejection(
                                &mut handoff.socket,
                                "resume grant expired",
                                ResumeErrorCode::Expired,
                            )
                            .await;
                            let _ = reconnect.apply(ReconnectEvent::ExplicitDisconnect, resume_now);
                            hold_end = ResumeHoldEnd::ResumeRefused;
                            break 'session;
                        }
                        let _ = reconnect.apply(ReconnectEvent::BeginResume, resume_now);
                        // Until the resume is accepted, an end is its refusal.
                        hold_end = ResumeHoldEnd::ResumeRefused;
                        tracing::info!(
                            target: SESSION,
                            sid = %handoff.session_log_id,
                            previous_sid = %handoff.previous_session_log_id,
                            "credential-free direct transport resume candidate consumed"
                        );
                        if session_registry.validate_native_session(&lease.metadata).await.is_err() {
                            send_resume_rejection(
                                &mut handoff.socket,
                                "native session identity changed",
                                ResumeErrorCode::NativeIdentityChanged,
                            ).await;
                            break 'session;
                        }
                        let resources = match session_registry.take_held_display(
                            lease.metadata.generation,
                            &lease.metadata.username,
                        ) {
                            Ok(resources) => resources,
                            Err(_) => {
                                send_resume_rejection(
                                    &mut handoff.socket,
                                    "resume topology changed",
                                    ResumeErrorCode::TopologyChanged,
                                ).await;
                                break 'session;
                            }
                        };
                        display_is_held = false;
                        let post_validation_now = session_registry.resume().monotonic_now();
                        if post_validation_now >= deadline {
                            let mut resources = resources;
                            resources.restore().await;
                            send_resume_rejection(
                                &mut handoff.socket,
                                "resume grant expired",
                                ResumeErrorCode::Expired,
                            )
                            .await;
                            let _ = reconnect
                                .apply(ReconnectEvent::ExplicitDisconnect, post_validation_now);
                            break 'session;
                        }
                        if !send_successor_auth_result_or_drain(
                            &mut handoff.socket,
                            "Resumed",
                            &handoff.successor_grant,
                            handoff.window_secs,
                            true,
                            CRITICAL_CONTROL_TIMEOUT,
                            session_registry.resume(),
                            &active_session_id,
                        ).await {
                            retain_display_for_final_cleanup(&mut display_resources, resources);
                            let _ = reconnect.apply(
                                ReconnectEvent::OwnerCrashed,
                                session_registry.resume().monotonic_now(),
                            );
                            hold_end = ResumeHoldEnd::OwnerFailed;
                            break 'session;
                        }
                        let _ = session_registry.replace_session_log_id(
                            &lease.metadata,
                            handoff.session_log_id.clone(),
                        );
                        display_resources = Some(resources);
                        session_log_id = handoff.session_log_id;
                        log_lifecycle(
                            &lease.metadata.session_id,
                            "resumed",
                            LIFECYCLES.authenticated(&lease.metadata.session_id),
                        );
                        ws = handoff.socket;
                        if let (Some(incumbent), Some(connection)) =
                            (incumbent, ws.path_signal_connection())
                        {
                            incumbent.replace_connection(connection);
                        }
                        // A joined console is made private again (as the
                        // returning Deck chose) and unlocked before anything
                        // is streamed; its hello says what was kept, and a
                        // refusal reaches the Deck as its typed reason.
                        if let Some(answer) =
                            session_registry.console_attach(&lease.metadata, deck_desk_privacy)
                        {
                            let outcome = answer.await.unwrap_or_else(|_| {
                                Err(arcen_session::console_session::ConsoleRefusal::SessionUnreachable
                                    .into())
                            });
                            if let Ok(status) = outcome {
                                lease.metadata.console_desk_privacy = Some(status);
                            }
                            if let Err(notice) = outcome {
                                let service = notice.service();
                                tracing::error!(
                                    target: SESSION,
                                    reason_class = notice.token(),
                                    pam_service = service.and_then(|s| s.pam_service()).unwrap_or(""),
                                    unit = service.and_then(|s| s.unit()).unwrap_or(""),
                                    process = service.and_then(|s| s.process()).unwrap_or(""),
                                    "the resumed Deck is not attached to the console session"
                                );
                                send_critical_control(
                                    &mut ws,
                                    close_with_reason(&notice.deck_reason()),
                                    "console_reattach_refused_close",
                                )
                                .await;
                                let _ = reconnect.apply(
                                    ReconnectEvent::NativeSessionEnded,
                                    session_registry.resume().monotonic_now(),
                                );
                                break 'session;
                            }
                        }
                        // A created desktop the hold locked is unlocked for
                        // the resumed Deck, as a sign-in unlocks it; one that
                        // stays locked is served its lock screen (Xorg), or
                        // ends only this attachment (Wayland).
                        if !lease.metadata.console {
                            if let Err(error) =
                                unlock_logind_session_id(&lease.metadata.session_id).await
                            {
                                warn!(
                                    target: SESSION,
                                    session_id = %lease.metadata.session_id,
                                    %error,
                                    "the resumed desktop could not be unlocked"
                                );
                            }
                        }
                        if let Err(error) =
                            session_registry.resume().mark_attached(&active_session_id)
                        {
                            tracing::error!(
                                target: SESSION,
                                ?error,
                                "accepted resume could not mark slot attached"
                            );
                            break 'session;
                        }
                        let _ = reconnect.apply(
                            ReconnectEvent::ResumeAccepted,
                            session_registry.resume().monotonic_now(),
                        );
                        force_fresh_idr = true;
                        held_since = None;
                        continue 'session;
                    }
                    Some(OwnerCommand::TakeOver { claimant, claimant_uid, reply }) => {
                        match arcen_session::direct_reconnect::fresh_sign_in(
                            account_principal(&lease.metadata.username, lease.metadata.uid),
                            account_principal(&claimant, claimant_uid),
                            arcen_session::direct_reconnect::SessionAttachment::Detached,
                        ) {
                            arcen_session::direct_reconnect::FreshSignIn::TakeOverDetached => {
                                tracing::info!(
                                    target: SESSION,
                                    "a fresh sign-in of the same user took over this detached session; handing the desktop over"
                                );
                                let _ = reconnect.apply(
                                    ReconnectEvent::ExplicitDisconnect,
                                    session_registry.resume().monotonic_now(),
                                );
                                if let Some(since) = held_since.take() {
                                    emit_resume_hold_ended(
                                        &emitter,
                                        session_log_id.clone(),
                                        ResumeHoldEnd::FreshSignIn,
                                        since,
                                        &lease.metadata.username,
                                        remote_host,
                                    );
                                }
                                hand_over_detached_session(&session_registry, lease, &active_session_id)
                                    .await;
                                let _ = reply.send(resume::TakeoverOutcome::HandedOver);
                                return;
                            }
                            arcen_session::direct_reconnect::FreshSignIn::Refuse
                            | arcen_session::direct_reconnect::FreshSignIn::ProveIncumbentSilent => {
                                let _ = reply.send(resume::TakeoverOutcome::Refused);
                            }
                        }
                    }
                    Some(OwnerCommand::Terminal) => {
                        let _ = reconnect.apply(
                            ReconnectEvent::OwnerCrashed,
                            session_registry.resume().monotonic_now(),
                        );
                        hold_end = ResumeHoldEnd::OwnerFailed;
                        break 'session;
                    }
                    Some(OwnerCommand::PierShutdown) | None => {
                        let _ = reconnect.apply(
                            ReconnectEvent::ExplicitDisconnect,
                            session_registry.resume().monotonic_now(),
                        );
                        hold_end = ResumeHoldEnd::PierStopping;
                        break 'session;
                    }
                },
                _ = monitor.tick() => {
                    if session_registry.validate_native_session(&lease.metadata).await.is_err() {
                        let _ = reconnect.apply(
                            ReconnectEvent::NativeSessionEnded,
                            session_registry.resume().monotonic_now(),
                        );
                        hold_end = ResumeHoldEnd::NativeSessionEnded;
                        break 'session;
                    }
                    if let Some(hold) = console_hold.as_mut() {
                        let client = if hold.watches_client() {
                            crate::session::console::another_products_client().await
                        } else {
                            None
                        };
                        let sessions = crate::session::console::read_sessions().await;
                        if let Some(end) = hold.observe_read(&sessions, client.is_some()) {
                            tracing::warn!(
                                target: SESSION,
                                reason_class = end.token(),
                                device = client.as_deref().unwrap_or(""),
                                "the console is someone else's again; the resume hold ends and Arcen leaves it"
                            );
                            let _ = reconnect.apply(
                                ReconnectEvent::ExplicitDisconnect,
                                session_registry.resume().monotonic_now(),
                            );
                            hold_end = ResumeHoldEnd::Console(end);
                            break 'session;
                        }
                    }
                }
            }
        }
    }

    if let Some(since) = held_since {
        emit_resume_hold_ended(
            &emitter,
            session_log_id.clone(),
            hold_end,
            since,
            &lease.metadata.username,
            remote_host,
        );
        fate.hold_ended(hold_end);
    }
    let keep_desktop = fate.keeps_desktop();
    log_lifecycle(
        &lease.metadata.session_id,
        "ended",
        LIFECYCLES.ended(&lease.metadata.session_id),
    );
    if let Err(error) = session_registry.resume().begin_drain(&active_session_id) {
        tracing::error!(
            target: SESSION,
            ?error,
            "terminal resume slot drain failed"
        );
    }
    if keep_desktop {
        lock_created_desktop(
            &lease,
            arcen_session::desktop_session::lock::CreatedDetach::KeptForSignIn,
        )
        .await;
    }
    let unheld = if display_is_held {
        None
    } else {
        display_resources.take()
    };
    settle_terminal_display(
        session_registry.as_ref(),
        lease.metadata.generation,
        &lease.metadata.username,
        unheld,
        keep_desktop,
    )
    .await;
    if keep_desktop {
        tracing::info!(
            target: SESSION,
            reason_class = fate.reason_class,
            "the attachment ended; the desktop is kept, locked, for the next sign-in"
        );
        lease.disconnect();
    } else {
        let termination = lease.start_terminate();
        termination.wait().await;
    }
    if let Err(error) = session_registry.resume().complete_drain(&active_session_id) {
        tracing::error!(
            target: SESSION,
            ?error,
            "terminal resume slot drain completion failed"
        );
    }
}

/// Where a terminal attachment's display resources go: the registry that
/// keeps or ends its desktop ([`SessionRegistry`]).
trait TerminalDisplayHolder {
    fn hold_display(
        &self,
        generation: u64,
        username: &str,
        resources: HeldDisplayResources,
    ) -> Result<(), LifecycleError>;
    fn take_held_display(
        &self,
        generation: u64,
        username: &str,
    ) -> Result<HeldDisplayResources, LifecycleError>;
}

impl TerminalDisplayHolder for SessionRegistry {
    fn hold_display(
        &self,
        generation: u64,
        username: &str,
        resources: HeldDisplayResources,
    ) -> Result<(), LifecycleError> {
        Self::hold_display(self, generation, username, resources)
    }

    fn take_held_display(
        &self,
        generation: u64,
        username: &str,
    ) -> Result<HeldDisplayResources, LifecycleError> {
        Self::take_held_display(self, generation, username)
    }
}

/// Settles a terminal resumable attachment's display resources, which carry
/// the capacity-one session slot (`unheld`: those not already held by the
/// registry). A desktop kept for the next sign-in gives them back now, as
/// every other disconnect does (a non-resumable attachment, a hand-over):
/// parked with the kept desktop they would hold the slot until the desktop
/// ended, and every sign-in, its owner's included, would be refused as busy.
/// A desktop that ends hands them to the registry, whose teardown restores
/// them.
async fn settle_terminal_display(
    holder: &impl TerminalDisplayHolder,
    generation: u64,
    username: &str,
    unheld: Option<HeldDisplayResources>,
    keep_desktop: bool,
) {
    if keep_desktop {
        let resources = unheld.or_else(|| holder.take_held_display(generation, username).ok());
        if let Some(mut resources) = resources {
            resources.restore().await;
        }
        return;
    }
    if let Some(resources) = unheld {
        if holder
            .hold_display(generation, username, resources)
            .is_err()
        {
            warn!(
                target: SESSION,
                "terminal display cleanup transfer failed; Drop fallback remains armed"
            );
        }
    }
}

async fn next_microphone_agent_event(
    events: &mut Option<watch::Receiver<crate::microphone_input::MicrophoneAgentEvent>>,
) -> Option<crate::microphone_input::MicrophoneAgentEvent> {
    let Some(events) = events.as_mut() else {
        std::future::pending::<()>().await;
        return None;
    };
    if events.changed().await.is_err() {
        return Some(crate::microphone_input::MicrophoneAgentEvent::Failed);
    }
    Some(*events.borrow_and_update())
}

async fn send_microphone_failure(control: &ControlSender, generation: u32) -> bool {
    let stop = MicrophoneStreamStopMsg::new(
        generation,
        arcen_protocol::messages::MicrophoneStreamReason::CaptureFailure,
    );
    let message = serde_json::to_string(&stop).expect("microphone stop must serialize");
    control
        .send_required(Message::Text(message), MICROPHONE_STREAM_STOP)
        .await
}

async fn shutdown_microphone_agent(agent: crate::microphone_input::MicrophoneAgent) -> bool {
    match agent.shutdown().await {
        crate::microphone_input::MicrophoneCleanupOutcome::Graceful => true,
        crate::microphone_input::MicrophoneCleanupOutcome::Forced => {
            warn!(
                target: AUDIO,
                "microphone helper required forced cleanup; restoration verified"
            );
            true
        }
        crate::microphone_input::MicrophoneCleanupOutcome::Failure(error) => {
            tracing::error!(
                target: AUDIO,
                %error,
                "microphone cleanup failed; recovery journal retained"
            );
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_attachment(
    ws: DirectSessionSocket,
    cfg: Arc<Config>,
    session_lease: Option<&SessionLease>,
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    force_fresh_idr: bool,
    resumable: Option<ResumableAttachment<'_>>,
    cursor_preference: CursorMode,
    display_mode: auth::SessionDisplayMode,
    monitors_requested: Option<u32>,
    mut display: Option<&mut HeldDisplayResources>,
    shutdown: &mut watch::Receiver<bool>,
    remote_host: &str,
    remote_scope_id: Option<u32>,
    service_health: Arc<arcen_observability::ServiceHealth>,
    qos_targets: Arc<RwLock<QosTargets>>,
) -> AttachmentEnd {
    // Authenticated top-level identity for every session-scoped lifecycle
    // event emitted from this attachment (auth already confirmed this
    // username via PAM before a `SessionLease` could exist; `--no-auth`
    // attachments have no lease and stay `None`, matching that mode's
    // existing no-identity behavior).
    let session_user = session_lease.map(|lease| lease.metadata.username.clone());
    // A joined console's outputs are the console's own: no stream is served
    // faster than the output that shows it refreshes.
    let cfg = match session_lease.filter(|lease| lease.metadata.console) {
        Some(lease) => console_refresh_caps(cfg, lease).await,
        None => cfg,
    };
    let active_transport = ws.transport_capability();
    let (mut owner_commands, refresh) = match resumable {
        Some(resumable) => (Some(resumable.owner_commands), Some(resumable.refresh)),
        None => (None, None),
    };
    // A headless Wayland session's outputs as they are now: the agent's
    // output socket is authoritative (an earlier attachment may have resized
    // them); a fixed-output session is as it started.
    let wayland_outputs_read = match session_lease {
        Some(lease) => match current_wayland_session(lease).await {
            Ok(Some(ready)) if aligns_outputs_at_attach(force_fresh_idr) => {
                Ok(Some(align_wayland_outputs(lease, ready).await))
            }
            other => other,
        },
        None => Ok(None),
    };
    let mut wayland_now = wayland_outputs_read.clone().unwrap_or(None);
    // A software host's output must be one OpenH264 encodes. An output an
    // earlier attachment (or a native-encoder epoch) left larger is fitted
    // here, before any capture of this attachment exists, rather than
    // refusing this and every later attachment.
    if let (Some(ready), Some(lease)) = (wayland_now.clone(), session_lease) {
        if let Some((width, height)) = wayland_software_refit(&cfg, &ready) {
            let refresh_hz = ready.outputs.first().map_or(60, |output| output.refresh_hz);
            let software_density = lease
                .metadata
                .requested_outputs
                .as_ref()
                .and_then(|outputs| outputs.first())
                .map(|placed| placed.density)
                .unwrap_or_default();
            info!(
                target: DISPLAY,
                from_w = ready.outputs.first().map_or(0, |output| output.width),
                from_h = ready.outputs.first().map_or(0, |output| output.height),
                width,
                height,
                "Wayland output fitted to the software encoder's limits before capture"
            );
            match crate::session::wayland::output_client::configure(
                &ready,
                lease.metadata.uid,
                lease.metadata.agent_pid,
                ready.generation.saturating_add(1),
                vec![crate::session::wayland::OutputPlacement {
                    width,
                    height,
                    refresh_hz,
                    x: 0,
                    y: 0,
                    // The client display's millimetres keep its UI scale
                    // request; the fitted size has no logical width.
                    width_mm: software_density.width_mm,
                    height_mm: software_density.height_mm,
                    logical_width: 0,
                }],
            )
            .await
            {
                Ok(reply) => wayland_now = Some(ready.with_outputs(&reply)),
                Err(error) => {
                    // The software fallback then refuses the oversize output
                    // by name; read what is live rather than assume.
                    warn!(target: DISPLAY, %error, "fitting the Wayland output for software encode failed");
                    if let Ok(Some(live)) = current_wayland_session(lease).await {
                        wayland_now = Some(live);
                    }
                }
            }
        }
    }
    // Mid-session stream resize is offered only for Windowed sessions that hold
    // a display guard they can retarget, or a single-output Wayland session
    // whose compositor resizes its output in place.
    let wayland_resizable = wayland_now
        .as_ref()
        .is_some_and(|ready| ready.output_socket.is_some() && ready.outputs.len() == 1);
    let resize_supported = (display
        .as_ref()
        .is_some_and(|resources| resources.can_reassign())
        || wayland_resizable)
        && display_mode.allows_live_resize();
    let path_signal_connection = ws.path_signal_connection();
    // Every role but control runs on its own lane and worker (ADR 0014).
    // A transport without lanes cannot carry a session of this protocol.
    let Some(lanes) = ws.lanes() else {
        warn!(target: NET, "session transport has no lanes — closing connection");
        let (mut sink, _stream) = ws.split();
        send_critical_control(
            &mut sink,
            close_with_reason("this Pier requires the QUIC lane transport"),
            "lanes_missing_close",
        )
        .await;
        return AttachmentEnd::terminal(SessionEndReason::ProtocolError);
    };
    let (mut sink, mut stream) = ws.split();
    if let Err(reason) = wayland_outputs_read {
        send_critical_control(
            &mut sink,
            close_with_reason(reason),
            "wayland_outputs_unreadable_close",
        )
        .await;
        return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
    }
    // Recovery is tied to the authenticated user environment, not to current
    // microphone negotiation or media startup.
    let session_agent_binary = cfg.resolve_session_agent_binary();
    let microphone_recovery_verified =
        if let (Some(binary), Some(lease)) = (session_agent_binary.as_deref(), session_lease) {
            match crate::microphone_input::recover_for_user(
                binary,
                &cfg.pactl_bin,
                &lease.execution,
                &session_log_id,
            )
            .await
            {
                Ok(()) => true,
                Err(_) => {
                    warn!(
                        target: AUDIO,
                        event = "mic_linux_recovery_failure",
                        sid = %session_log_id,
                        reason = "recovery_failed",
                        "session-user microphone recovery failed"
                    );
                    false
                }
            }
        } else {
            false
        };
    let binary = match cfg.resolve_capenc_binary() {
        Some(binary) => binary,
        None => {
            warn!(target: CAPENC, "no capenc binary — closing connection");
            send_critical_control(
                &mut sink,
                close_with_reason(CAPTURE_ENCODER_INIT_FAILED),
                "capenc_missing_close",
            )
            .await;
            return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
        }
    };
    let initial_wide = match (wayland_now.as_ref(), session_lease) {
        (Some(ready), Some(lease)) => {
            wayland_wide_streams(cfg.bit_depth == arcen_media::BitDepth::Ten, ready, lease).await
        }
        _ => None,
    };
    let user_execution = session_lease.map(|lease| {
        let mut execution = lease.execution.clone();
        if let Some(ready) = wayland_now.as_ref() {
            follow_wayland_outputs(&mut execution, ready, initial_wide.as_deref());
        }
        execution
    });
    let authoritative_timezone = session_lease.and_then(SessionLease::timezone).cloned();
    let mut initial_capenc = match display
        .as_ref()
        .and_then(|resources| resources.resolution())
    {
        Some(resolution) => cfg.capenc_config_for_size(
            binary.clone(),
            user_execution.clone(),
            session_log_id.clone(),
            cursor_preference,
            resolution.width,
            resolution.height,
        ),
        None => cfg.capenc_config(
            binary.clone(),
            user_execution.clone(),
            session_log_id.clone(),
            cursor_preference,
        ),
    };
    if let Some(stream) = wayland_now.as_ref().and_then(|ready| ready.streams.first()) {
        initial_capenc.width = stream.width;
        initial_capenc.height = stream.height;
    }
    // Another product's desktop with several outputs, and a Deck that asked
    // for one display: the output its primary maps to, as it is, never the
    // whole screen squeezed into one picture (the layout is never changed).
    let single_picture = match session_lease {
        Some(lease)
            if lease.metadata.console_guest && lease.metadata.multi_monitor_plan.is_none() =>
        {
            guest_single_picture(lease).await
        }
        _ => None,
    };
    if let Some((output, _screen)) = single_picture.as_ref() {
        initial_capenc.output_name = Some(output.name.clone());
        (initial_capenc.width, initial_capenc.height) = output.screen_extent();
    }
    // Exact still image (ADR 0016): a single-monitor attachment carries the
    // facts the shared plan needs into every capenc it spawns.
    let (refine_lane_tx, refine_lane_rx) = mpsc::channel(capenc::REFINE_LANE_RECORDS);
    initial_capenc.refine = Some(capenc::RefineForward {
        operator_enabled: cfg.lossless_refinement,
        deck: cfg.deck_refine.clone(),
        lane: refine_lane_tx,
    });
    // Canvas (ADR 0028): a single-monitor software capture serves it to a
    // Deck that offered it; the shared plan decides per spawn.
    initial_capenc.canvas = cfg.deck_canvas.clone().map(|deck| capenc::CanvasForward {
        deck,
        cpu_share: cfg.software_cpu_share,
    });
    // Committed at admission (`session::multi_monitor::admit_requested_topology`)
    // and persisted onto this session's lease (`session::lifecycle`); fixed
    // for this session's lifetime — a reconnect reuses the exact same plan,
    // never a freshly recomputed one (see `SessionRegistry::acquire`).
    let multi_monitor_committed = session_lease.and_then(|lease| {
        lease
            .metadata
            .multi_monitor_plan
            .as_ref()
            .zip(lease.metadata.multi_monitor_carrier)
    });
    // Populated only for `CapencHandle::Multi`: the primary monitor's own
    // idr/frame-stream (mirroring the single-monitor `capenc.idr()` /
    // `capenc.take_frames()` call sites below), every other applied
    // monitor's frame source (muxed in once `queue`/`pump` exist), and the
    // applied capability attached to `ServerHello` before any IDR flows.
    let mut primary_idr: Option<IdrRequester> = None;
    let mut primary_bitrate: Option<BitrateRequester> = None;
    let mut primary_frames_rx: Option<mpsc::Receiver<crate::media::annexb::AccessUnit>> = None;
    let mut multi_monitor_secondary_sources: Vec<multi_capenc::MonitorFrameSource> = Vec::new();
    let mut applied_multi_monitor_capability: Option<ServerMultiMonitorMsg> = None;
    let (capenc, media_plan): (CapencHandle, ResolvedMediaPlan) = match multi_monitor_committed {
        Some((plan, carrier)) => {
            let capture_bindings = match wayland_capture_bindings(
                &cfg,
                plan,
                wayland_now.as_ref(),
                session_lease.map(|lease| &lease.execution),
            ) {
                Ok(bindings) => bindings,
                Err(reason) => {
                    warn!(
                        target: CAPENC,
                        reason,
                        "multi-monitor virtual outputs do not match the committed topology — closing connection"
                    );
                    send_critical_control(
                        &mut sink,
                        close_with_reason(reason),
                        "multi_monitor_outputs_mismatch_close",
                    )
                    .await;
                    return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                }
            };
            let template = MonitorPipelineTemplate {
                binary: initial_capenc.binary.clone(),
                codec: initial_capenc.codec.clone(),
                encoder: cfg.resolved_multi_monitor_encoder(),
                fps: initial_capenc.fps,
                monitor_fps: monitor_rates(&cfg, plan),
                yuv444: initial_capenc.yuv444,
                bit_depth: initial_capenc.bit_depth,
                color_range: initial_capenc.color_range,
                color_matrix: initial_capenc.color_matrix,
                transfer: initial_capenc.transfer,
                color_primaries: initial_capenc.color_primaries,
                desktop_encoding: initial_capenc.desktop_encoding,
                intent: initial_capenc.intent,
                motion_priority: initial_capenc.motion_priority,
                qp_map: initial_capenc.qp_map,
                debug_diagnostics: initial_capenc.debug_diagnostics,
                qp_map_config: cfg.qp_map_config.clone(),
                requested_pipeline: cfg.requested_pipeline,
                codec_pinned: initial_capenc.codec_pinned,
                variant_pinned: initial_capenc.variant_pinned,
                encoder_max_bitrate_bps: initial_capenc.encoder_max_bitrate_bps,
                video_selection: initial_capenc.video_selection,
                client_video: cfg
                    .auth_video_request
                    .as_ref()
                    .map(|request| request.capabilities),
                cursor_mode: initial_capenc.cursor_mode,
                display: initial_capenc.display.clone(),
                xauthority: initial_capenc.xauthority.clone(),
                execution: initial_capenc.execution.clone(),
                session_log_id: initial_capenc.session_log_id.clone(),
                capture_bindings,
                output_names: session_lease
                    .and_then(|lease| lease.metadata.console_shown_outputs.clone())
                    .unwrap_or_default(),
            };
            // The committed plan carries the Deck's request; a sign-in
            // served as another contract (Grading on an eight-bit desktop
            // served as Auto, resolved again at attachment) is planned as
            // served on every display (#596).
            let (encoder_topology, relaxed) =
                multi_monitor::plan_under_served_contract(plan, served_chroma(&cfg));
            if relaxed > 0 {
                info!(
                    target: CAPENC,
                    displays = relaxed,
                    "this attachment is served as a 4:2:0 stream: the displays marked full-colour for the requested preset take the host default"
                );
            }
            let encoder_plan = match encoder_admission::plan_encoder_sets(
                &encoder_topology,
                &template,
                cfg.multi_monitor.nvenc_session_limit,
                cfg.multi_monitor.allow_software_fallback && cfg.exact_pins_allow_software_h264(),
            ) {
                Ok(plan) => plan,
                Err(error) => {
                    warn!(
                        target: CAPENC,
                        %error,
                        "multi-monitor pipeline configuration is invalid — closing connection"
                    );
                    send_critical_control(
                        &mut sink,
                        close_with_reason(CAPTURE_ENCODER_INIT_FAILED),
                        "multi_monitor_config_close",
                    )
                    .await;
                    return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                }
            };
            let admission_targets = qos_targets
                .read()
                .map(|targets| *targets)
                .unwrap_or(cfg.logging.qos_targets);
            let thresholds =
                arcen_media::EncoderAdmissionThresholds::from_qos_targets(admission_targets);
            let (encoder_plan, decision) = match tokio::task::spawn_blocking(move || {
                let decision = encoder_plan.admit_runtime(thresholds);
                (encoder_plan, decision)
            })
            .await
            {
                Ok((plan, Ok(decision))) => (plan, decision),
                Ok((_, Err(error))) => {
                    warn!(
                        target: CAPENC,
                        %error,
                        "multi-monitor encoder admission configuration failed — closing connection"
                    );
                    send_critical_control(
                        &mut sink,
                        close_with_reason("encoder admission failed"),
                        "multi_monitor_encoder_admission_close",
                    )
                    .await;
                    return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                }
                Err(error) => {
                    warn!(
                        target: CAPENC,
                        %error,
                        "multi-monitor encoder admission worker failed — closing connection"
                    );
                    send_critical_control(
                        &mut sink,
                        close_with_reason("encoder admission failed"),
                        "multi_monitor_encoder_admission_worker_close",
                    )
                    .await;
                    return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                }
            };
            encoder_admission::emit_admission_telemetry(&decision);
            let fps_stepdown = decision.fps_stepdown();
            // The accepted candidate's specs *and* the negotiated media roster
            // it was admitted with: the roster names each region's committed
            // bitrate budget, which the applied capability publishes verbatim
            // rather than re-deriving from the resolved geometry.
            let Some((mut specs, mut negotiated_media)) = encoder_plan
                .selected_specs(&decision)
                .map(<[_]>::to_vec)
                .zip(encoder_plan.selected_media_roster(&decision).cloned())
            else {
                warn!(
                    target: CAPENC,
                    "every exact multi-monitor encoder candidate failed measured admission"
                );
                send_critical_control(
                    &mut sink,
                    close_with_reason("encoder capacity admission rejected"),
                    "multi_monitor_encoder_capacity_close",
                )
                .await;
                return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
            };
            if let Some(stepdown) = fps_stepdown {
                for spec in &mut specs {
                    spec.config.fps = spec.config.fps.min(stepdown.admitted_fps);
                }
                negotiated_media = match arcen_media::retarget_encoder_roster_fps(
                    &negotiated_media,
                    stepdown.admitted_fps,
                ) {
                    Ok(media) => media,
                    Err(error) => {
                        warn!(
                            target: CAPENC,
                            %error,
                            "admitted fps step-down could not retarget media roster — closing connection"
                        );
                        send_critical_control(
                            &mut sink,
                            close_with_reason("encoder admission failed"),
                            "multi_monitor_encoder_stepdown_close",
                        )
                        .await;
                        return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                    }
                };
                emit_encoder_admission_fps_reduced(
                    emitter,
                    session_log_id.clone(),
                    stepdown,
                    decision.selected_candidate_index().unwrap_or_default(),
                    negotiated_media.plans().len(),
                    session_user.as_deref(),
                    Some(remote_host),
                );
            }
            let mut supervisor = match MultiCapencSupervisor::start(specs).await {
                Ok(supervisor) => supervisor,
                Err(error) => {
                    // An error, not a warning: at the default log level this
                    // line is the only record of why the stream never started.
                    error!(
                        target: CAPENC,
                        %error,
                        reason_class = multi_capenc_start_close_reason(&error),
                        "multi-monitor capenc pipelines failed before READY — closing connection"
                    );
                    send_critical_control(
                        &mut sink,
                        close_with_reason(multi_capenc_start_close_reason(&error)),
                        "multi_monitor_capenc_startup_close",
                    )
                    .await;
                    return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                }
            };
            let mut sources = supervisor.take_frame_sources();
            // Fail closed rather than let this committed multi-head Xorg
            // geometry silently diverge from what every monitor's own
            // `capenc` child actually resolved and reported in its READY
            // handshake — see `multi_capenc::verify_uniform_exact_pipeline_geometry`.
            // `multi_capenc::build_pipeline_specs` (above) already makes a
            // *policy*-driven clamp/backend split structurally impossible
            // for this host's two permitted concrete encoder requests, but
            // this still checks what actually happened, catching e.g. a
            // genuine hardware quirk that clamps one monitor's resolved
            // geometry even though no policy asked it to. Never a partial
            // multi-monitor session: any mismatch shuts every already
            // -started pipeline down before returning.
            if let Err(error) = multi_capenc::verify_uniform_exact_pipeline_geometry(plan, &sources)
            {
                warn!(
                    target: CAPENC,
                    %error,
                    "multi-monitor pipelines resolved a non-exact or non-uniform geometry/backend — closing connection"
                );
                supervisor.shutdown().await;
                send_critical_control(
                    &mut sink,
                    close_with_reason(CAPTURE_ENCODER_INIT_FAILED),
                    "multi_monitor_geometry_mismatch_close",
                )
                .await;
                return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
            }
            let media_for_capability: Vec<_> = sources
                .iter()
                .map(|source| (source.session_monitor_id, source.plan))
                .collect();
            let gate = multi_monitor_gate(&cfg);
            let capability = match multi_monitor::build_applied_capability(
                &gate,
                plan,
                carrier,
                &media_for_capability,
                &negotiated_media,
                multi_monitor::session_degradation(
                    cfg.served_downgrade.as_ref(),
                    fps_stepdown.as_ref(),
                ),
            ) {
                Ok(capability) => capability,
                Err(error) => {
                    warn!(
                        target: CAPENC,
                        %error,
                        "applied multi_monitor_v1 capability could not be assembled — closing connection"
                    );
                    supervisor.shutdown().await;
                    send_critical_control(
                        &mut sink,
                        close_with_reason(CAPTURE_ENCODER_INIT_FAILED),
                        "multi_monitor_capability_close",
                    )
                    .await;
                    return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                }
            };
            let primary_id = plan.primary().session_monitor_id;
            let Some(primary_position) = sources
                .iter()
                .position(|source| source.session_monitor_id == primary_id)
            else {
                warn!(
                    target: CAPENC,
                    "plan's primary monitor has no matching started pipeline — closing connection"
                );
                supervisor.shutdown().await;
                send_critical_control(
                    &mut sink,
                    close_with_reason(CAPTURE_ENCODER_INIT_FAILED),
                    "multi_monitor_primary_missing_close",
                )
                .await;
                return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
            };
            let primary_source = sources.remove(primary_position);
            let media_plan = primary_source.plan;
            primary_idr = Some(primary_source.idr);
            primary_bitrate = Some(primary_source.bitrate);
            primary_frames_rx = Some(primary_source.frames);
            multi_monitor_secondary_sources = sources;
            applied_multi_monitor_capability = Some(capability);
            (CapencHandle::Multi(supervisor), media_plan)
        }
        None => match capenc::spawn(initial_capenc.clone()).await {
            Ok((session, plan)) => (CapencHandle::Single(session), plan),
            Err(error) => {
                // An error, not a warning: at the default log level this
                // line is the only record of why the stream never started.
                error!(
                    target: CAPENC,
                    %error,
                    reason_class = capenc_start_close_reason(&error),
                    "capenc failed before READY — closing connection"
                );
                send_critical_control(
                    &mut sink,
                    close_with_reason(capenc_start_close_reason(&error)),
                    "capenc_startup_close",
                )
                .await;
                return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
            }
        },
    };
    // The injector is chosen once per attachment from the session's facts.
    // Inside a headless Wayland session only that session's own input
    // socket may inject: uinput would reach the physical seat instead.
    let current_metadata = session_lease.map(|lease| {
        let mut metadata = lease.metadata.clone();
        if wayland_now.is_some() {
            metadata.wayland.clone_from(&wayland_now);
        }
        metadata
    });
    let input_choice = crate::input::choose_input_backend(
        cfg.input_mode == InputMode::Uinput,
        current_metadata.as_ref(),
    );
    let mut wayland_retarget = None;
    let (input_controller, input_stats): (Option<PierInput>, Option<Arc<InputStats>>) =
        match input_choice {
            InputBackendChoice::Disabled => (None, None),
            InputBackendChoice::Refused(reason) => {
                warn!(
                    target: INPUT,
                    reason,
                    "session input injector refused; a Wayland session never falls back to uinput"
                );
                send_critical_control(
                    &mut sink,
                    close_with_reason("session input is unavailable"),
                    "input_setup_close",
                )
                .await;
                capenc.shutdown().await;
                return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
            }
            InputBackendChoice::Wayland(target) => {
                match crate::input::wayland::WaylandInjector::connect(target).await {
                    Ok((mut injector, stats)) => {
                        // A committed topology's regions land on the outputs
                        // that show them.
                        if let Some((plan, _carrier)) = multi_monitor_committed {
                            match RegionInputAdapter::from_plan(plan) {
                                Ok(adapter) => injector.set_region_input(adapter),
                                Err(error) => {
                                    warn!(target: INPUT, %error, "shared Wayland region input adapter setup failed");
                                    send_critical_control(
                                        &mut sink,
                                        close_with_reason("session input is unavailable"),
                                        "region_input_setup_close",
                                    )
                                    .await;
                                    capenc.shutdown().await;
                                    return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                                }
                            }
                        }
                        // Only the pen of the desktop this attachment
                        // serves, which exists only when its grant to that
                        // desktop's user succeeded.
                        #[cfg(target_os = "linux")]
                        if let Some(pen) = session_lease.and_then(SessionLease::seat_pen) {
                            warn!(
                                target: INPUT,
                                seat = %pen.seat(),
                                uid = pen.uid(),
                                "LAB: pen samples go to this desktop's private-seat tablet"
                            );
                            injector.use_seat_pen(pen);
                        }
                        let proof = injector.proof();
                        let capabilities = proof.capabilities();
                        info!(
                            target: INPUT,
                            connection = proof.facts().connection,
                            generation = proof.facts().generation,
                            device_types = proof.facts().device_types,
                            keyboard = ?capabilities.keyboard,
                            pointer = ?capabilities.pointer,
                            touch = ?capabilities.touch,
                            pen = ?capabilities.pen,
                            eis_offered = ?proof.facts().eis_offered,
                            text = ?proof.facts().text,
                            facts = ?proof.proven_facts(Default::default()),
                            "session-bound Wayland input injector proven"
                        );
                        wayland_retarget = Some(injector.retarget_handle());
                        (Some(PierInput::Wayland(injector)), Some(stats))
                    }
                    Err(error) => {
                        warn!(
                            target: INPUT,
                            %error,
                            "session-bound Wayland input injector could not be proven; refusing the attachment"
                        );
                        send_critical_control(
                            &mut sink,
                            close_with_reason("session input is unavailable"),
                            "input_setup_close",
                        )
                        .await;
                        capenc.shutdown().await;
                        return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                    }
                }
            }
            InputBackendChoice::Uinput => {
                // The ABS range stays aligned to the fixed X11 raster. ViewPortIn
                // changes capture scaling, not the pointer's normalized X space.
                //
                // A committed multi-monitor plan takes priority: its dedicated
                // `DedicatedXorg` never holds a `MetaModeGuard` (multi-monitor
                // sessions are always fixed-topology, never live-resized), so
                // `display.raster_size()` is always `None` there, and
                // `media_plan` alone only reflects the *primary* monitor's own
                // footprint. The global absolute pointer/pen device must instead
                // span the whole RandR-verified combined desktop
                // (`plan.virtual_width`/`virtual_height`). Region-local logical
                // coordinates stay in the shared region domain until
                // `input::region_adapter` maps them into this final combined
                // raster. Relative motion is unaffected: it uses the separate
                // relative device, never this absolute-device sizing.
                let (device_w, device_h) = resolve_input_raster(
                    multi_monitor_committed
                        .map(|(plan, _carrier)| (plan.virtual_width, plan.virtual_height))
                        .or(single_picture.as_ref().map(|(_, screen)| *screen)),
                    display.as_ref().and_then(|r| r.raster_size()),
                    (media_plan.width, media_plan.height),
                );
                let region_input = match multi_monitor_committed
                    .map(|(plan, _carrier)| RegionInputAdapter::from_plan(plan))
                    .transpose()
                {
                    Ok(adapter) => adapter,
                    Err(error) => {
                        warn!(target: INPUT, %error, "shared Linux region input adapter setup failed");
                        send_critical_control(
                            &mut sink,
                            close_with_reason(INPUT_SETUP_FAILED_REASON),
                            "region_input_setup_close",
                        )
                        .await;
                        capenc.shutdown().await;
                        return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                    }
                };
                // The devices are named for the dedicated X server this
                // attachment drives; that server admits nothing else.
                let input_display = current_metadata
                    .as_ref()
                    .map_or(cfg.session_display.as_str(), |metadata| {
                        metadata.display.as_str()
                    });
                let joined_console = current_metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.console);
                let identity = match crate::input::session_input_identity(
                    input_display,
                    joined_console,
                ) {
                    Ok(identity) => identity,
                    Err(error) => {
                        error!(target: INPUT, %error, "native uinput refused: no X display to bind the devices to");
                        send_critical_control(
                            &mut sink,
                            close_with_reason(INPUT_SETUP_FAILED_REASON),
                            "input_setup_close",
                        )
                        .await;
                        capenc.shutdown().await;
                        return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                    }
                };
                match InputController::new(device_w, device_h, region_input, identity) {
                    Ok((mut controller, stats)) => {
                        controller
                            .set_picture(single_picture.as_ref().map(|(output, _)| output.clone()));
                        // Committed text is typed on this session's own X
                        // server; without it the session types key
                        // positions only, as before.
                        match controller.attach_x11_text(
                            input_display,
                            cfg.xauthority.as_deref().map(std::path::Path::new),
                        ) {
                            Ok(()) => info!(target: INPUT, "committed text available on Xorg"),
                            Err(error) => {
                                warn!(target: INPUT, %error, "committed text unavailable on Xorg");
                            }
                        }
                        info!(
                            target: INPUT,
                            device_w, device_h,
                            pen_available = controller.pen_available(),
                            session_input = %identity.session_token(),
                            "native uinput device created"
                        );
                        // Give Xorg/libinput time to process the udev hotplug and
                        // create the tablet tool virtual subdevice before the client
                        // connects and starts sending pen events. Without this wait,
                        // early pen events arrive while libinput has not yet opened
                        // the evdev fd — those events are silently dropped by the
                        // kernel's evdev ring (no fd = no reader). ~1 s is needed
                        // in practice for a libinput tablet "Pen (0)" subdevice to
                        // appear; 1.5 s gives comfortable margin.
                        if controller.pen_available() {
                            tokio::time::sleep(Duration::from_millis(1500)).await;
                        }
                        (Some(PierInput::Uinput(controller)), Some(stats))
                    }
                    Err(error) => {
                        warn!(target: INPUT, %error, "native uinput setup failed");
                        send_critical_control(
                            &mut sink,
                            close_with_reason(INPUT_SETUP_FAILED_REASON),
                            "input_setup_close",
                        )
                        .await;
                        capenc.shutdown().await;
                        return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                    }
                }
            }
        };
    // A joined console's X server takes every device on its seat, and so
    // would any other X server there: each typed device is admitted only
    // while it is proved to reach the joined desktop alone
    // (`net::joined_input`). An essential one that is not refuses the
    // attachment before anything is injected; an unproved pen is released
    // before the hello could claim it.
    let mut input_controller = input_controller;
    let joined_input_plan = match (input_controller.as_mut(), current_metadata.as_ref()) {
        (Some(input @ PierInput::Uinput(_)), Some(metadata)) if metadata.console => {
            match super::joined_input::admit(input, metadata).await {
                Ok(plan) => Some(plan),
                Err(reason) => {
                    send_critical_control(
                        &mut sink,
                        close_with_reason(&reason),
                        "joined_input_refused_close",
                    )
                    .await;
                    capenc.shutdown().await;
                    return AttachmentEnd::terminal(SessionEndReason::InputLost);
                }
            }
        }
        _ => None,
    };
    // Runtime-established truth only, probed/created above before this
    // `ServerHello` is built: `false` whenever the tablet-tool uinput device
    // was not actually created, including when the input backend is off.
    // Pen failure alone must never fail this match arm or disable
    // mouse/keyboard, which is why it is read from the already-constructed
    // controller rather than gating construction above.
    let pen_capabilities = input_controller.as_ref().map_or(
        crate::session::handshake::PenCapabilityTruth::UNAVAILABLE,
        PierInput::pen_capabilities,
    );
    let pen_available = pen_capabilities.pen_available();
    // Why a Wayland session has no pen, with the evidence the Deck is shown.
    let pen_unavailable = input_controller
        .as_ref()
        .and_then(PierInput::pen_unavailable);
    let region_input_available = input_controller
        .as_ref()
        .is_some_and(PierInput::region_input_available);

    // The child has initialized its real capture+encoder path. Only now can the
    // host advertise the active backend and format truthfully.
    let microphone_backend_available = cfg.microphone_input_enabled
        && microphone_recovery_verified
        && if let Some(lease) = session_lease {
            crate::microphone_input::probe_backend(&cfg.pactl_bin, &lease.execution).await
        } else {
            false
        };
    info!(
        target: AUDIO,
        event = "mic_linux_backend_probe",
        sid = %session_log_id,
        operator_enabled = cfg.microphone_input_enabled,
        backend = "pulseaudio_pipe_source",
        backend_available = microphone_backend_available,
        recovery_verified = microphone_recovery_verified,
        reason = if cfg.microphone_input_enabled {
            if microphone_backend_available { "available" } else { "backend_unavailable" }
        } else {
            "policy_off"
        },
        "Linux microphone backend probe completed"
    );
    let hello_aggregate_backend = aggregate_plan_acceleration(
        std::iter::once(&media_plan).chain(
            multi_monitor_secondary_sources
                .iter()
                .map(|source| &source.plan),
        ),
    );
    // A joined console's desk privacy changes are subscribed before the
    // hello is built, and the hello says the desk as it is then: a change
    // after it is never missed (`desk_privacy_update`).
    let mut desk_updates = session_lease.and_then(SessionLease::console_desk_updates);
    let hello_desk = desk_for_hello(desk_updates.as_mut());
    let mut hello = build_server_hello(
        &cfg,
        &media_plan,
        hello_aggregate_backend,
        session_lease.map(|lease| &lease.metadata),
        resize_supported,
        microphone_backend_available,
        pen_capabilities,
        region_input_available,
    );
    if let Some(status) = hello_desk {
        hello.desk_privacy = Some(status.token().to_owned());
    }
    let mut desk_told = hello_desk;
    // The hello names what is served: a capture source that decided
    // admission itself (the Wayland provider) serves its admitted contract,
    // so a Speed request served as Auto is announced as Auto.
    hello.active_pipeline = hello
        .active_pipeline
        .map(|by_request| served_pipeline_from_admission(capenc.admitted_epoch(), || by_request));
    hello.negotiated_transport = Some(active_transport.to_string());
    // Committed text: only a Wayland session whose agent types it says so,
    // and characters beyond its layout only with an input-method route.
    if let Some(unicode) = input_controller
        .as_ref()
        .and_then(PierInput::text_capability)
    {
        hello.input_capabilities.text_commit = InputCapabilityAvailability::Available;
        hello.input_capabilities.text_commit_unicode = if unicode {
            InputCapabilityAvailability::Available
        } else {
            InputCapabilityAvailability::Unavailable
        };
    }
    // Lock states: only where the session's Caps Lock key provably sets the
    // X server's Lock, so a Deck's stated Caps Lock never presses a
    // remapped key (Escape, Control, Backspace).
    if input_controller
        .as_ref()
        .is_some_and(PierInput::lock_states_capability)
    {
        hello.input_capabilities.lock_states = InputCapabilityAvailability::Available;
    }
    if let Some(capability) = applied_multi_monitor_capability.as_ref() {
        hello = match hello.with_multi_monitor_v1(capability) {
            Ok(hello) => hello,
            Err(error) => {
                warn!(
                    target: SESSION,
                    %error,
                    "applied multi_monitor_v1 capability rejected by hello encoder — closing connection"
                );
                capenc.shutdown().await;
                return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
            }
        };
    }
    // Exact still image: the shared plan for what capenc actually serves.
    // The refine lane is granted, and the hello says so, only when it is on;
    // the hello carries the plan only to a Deck that asked for it.
    let refine_plan = arcen_media::refine::plan_for_capture(
        capenc::REFINE_COMPILED,
        cfg.lossless_refinement,
        cfg.deck_refine.as_ref(),
        arcen_media::refine::CaptureRefineFacts {
            depth: media_plan.video.bit_depth,
            chroma: media_plan.video.chroma,
            transfer: media_plan.video.transfer,
            primaries: media_plan.video.primaries,
            source: arcen_media::refine::RefineSourceKind::for_linux_capture(
                media_plan.video.bit_depth,
            ),
            single_monitor: matches!(capenc, CapencHandle::Single(_)),
        },
    );
    if cfg.deck_refine.is_some() {
        hello.lossless_refine = Some(refine_plan.hello_status());
    }
    // Canvas (ADR 0028): what the capture was started with, told only to a
    // Deck that offered it.
    if cfg.deck_canvas.is_some() {
        let canvas_plan = match &capenc {
            CapencHandle::Single(session) => session.canvas_plan().clone(),
            CapencHandle::Multi(_) => arcen_media::canvas::serve::multi_monitor_off(),
        };
        info!(
            target: MEDIA,
            state = if canvas_plan.is_on() { "on" } else { "off" },
            reason = if canvas_plan.is_on() { "" } else { canvas_plan.off_reason() },
            "canvas plan"
        );
        hello.canvas = canvas_plan.status;
    }
    info!(
        target: MEDIA,
        state = if refine_plan.is_on() { "on" } else { "off" },
        reason = match refine_plan {
            arcen_media::refine::RefinePlan::Off(reason) => reason.token(),
            arcen_media::refine::RefinePlan::On { .. } => "",
        },
        deck_asked = cfg.deck_refine.is_some(),
        "{}",
        arcen_telemetry::names::refine::PLAN
    );
    // Authorize this attachment's lanes before the hello: the Deck learns
    // the binding first, and the Pier opens video and audio only after it
    // sent the grant.
    let lane_grant = match arcen_transport::quic::grant_attachment(
        &lanes,
        arcen_transport::quic::next_attachment_generation(),
        arcen_protocol::lanes::LaneRoleSet::for_grant(refine_plan.is_on()),
    )
    .map_err(|error| error.to_string())
    .and_then(|grant| serde_json::to_string(&grant).map_err(|error| error.to_string()))
    {
        Ok(json) => json,
        Err(error) => {
            warn!(target: SESSION, %error, "lane attachment grant failed — closing connection");
            capenc.shutdown().await;
            return AttachmentEnd::terminal(SessionEndReason::ProtocolError);
        }
    };
    if !send_critical_control(&mut sink, Message::Text(lane_grant), "lane_attachment").await {
        capenc.shutdown().await;
        return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
    }
    match serde_json::to_string(&hello) {
        Ok(json) => {
            if !send_critical_control(&mut sink, Message::Text(json), "server_hello").await {
                capenc.shutdown().await;
                return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
            }
        }
        Err(e) => {
            warn!(target: SESSION, error = %e, "failed to serialize server_hello");
            capenc.shutdown().await;
            return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
        }
    }
    debug!(target: SESSION, "server_hello sent");
    let client_hello = match receive_client_hello(&mut stream, HANDSHAKE_MESSAGE_TIMEOUT).await {
        Ok(hello) => {
            info!(
                target: SESSION,
                peer_build = %peer_deck_build(&hello),
                "peer Deck build"
            );
            hello
        }
        Err(error) => {
            warn!(target: SESSION, %error, "client hello rejected");
            send_critical_control(
                &mut sink,
                close_with_reason("client capability exchange failed"),
                "client_hello_close",
            )
            .await;
            capenc.shutdown().await;
            return handshake_receive_attachment_end(&error, refresh.as_ref());
        }
    };
    // The Deck's product and release, for the session summary (#467).
    let (deck_product, deck_version) = client_hello
        .build_identity()
        .ok()
        .flatten()
        .map(|identity| (identity.product, identity.version))
        .unzip();
    if let Some(initial) = cfg.auth_video_request.as_ref() {
        let echoed =
            arcen_protocol::messages::ClientVideoCapabilitiesMsg::from_client_hello(&client_hello);
        if echoed != initial.capabilities {
            warn!(
                target: SESSION,
                "ClientHello video capabilities differ from the authenticated setup request"
            );
            send_critical_control(
                &mut sink,
                close_with_reason(
                    "client video capabilities differ from authenticated setup request",
                ),
                "client_video_capability_mismatch_close",
            )
            .await;
            capenc.shutdown().await;
            return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
        }
    }
    if applied_multi_monitor_capability.is_some()
        && !match_layout_region_input_negotiated(region_input_available, &client_hello)
    {
        warn!(
            target: SESSION,
            required_input_protocol = REGION_INPUT_PROTOCOL_VERSION,
            host_region_input = region_input_available,
            client_input_protocol = client_hello.input_protocol_version,
            client_region_input = ?client_hello.input_capabilities.region_input,
            "multi-monitor client did not negotiate region input"
        );
        send_critical_control(
            &mut sink,
            close_with_reason("multi-monitor region input capability required"),
            "region_input_negotiation_close",
        )
        .await;
        capenc.shutdown().await;
        return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
    }
    let _negotiated_transport =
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
                warn!(
                    target: SESSION,
                    client_capabilities = ?client_hello.transport_capabilities,
                    "transport negotiation failed: no common transport capability"
                );
                send_critical_control(
                    &mut sink,
                    close_with_reason("no common transport capability"),
                    "transport_negotiation_close",
                )
                .await;
                capenc.shutdown().await;
                return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
            }
        };
    let initial_quality =
        match receive_quality_settings(&mut stream, HANDSHAKE_MESSAGE_TIMEOUT).await {
            Ok(quality) => quality,
            Err(error) => {
                warn!(target: SESSION, %error, "initial quality settings rejected");
                send_critical_control(
                    &mut sink,
                    close_with_reason("initial quality negotiation failed"),
                    "quality_settings_close",
                )
                .await;
                capenc.shutdown().await;
                return handshake_receive_attachment_end(&error, refresh.as_ref());
            }
        };
    if let Some(initial) = cfg.auth_video_request.as_ref() {
        if initial_quality != initial.quality {
            warn!(
                target: SESSION,
                "quality_settings differ from the authenticated setup request"
            );
            send_critical_control(
                &mut sink,
                close_with_reason("quality settings differ from authenticated video request"),
                "quality_video_request_mismatch_close",
            )
            .await;
            capenc.shutdown().await;
            return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
        }
    }
    if client_hello.cursor_preference != cursor_preference {
        warn!(
            target: SESSION,
            "ClientHello cursor preference differs from authenticated decision"
        );
    }
    // Honour the client's codec/chroma request when it differs from the
    // host default and the concrete backend can produce it.
    //
    // Protocol order: capenc must start before server_hello so the hello
    // truthfully reports the active codec. After hello the client sends
    // quality_settings with its preference. If that preference differs,
    // respawn capenc now — before any frame pump or queue is created — so
    // every downstream component sees the client-requested plan.
    //
    let served_contract = served_pipeline_contract_for_quality(
        cfg.requested_pipeline,
        media_plan,
        initial_capenc.motion_priority,
        hello_aggregate_backend,
        cfg.codec_pinned || cfg.variant_pinned || cfg.requested_pipeline.is_none(),
    );
    let mut active_encode_intent =
        served_contract.map_or(initial_capenc.intent, |contract| contract.intent);
    let mut active_motion_priority =
        served_contract.map_or(initial_capenc.motion_priority, |contract| contract.priority);
    let (mut capenc, media_plan) = match capenc {
        CapencHandle::Multi(supervisor) => {
            if cfg.auth_video_request.is_none() {
                let adaptive = initial_quality.video_selection
                    == arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;
                let codec_mismatch = !adaptive
                    && !initial_quality.codec.is_empty()
                    && initial_quality.codec != media_plan.codec_token();
                let chroma_mismatch = !initial_quality.chroma.is_empty()
                    && initial_quality.chroma != media_plan.chroma_token();
                let (bit_depth, color_range, color_matrix) =
                    resolve_client_color_request_with_matrix_caps(
                        cfg.color_policy,
                        ColorCeiling {
                            bit_depth: cfg.bit_depth,
                            color_range: cfg.color_range,
                            color_matrix: cfg.color_matrix,
                        },
                        ClientColorRequest {
                            bit_depth: BitDepth::from_token(&initial_quality.bit_depth),
                            color_range: ColorRange::from_token(&initial_quality.color_range),
                            color_matrix: ColorMatrix::from_token(&initial_quality.color_matrix),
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
                let color_mismatch = bit_depth != media_plan.video.bit_depth
                    || color_range != media_plan.video.range
                    || color_matrix != media_plan.video.matrix;
                let intent_mismatch = EncodeIntent::from_token(&initial_quality.encode_intent)
                    .is_some_and(|intent| intent != cfg.requested_encode_intent());
                let priority_mismatch = arcen_media::video::MotionPriority::from_token(
                    &initial_quality.motion_priority,
                )
                .is_some_and(|priority| priority != cfg.requested_motion_priority());
                if codec_mismatch
                    || chroma_mismatch
                    || color_mismatch
                    || intent_mismatch
                    || priority_mismatch
                {
                    warn!(
                        target: SESSION,
                        "legacy multi-monitor quality change requires a whole-roster reconnect"
                    );
                    send_critical_control(
                        &mut sink,
                        close_with_reason(
                            "legacy multi-monitor quality change is unsupported; reconnect with a current Arcen Deck",
                        ),
                        "legacy_multi_monitor_quality_close",
                    )
                    .await;
                    CapencHandle::Multi(supervisor).shutdown().await;
                    return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                }
            }
            (CapencHandle::Multi(supervisor), media_plan)
        }
        CapencHandle::Single(session) => {
            let adaptive = initial_quality.video_selection
                == arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;
            let want_codec = if adaptive {
                media_plan.codec_token()
            } else {
                initial_quality.codec.as_str()
            };
            let want_yuv444 = initial_quality.chroma == "yuv444";
            let codec_mismatch =
                !adaptive && !want_codec.is_empty() && want_codec != media_plan.codec_token();
            let chroma_mismatch = want_codec != "h264" // h264 only supports yuv420
                && !initial_quality.chroma.is_empty()
                && want_yuv444 != matches!(media_plan.video.chroma, ChromaSubsampling::Yuv444);

            // Parse the client's bit_depth/color_range/color_matrix tokens.
            // An unrecognised token is logged distinctly and treated as no
            // client preference for that axis (exactly like an absent field
            // from an old client) rather than silently defaulted — a
            // silently-defaulted colour field would produce a stream that
            // lies about its own colour, which is the exact failure this
            // workstream exists to remove.
            let requested_bit_depth = BitDepth::from_token(&initial_quality.bit_depth);
            if requested_bit_depth.is_none() {
                warn!(
                    target: SESSION,
                    token = initial_quality.bit_depth.as_str(),
                    "quality_settings bit_depth token not recognised — treating as no client preference"
                );
            }
            let requested_color_range = ColorRange::from_token(&initial_quality.color_range);
            if requested_color_range.is_none() {
                warn!(
                    target: SESSION,
                    token = initial_quality.color_range.as_str(),
                    "quality_settings color_range token not recognised — treating as no client preference"
                );
            }
            let requested_color_matrix = ColorMatrix::from_token(&initial_quality.color_matrix);
            if requested_color_matrix.is_none() {
                warn!(
                    target: SESSION,
                    token = initial_quality.color_matrix.as_str(),
                    "quality_settings color_matrix token not recognised — treating as no client preference"
                );
            }
            // Intent gets the same treatment as the colour axes above, for the
            // same reason: an unrecognised token is a client that means
            // something this host does not understand, and guessing at it
            // would spend the session's latency budget on an intent nobody
            // asked for. Unlike them it has no operator-configured ceiling to
            // resolve against, so "no preference" is simply what this session
            // already spawned with.
            let requested_intent = served_contract
                .is_none()
                .then(|| EncodeIntent::from_token(&initial_quality.encode_intent))
                .flatten();
            if served_contract.is_none() && requested_intent.is_none() {
                warn!(
                    target: SESSION,
                    token = initial_quality.encode_intent.as_str(),
                    "quality_settings encode_intent token not recognised — treating as no client preference"
                );
            }
            let resolved_intent = served_contract.map_or_else(
                || requested_intent.unwrap_or(initial_capenc.intent),
                |contract| contract.intent,
            );
            let requested_priority = served_contract
                .is_none()
                .then(|| {
                    arcen_media::video::MotionPriority::from_token(&initial_quality.motion_priority)
                })
                .flatten();
            if served_contract.is_none() && requested_priority.is_none() {
                warn!(
                    target: SESSION,
                    token = initial_quality.motion_priority.as_str(),
                    "quality_settings motion_priority token not recognised — treating as no client preference"
                );
            }
            let resolved_priority = served_contract.map_or_else(
                || requested_priority.unwrap_or(initial_capenc.motion_priority),
                |contract| contract.priority,
            );
            // Policy precedence, then the absolute client-capability
            // cross-check: never grant more than `client_hello` claimed this
            // client can decode, regardless of what policy would otherwise
            // serve.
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
            let color_mismatch = resolved_bit_depth != media_plan.video.bit_depth
                || resolved_color_range != media_plan.video.range
                || resolved_color_matrix != media_plan.video.matrix;
            // Intent is fixed at spawn exactly as codec and chroma are, so
            // honouring a change costs the same respawn. Without this term a
            // client that already agrees with the host on every format axis —
            // the common case for a grading session, which asks for the
            // host's own 10-bit 4:4:4 plan — could never move the encoder off
            // latency-first at all.
            let intent_mismatch = resolved_intent != initial_capenc.intent;
            let priority_mismatch = resolved_priority != initial_capenc.motion_priority;

            if codec_mismatch
                || chroma_mismatch
                || color_mismatch
                || intent_mismatch
                || priority_mismatch
            {
                if let Some(concrete_encoder) = concrete_encoder_for(media_plan) {
                    // `codec_mismatch`/`chroma_mismatch` above read an empty
                    // field as "this client states no preference on that
                    // axis". A respawn triggered by one of the other axes has
                    // to honour that same reading, or an intent-only or
                    // colour-only request would hand capenc an empty codec
                    // token it must reject and quietly drop a 4:4:4 session to
                    // 4:2:0 on the way through.
                    let stated_codec = if want_codec.is_empty() {
                        media_plan.codec_token()
                    } else {
                        want_codec
                    };
                    let final_yuv444 = if initial_quality.chroma.is_empty() {
                        matches!(media_plan.video.chroma, ChromaSubsampling::Yuv444)
                    } else {
                        want_yuv444 && stated_codec != "h264"
                    };
                    let want_codec_enum =
                        VideoCodec::from_token(stated_codec).unwrap_or(media_plan.video.codec);
                    // Read from the client rather than hard-coded to BT.709.
                    // These two axes are how a Deck asks for HDR, and pinning
                    // them here meant a PQ/BT.2020 request was served as
                    // BT.709 while depth, chroma and matrix were honoured --
                    // a stream whose signalling contradicted the ask.
                    //
                    // An unknown or absent token falls back to the host's
                    // current contract, not to a guess: a newer client naming
                    // a transfer this build does not know must not be served
                    // something arbitrary.
                    let requested_transfer =
                        TransferCharacteristics::from_token(&initial_quality.transfer)
                            .unwrap_or(media_plan.video.transfer);
                    let requested_primaries =
                        ColorPrimaries::from_token(&initial_quality.color_primaries)
                            .unwrap_or(media_plan.video.primaries);
                    let candidate_video = VideoConfiguration {
                        codec: want_codec_enum,
                        chroma: if final_yuv444 {
                            ChromaSubsampling::Yuv444
                        } else {
                            ChromaSubsampling::Yuv420
                        },
                        bit_depth: resolved_bit_depth,
                        range: resolved_color_range,
                        matrix: resolved_color_matrix,
                        primaries: requested_primaries,
                        transfer: requested_transfer,
                    };
                    // Validate coherence and backend capability before ever
                    // forwarding this to capenc: an incoherent request (e.g.
                    // an identity matrix below 4:4:4) or one this concrete
                    // backend cannot serve (e.g. 12-bit on NVENC) falls back
                    // to the host's current plan with a logged reason,
                    // rather than being handed to capenc to reject blindly.
                    // The same desktop rule the auth-time plan went through:
                    // a later request may not reach an eight-bit contract a
                    // PQ desktop cannot serve, which capenc would refuse and
                    // end the session over.
                    let desktop_refusal = arcen_media::video::resolve_desktop_plan(
                        candidate_video,
                        initial_capenc.desktop_encoding,
                    )
                    .err();
                    // A source that states its own admission (the Wayland
                    // provider) has only eight-bit SDR compositions: a later
                    // Grading/HDR-shaped request keeps the admitted Auto plan
                    // the hello already announced instead of respawning into
                    // a refusal and a codec fallback the Deck was not told.
                    let eight_bit_sdr = VideoConfiguration {
                        codec: candidate_video.codec,
                        ..arcen_media::video::pipeline_contract(
                            arcen_media::video::PipelineId::Auto,
                        )
                        .colour
                    };
                    // A fixed eight-bit Xorg desktop has no ten-bit samples
                    // to give; its depth cannot change while it runs.
                    let desktop_depth_refusal = cfg
                        .attached_desktop_depth
                        .filter(|depth| resolved_bit_depth > depth.max_bit_depth());
                    if session.capture_admission().is_some() && candidate_video != eight_bit_sdr {
                        warn!(
                            target: SESSION,
                            want_chroma = initial_quality.chroma.as_str(),
                            want_bit_depth = resolved_bit_depth.token(),
                            want_color_range = resolved_color_range.token(),
                            want_transfer = candidate_video.transfer.token(),
                            host_codec = media_plan.codec_token(),
                            host_chroma = media_plan.chroma_token(),
                            "this capture serves eight-bit SDR only — keeping the admitted plan"
                        );
                        (CapencHandle::Single(session), media_plan)
                    } else if cfg.desktop_depth_downgraded && candidate_video != eight_bit_sdr {
                        // The Deck's settings still describe the ten-bit
                        // preset it asked for; this attachment was resolved
                        // to Auto on an eight-bit desktop and stays there.
                        warn!(
                            target: SESSION,
                            want_chroma = initial_quality.chroma.as_str(),
                            want_bit_depth = resolved_bit_depth.token(),
                            host_codec = media_plan.codec_token(),
                            host_chroma = media_plan.chroma_token(),
                            reason = arcen_media::video::AdmissionReason::EightBitSource.token(),
                            "this attachment is served as Auto on an eight-bit Xorg desktop — keeping the Auto plan"
                        );
                        (CapencHandle::Single(session), media_plan)
                    } else if let Some(depth) = desktop_depth_refusal {
                        warn!(
                            target: SESSION,
                            want_bit_depth = resolved_bit_depth.token(),
                            desktop_depth = depth.x11_depth(),
                            reason = arcen_media::video::AdmissionReason::EightBitSource.token(),
                            "client quality_settings ask for more bits than this persistent Xorg desktop was started with — keeping host plan"
                        );
                        (CapencHandle::Single(session), media_plan)
                    } else if let Some(error) = desktop_refusal {
                        warn!(
                            target: SESSION,
                            %error,
                            want_bit_depth = resolved_bit_depth.token(),
                            "client quality_settings ask for a contract this desktop cannot serve truthfully — keeping host plan"
                        );
                        (CapencHandle::Single(session), media_plan)
                    } else if !color_contract_is_servable(candidate_video, &media_plan) {
                        warn!(
                            target: SESSION,
                            want_codec,
                            want_chroma = initial_quality.chroma.as_str(),
                            want_bit_depth = resolved_bit_depth.token(),
                            want_color_range = resolved_color_range.token(),
                            want_color_matrix = resolved_color_matrix.token(),
                            want_encode_intent = resolved_intent.token(),
                            want_motion_priority = resolved_priority.token(),
                            host_codec = media_plan.codec_token(),
                            host_chroma = media_plan.chroma_token(),
                            "resolved colour/codec request is incoherent or unsupported by this backend — keeping host plan"
                        );
                        (CapencHandle::Single(session), media_plan)
                    } else {
                        info!(
                            target: SESSION,
                            want_codec,
                            want_chroma = initial_quality.chroma.as_str(),
                            want_bit_depth = resolved_bit_depth.token(),
                            want_color_range = resolved_color_range.token(),
                            want_color_matrix = resolved_color_matrix.token(),
                            want_encode_intent = resolved_intent.token(),
                            want_motion_priority = resolved_priority.token(),
                            host_codec = media_plan.codec_token(),
                            host_chroma = media_plan.chroma_token(),
                            "client quality_settings differ from initial plan — respawning capenc"
                        );
                        let mut override_config = initial_capenc.clone();
                        override_config.codec = stated_codec.to_string();
                        override_config.yuv444 = final_yuv444;
                        override_config.bit_depth = resolved_bit_depth;
                        override_config.color_range = resolved_color_range;
                        override_config.color_matrix = resolved_color_matrix;
                        override_config.intent = resolved_intent;
                        override_config.motion_priority = resolved_priority;
                        override_config.encoder = concrete_encoder;
                        active_encode_intent = override_config.intent;
                        active_motion_priority = override_config.motion_priority;
                        session.shutdown().await;
                        match capenc::spawn(override_config.clone()).await {
                            Ok((session, plan)) => {
                                info!(
                                    target: SESSION,
                                    resolved_codec = plan.codec_token(),
                                    resolved_chroma = plan.chroma_token(),
                                    resolved_bit_depth = plan.bit_depth_token(),
                                    resolved_color_range = plan.range_token(),
                                    resolved_color_matrix = plan.matrix_token(),
                                    // Not carried on `ResolvedMediaPlan`:
                                    // intent changes how the encoder spends
                                    // its budget, never what format it
                                    // announces, so the requested value is
                                    // the only truth there is to report.
                                    resolved_encode_intent = override_config.intent.token(),
                                    resolved_motion_priority = override_config.motion_priority.token(),
                                    "capenc respawn for client codec request succeeded"
                                );
                                (CapencHandle::Single(session), plan)
                            }
                            Err(error) => {
                                warn!(
                                    target: CAPENC,
                                    %error,
                                    "capenc respawn for client codec request failed — closing connection"
                                );
                                send_critical_control(
                                    &mut sink,
                                    close_with_reason("codec override respawn failed"),
                                    "codec_respawn_close",
                                )
                                .await;
                                return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                            }
                        }
                    }
                } else {
                    warn!(
                        target: SESSION,
                        want_codec,
                        want_chroma = initial_quality.chroma.as_str(),
                        want_bit_depth = resolved_bit_depth.token(),
                        want_color_range = resolved_color_range.token(),
                        want_color_matrix = resolved_color_matrix.token(),
                        want_encode_intent = resolved_intent.token(),
                        want_motion_priority = resolved_priority.token(),
                        host_codec = media_plan.codec_token(),
                        "client requested codec unsupported by this backend — keeping host plan"
                    );
                    (CapencHandle::Single(session), media_plan)
                }
            } else {
                (CapencHandle::Single(session), media_plan)
            }
        }
    };
    // A capture source that decided admission itself (the Wayland provider)
    // states the contract it serves; that, not the request, sets priority,
    // intent and the served-pipeline label.
    let admitted_epoch = capenc.admitted_epoch();
    if let Some(epoch) = admitted_epoch {
        active_encode_intent = epoch.intent;
        active_motion_priority = epoch.priority;
    }
    let active_encoder = concrete_encoder_for(media_plan).unwrap_or(initial_capenc.encoder);
    let mut active_capenc_config = initial_capenc.clone().pinned_to_active_plan(
        &media_plan,
        active_encoder,
        active_encode_intent,
        active_motion_priority,
    );
    let active_aggregate_backend = aggregate_plan_acceleration(
        std::iter::once(&media_plan).chain(
            multi_monitor_secondary_sources
                .iter()
                .map(|source| &source.plan),
        ),
    );
    if timezone_echo_mismatch(
        authoritative_timezone.as_ref(),
        client_hello.timezone.as_deref(),
    ) {
        warn!(
            target: SESSION,
            "ClientHello timezone differs from authoritative desktop decision"
        );
    }
    let clipboard_bridge =
        crate::clipboard::eligibility(&cfg, session_lease.map(|lease| &lease.metadata));
    let clipboard_negotiation = crate::clipboard::negotiate(
        cfg.clipboard_policy,
        clipboard_bridge.is_ok(),
        &client_hello,
    );
    let mut clipboard_process = None;
    let mut clipboard_agent = None;
    if let (Some(negotiation), Some(lease), Ok(bridge)) =
        (clipboard_negotiation, session_lease, clipboard_bridge)
    {
        match bridge {
            crate::clipboard::ClipboardBridgeKind::X11Child => {
                let Some(binary) = session_agent_binary.clone() else {
                    warn!(target: SESSION, "clipboard agent binary unavailable");
                    capenc.shutdown().await;
                    return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                };
                match spawn_clipboard_agent(&binary, &lease.execution, negotiation, &session_log_id)
                    .await
                {
                    Ok((process, websocket)) => {
                        info!(
                            target: SESSION,
                            event = "clipboard_bridge_ready",
                            backend = "x11_child",
                            console = lease.metadata.console,
                            "clipboard bridge started as the session's user on its display"
                        );
                        clipboard_process = Some(process);
                        clipboard_agent = Some(crate::clipboard::ClipboardBridgeLink::new(
                            websocket,
                            crate::clipboard::ClipboardBridgeKind::X11Child,
                        ));
                    }
                    // A joined console is the desktop the user already had:
                    // as on Wayland, a clipboard that cannot start turns the
                    // clipboard off for this attachment, not the desktop.
                    Err(error) if lease.metadata.console => warn!(
                        target: SESSION,
                        event = "clipboard_bridge_unavailable",
                        backend = "x11_child",
                        %error,
                        "clipboard bridge unavailable; clipboard off for this attachment"
                    ),
                    Err(error) => {
                        warn!(target: SESSION, %error, "clipboard agent startup failed");
                        capenc.shutdown().await;
                        return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                    }
                }
            }
            crate::clipboard::ClipboardBridgeKind::WaylandSession => {
                // The clipboard is an auxiliary channel: a bridge that cannot
                // be proven turns the clipboard off for this attachment and
                // the session goes on (ADR 0014, disabled bulk lane).
                match crate::clipboard::connect_wayland_clipboard(&lease.metadata, negotiation)
                    .await
                {
                    Ok(websocket) => {
                        info!(
                            target: SESSION,
                            event = "clipboard_bridge_ready",
                            backend = "wayland_session",
                            "clipboard bridge connected to the session agent"
                        );
                        clipboard_agent = Some(crate::clipboard::ClipboardBridgeLink::new(
                            websocket,
                            crate::clipboard::ClipboardBridgeKind::WaylandSession,
                        ));
                    }
                    Err(error) => warn!(
                        target: SESSION,
                        event = "clipboard_bridge_unavailable",
                        backend = "wayland_session",
                        %error,
                        "clipboard bridge unavailable; clipboard off for this attachment"
                    ),
                }
            }
        }
    } else if let Err(reason) = clipboard_bridge {
        // Reaches the field log: the hello already told the Deck `disabled`,
        // and this says why.
        info!(
            target: SESSION,
            event = "clipboard_not_eligible",
            reason = reason.token(),
            "clipboard not available for this session"
        );
    }
    let clipboard_bridge_kind = clipboard_bridge.ok();
    let microphone_policy = MicrophonePolicy {
        operator_enabled: cfg.microphone_input_enabled,
        backend_available: microphone_backend_available,
        codecs: arcen_media::audio::MicrophoneCodecAvailability {
            opus: true,
            pcm: true,
        },
    };
    let microphone_generation_result = next_microphone_generation();
    let microphone_randomness_available = microphone_generation_result.is_ok();
    let microphone_generation = match microphone_generation_result {
        Ok(generation) => generation,
        Err(_) => {
            warn!(
                target: AUDIO,
                event = "mic_frame_rejected",
                sid = %session_log_id,
                reason = "generation_unavailable",
                "microphone generation unavailable; disabling attachment input"
            );
            1
        }
    };
    let microphone_policy = MicrophonePolicy {
        backend_available: microphone_policy.backend_available
            && microphone_randomness_available
            && !*shutdown.borrow(),
        ..microphone_policy
    };
    let mut microphone_stream = microphone_policy.resolve(
        client_hello.microphone_output.as_ref(),
        client_hello.microphone_output.is_some(),
        microphone_generation,
        64,
    );
    let mut microphone_agent = if microphone_stream.is_enabled() {
        match (session_agent_binary.clone(), session_lease) {
            (Some(binary), Some(lease)) => match crate::microphone_input::spawn(
                &binary,
                &cfg.pactl_bin,
                &lease.execution,
                microphone_stream,
                &session_log_id,
            )
            .await
            {
                Ok(agent) => Some(agent),
                Err(error) => {
                    warn!(
                        target: AUDIO,
                        event = "mic_linux_helper_failure",
                        sid = %session_log_id,
                        backend = "pulseaudio_pipe_source",
                        reason = "startup_failed",
                        %error,
                        "session-user microphone agent startup failed"
                    );
                    microphone_stream = arcen_media::audio::ResolvedMicrophoneStream::disabled(
                        microphone_generation,
                        arcen_protocol::messages::MicrophoneStreamReason::BackendUnavailable,
                    );
                    None
                }
            },
            _ => {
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
    info!(
        target: AUDIO,
        event = "mic_negotiation",
        sid = %session_log_id,
        platform = "linux",
        enabled = microphone_stream.is_enabled(),
        operator_enabled = cfg.microphone_input_enabled,
        client_capability = client_hello.microphone_output.is_some(),
        backend_available = microphone_backend_available,
        backend = "pulseaudio_pipe_source",
        codec = ?microphone_stream.codec,
        sample_rate_hz = 48_000u32,
        channels = 1u8,
        frame_duration_ms = 20u16,
        generation = microphone_generation,
        reason = ?microphone_stream.reason,
        "microphone negotiation completed"
    );
    let microphone_result = serde_json::to_string(&microphone_stream.result())
        .expect("MicrophoneStreamResultMsg must serialize");
    if !send_critical_control(
        &mut sink,
        Message::Text(microphone_result),
        arcen_protocol::messages::MICROPHONE_STREAM_RESULT,
    )
    .await
    {
        if let Some(agent) = microphone_agent.take() {
            shutdown_microphone_agent(agent).await;
        }
        capenc.shutdown().await;
        return AttachmentEnd::terminal(SessionEndReason::WriterEnded);
    }
    // A headless Wayland desktop chose how its streams report the cursor
    // when it opened; a later attachment is told the truth, not switched.
    let wayland_stream_cursor = session_lease
        .and_then(|lease| lease.metadata.wayland.as_ref())
        .map(|ready| (ready.cursor_mode, ready.runtime_dir.clone()));
    let wayland_cursor_hub = match &wayland_stream_cursor {
        Some((crate::session::wayland::StreamCursorMode::Metadata, runtime_dir))
            if media_plan.cursor_mode == CursorMode::Local =>
        {
            Some(crate::media::wayland_cursor::hub(runtime_dir))
        }
        _ => None,
    };
    let deck_cursor_images = client_hello.cursor_image_v1;
    // A headless Wayland session has no X display: the XFixes watcher would
    // watch whatever X server the configuration names, not this session.
    // Its cursor belongs to the capture provider: a desktop that records
    // its cursor as metadata reports it through capenc to the desktop's
    // cursor hub, which the input lane follows.
    let wayland_session = session_lease.is_some_and(|lease| {
        lease.metadata.wayland.is_some() || lease.metadata.session_type == "wayland"
    });
    // An Xorg desktop's own cursor images come from the XFixes watcher.
    let x11_cursor_watcher = wayland_cursor_hub.is_none()
        && media_plan.cursor_mode == CursorMode::Local
        && !wayland_session
        && cfg!(target_os = "linux");
    // Where the pointer is, for a Deck that draws its cursor at
    // host-reported positions (a USB-bridged tablet moves only the host
    // pointer): an Xorg desktop's watcher reads it; a Wayland metadata
    // stream carries it. A multi-output Wayland desktop's streams are not
    // yet matched to their video monitors, so it does not report positions.
    // Positions are the whole screen's: a Deck shown one output of it draws
    // its own cursor.
    let deck_cursor_positions = client_hello.cursor_position_v1
        && single_picture.is_none()
        && (x11_cursor_watcher
            || (wayland_cursor_hub.is_some() && multi_monitor_committed.is_none()));
    let cursor_result = CursorModeResultMsg {
        requested: cursor_preference,
        active: media_plan.cursor_mode,
        accepted: cursor_preference == media_plan.cursor_mode,
        reason: cursor_authority_reason(
            cursor_preference,
            media_plan.cursor_mode,
            wayland_stream_cursor.as_ref().map(|(mode, _)| *mode),
            media_plan.bit_depth_token() != "8",
        ),
        cursor_images: (wayland_cursor_hub.is_some() || x11_cursor_watcher) && deck_cursor_images,
        cursor_positions: deck_cursor_positions,
        ..CursorModeResultMsg::default()
    };
    info!(
        target: INPUT,
        stream_cursor_mode = wayland_stream_cursor.as_ref().map(|(mode, _)| mode.token()),
        requested = ?cursor_preference,
        active = ?media_plan.cursor_mode,
        reason = cursor_result.reason.as_str(),
        deck_cursor_images,
        cursor_images = cursor_result.cursor_images,
        "cursor authority for this attachment"
    );
    let cursor_result =
        serde_json::to_string(&cursor_result).expect("CursorModeResultMsg must serialize");
    if !send_critical_control(
        &mut sink,
        Message::Text(cursor_result),
        "cursor_mode_result",
    )
    .await
    {
        if let Some(agent) = microphone_agent.take() {
            shutdown_microphone_agent(agent).await;
        }
        capenc.shutdown().await;
        return AttachmentEnd::terminal(SessionEndReason::WriterEnded);
    }
    let client_tablet_capabilities = client_hello.effective_tablet_mode_capabilities();
    // Vendor-neutral and independent of the Deck's own decision: the claimed
    // HID report descriptors are classified here before any virtual device
    // exists, and checked again against the device once it is attached.
    let usb_hard_authorization =
        crate::usb_bridge::authorize_device(client_hello.usb_hard_device.as_ref());
    // The hello's device is a forwarded HID device rather than a tablet
    // (ADR 0030): it takes the forwarding path as device 0, beside Tablet
    // support, and the tablet negotiation below never sees it.
    let hello_forwarded = client_hello
        .usb_hard_device
        .as_ref()
        .filter(|device| crate::usb_bridge::forwarded::is_forwardable(device))
        .cloned();
    #[cfg(feature = "native-tablet")]
    if client_hello.usb_hard_device.is_some() && hello_forwarded.is_none() {
        arcen_observability::usb_forward::admission(
            arcen_usb_bridge::forward_trace::ForwardSide::Pier,
            arcen_usb_bridge::forward_trace::ForwardRoute::Vhci,
            client_hello.usb_hard_device.as_ref(),
            usb_hard_authorization
                .as_ref()
                .map(|_| ())
                .map_err(String::as_str),
        );
    }
    // A seatless (Wayland) session is refused first: the bridged device
    // would reach the machine's physical seat, not the session the Deck sees.
    let usb_hard_session = crate::usb_bridge::session_admission(current_metadata.as_ref());
    let usb_hard_available = client_hello.usb_hard_v1
        && usb_hard_session.is_ok()
        && usb_hard_authorization.is_ok()
        && crate::usb_bridge::runtime_available();
    // A joined console takes Native tablet the host-decoded way instead
    // (`net::joined_pen`): the Pier reads the pen and posts it through the
    // typed pen device built above, once that device is proved to reach the
    // joined desktop's X server alone. The raw bridge stays refused there.
    let joined_pen_offer = match current_metadata.as_ref() {
        Some(metadata)
            if super::joined_pen::applies(
                crate::usb_bridge::session_seat(Some(metadata)),
                client_hello.tablet_mode_requested,
            ) =>
        {
            crate::usb_bridge::forwarded::log_joined_console_tablet(
                Some(metadata),
                client_hello.usb_hard_device.as_ref(),
            );
            Some(
                super::joined_pen::offer(
                    input_controller.as_mut(),
                    metadata,
                    client_hello.usb_hard_device.as_ref(),
                )
                .await,
            )
        }
        _ => None,
    };
    let joined_pen_available = joined_pen_offer
        .as_ref()
        .is_some_and(super::joined_pen::JoinedPenOffer::admitted);
    info!(
        target: NET,
        requested = ?client_hello.tablet_mode_requested,
        client_usb_hard_v1 = client_hello.usb_hard_v1,
        client_usb_hard_vendor_id = client_hello.usb_hard_device.as_ref().map(|device| device.vendor_id),
        client_usb_hard_product_id = client_hello.usb_hard_device.as_ref().map(|device| device.product_id),
        client_usb_hard_descriptors = client_hello.usb_hard_device.as_ref().map_or(0, |device| device.hid_report_descriptors.len()),
        runtime_available = crate::usb_bridge::runtime_available(),
        client_bridge_capability = ?client_tablet_capabilities.usb_tablet_bridge,
        tablet_pressure_levels = usb_hard_authorization.as_ref().ok().and_then(|tablet| tablet.profile.capabilities.pressure_levels()),
        tablet_refusal = usb_hard_authorization.as_ref().err().map(String::as_str),
        session_refusal = usb_hard_session.err().map(|denial| denial.reason()),
        usb_hard_available,
        joined_pen_available,
        joined_pen_refusal = joined_pen_offer.as_ref().and_then(|offer| offer.refusal.as_deref()),
        "Hard USB negotiation inputs"
    );
    let host_tablet_capabilities = TabletModeCapabilitiesMsg {
        local_termination: if pen_available {
            InputCapabilityAvailability::Available
        } else {
            InputCapabilityAvailability::Unavailable
        },
        usb_tablet_bridge: if usb_hard_available || joined_pen_available {
            InputCapabilityAvailability::Available
        } else {
            InputCapabilityAvailability::Unavailable
        },
        disabled_mouse_compat: InputCapabilityAvailability::Available,
    };
    #[allow(unused_mut)]
    let mut tablet_mode_result = resolve_linux_tablet_mode_result(
        client_hello.tablet_mode_requested,
        client_tablet_capabilities,
        host_tablet_capabilities,
    );
    // A Wayland session without a stylus says why, with its evidence, rather
    // than blaming a pen backend that never applied to it.
    if let Some(why) = pen_unavailable {
        if client_hello.tablet_mode_requested == TabletModeMsg::LocalTermination
            && !tablet_mode_result.accepted
            && client_tablet_capabilities.local_termination
                == InputCapabilityAvailability::Available
        {
            tablet_mode_result.reason =
                TabletModeReason::try_from(why.reason().to_owned()).unwrap_or_default();
        }
    }
    // A refused session says why, whatever else is missing: no backend or
    // device can make Hard USB reach a seatless session. A joined console's
    // reason is its host-decoded route's, below.
    if let Err(denial) = usb_hard_session {
        if client_hello.tablet_mode_requested == TabletModeMsg::UsbTabletBridge
            && !tablet_mode_result.accepted
            && joined_pen_offer.is_none()
        {
            tablet_mode_result.reason =
                TabletModeReason::try_from(denial.reason().to_owned()).unwrap_or_default();
        }
    }
    // A host that has not enabled Native tablet, or has no controller,
    // says which, rather than the generic backend sentence.
    if let Some(reason) = usb_hard_host_reason(
        client_hello.tablet_mode_requested,
        tablet_mode_result.accepted,
        usb_hard_session.is_ok(),
        crate::usb_bridge::runtime_unavailable_reason().as_deref(),
    ) {
        tablet_mode_result.reason = reason;
    }
    // When the backend exists but the device is absent or refused, say why
    // rather than blaming a missing backend.
    if let Some(reason) = usb_hard_device_reason(
        &client_hello,
        usb_hard_authorization.as_ref().err().map(String::as_str),
        tablet_mode_result.accepted,
        usb_hard_session.is_ok(),
        crate::usb_bridge::runtime_available(),
    ) {
        tablet_mode_result.reason = reason;
    }
    // The joined console's route: active with what the pen brings, or
    // refused with why; mouse compatibility otherwise.
    let joined_pen_plan = match joined_pen_offer {
        Some(offer) => {
            let (result, plan) = super::joined_pen::settle(
                tablet_mode_result,
                offer,
                input_controller.as_ref().map_or(
                    crate::session::handshake::PenCapabilityTruth::UNAVAILABLE,
                    PierInput::pen_capabilities,
                ),
            );
            tablet_mode_result = result;
            plan
        }
        None => None,
    };
    // Lab (Hard USB). Every attachment gets its own bridge, which ends with
    // the attachment. A native-seat Wayland desktop's bridge is on its own
    // seat, and Mutter adds the tablet through logind. A dedicated Xorg
    // desktop's bridge stays on seat0, tagged for that desktop's X server
    // alone, which hot-adds it on this first connection; every other X
    // server ignores it (ADR 0021). The device never reaches seat0's
    // consoles either way.
    // Lab (Hard USB, X11): yields once the bridged tablet's nodes are
    // verified (`Ok`) or refused (`Err(reason)`, Native tablet then stops).
    #[allow(unused_mut)]
    let mut usb_verdict: Option<mpsc::Receiver<Result<(), String>>> = None;
    // Where the desktop's pointer is, for a Deck that draws its cursor at
    // host positions: a Wayland desktop's lives in its cursor hub; an Xorg
    // desktop's is this attachment's, read by its cursor watcher. A bridged
    // pen feeds the same pointer from its own evdev node (ADR 0023): its
    // position the moment each report arrives, while it is in proximity
    // and the desktop maps the whole tablet. The reader ends with the
    // attachment.
    let desktop_pointer: Option<std::sync::Arc<crate::media::desktop_pointer::DesktopPointer>> =
        if !deck_cursor_positions {
            None
        } else if let Some(hub) = wayland_cursor_hub.as_ref() {
            Some(hub.desktop_pointer())
        } else {
            x11_cursor_watcher.then(|| {
                std::sync::Arc::new(crate::media::desktop_pointer::DesktopPointer::new(
                    arcen_input::tablet_pointer::PenMapping::Unknown,
                ))
            })
        };
    #[cfg(feature = "native-tablet")]
    let mut _usb_pen_position: Option<crate::usb_bridge::tablet_pointer::TabletPointerReader> =
        None;
    #[cfg(feature = "native-tablet")]
    let mut usb_bridge = if tablet_mode_result.accepted
        && tablet_mode_result.active == TabletModeMsg::UsbTabletBridge
        && joined_pen_plan.is_none()
    {
        let tablet = usb_hard_authorization
            .as_ref()
            .expect("accepted Hard USB mode has an authorized tablet");
        let outcome = match (crate::current_pier_exe(), current_metadata.as_ref()) {
            (Some(binary), Some(metadata)) if metadata.native_seat.is_some() => {
                crate::usb_bridge::attach_native_seat(&binary, metadata, tablet)
                    .await
                    .map(|(attachment, port)| (attachment, None, port))
            }
            (Some(binary), Some(metadata)) => {
                crate::usb_bridge::attach_x11_desktop(&binary, metadata, tablet)
                    .await
                    .map(|(attachment, verdict, port)| (attachment, Some(verdict), port))
            }
            (None, _) => Err("Hard USB helper binary is unavailable".to_owned()),
            (_, None) => Err(arcen_usb_bridge::HardUsbSessionDenial::ConsoleSeatSession
                .reason()
                .to_owned()),
        };
        match outcome {
            Ok((attachment, verdict, port)) => {
                usb_verdict = verdict;
                if let Some(pointer) = desktop_pointer.as_ref() {
                    _usb_pen_position = port.report_pen_position(std::sync::Arc::clone(pointer));
                }
                Some(attachment)
            }
            Err(reason) => {
                warn!(target: NET, %reason, "Hard USB refused for this attachment");
                arcen_observability::usb_forward::refused(
                    arcen_usb_bridge::forward_trace::ForwardSide::Pier,
                    Some(tablet.identity),
                    &reason,
                );
                tablet_mode_result = usb_bridge_ended(&tablet_mode_result, &reason);
                None
            }
        }
    } else {
        None
    };
    #[cfg(not(feature = "native-tablet"))]
    let mut usb_bridge: Option<crate::usb_bridge::BridgeAttachment> = None;
    // Hard USB is now settled, including any downgrade the helper spawn above
    // forced. A Hard USB session must present exactly one tablet to the seat:
    // the operator's real device, arriving on the virtual USB controller with
    // the vendor driver behind it. The typed pen device built before this
    // negotiation would otherwise linger as a second, permanently silent
    // tablet, so it is destroyed here — before the bridge attaches the real
    // one, which keeps the two out of each other's way by construction.
    //
    // The host-decoded route keeps the typed pen device: it is the tablet the
    // pen it reads is posted through.
    if tablet_mode_result.accepted
        && tablet_mode_result.active == TabletModeMsg::UsbTabletBridge
        && joined_pen_plan.is_none()
    {
        if let Some(controller) = input_controller.as_mut() {
            if controller.release_tablet_device() {
                info!(
                    target: INPUT,
                    "released the typed virtual tablet device for Hard USB; \
                     the bridged device is the only tablet on this seat"
                );
            }
        }
    }
    // What the Deck is told when its tablet is refused after it connected
    // (its nodes did not verify, or no X11 driver can serve it): Native
    // tablet stops, with the reason, and the session goes on.
    let usb_refused_notice = usb_verdict.as_ref().map(|_| tablet_mode_result.clone());
    // What the Deck is told if Hard USB has to stop mid-session because the
    // bulk lane became unavailable (ADR 0014).
    let usb_stopped_notice = (tablet_mode_result.accepted
        && tablet_mode_result.active == TabletModeMsg::UsbTabletBridge)
        .then(|| {
            serde_json::to_string(&usb_bridge_ended(
                &tablet_mode_result,
                "Hard USB stopped: the bulk stream is unavailable; mouse compatibility remains active",
            ))
            .ok()
        })
        .flatten();
    info!(
        target: NET,
        requested = ?tablet_mode_result.requested,
        active = ?tablet_mode_result.active,
        accepted = tablet_mode_result.accepted,
        reason = tablet_mode_result.reason.as_str(),
        pen_unavailable = ?pen_unavailable,
        native_tablet_route = joined_pen_plan.as_ref().map(|_| "host_decoded"),
        "tablet mode result"
    );
    // The joined console's Native tablet starts with the dispatcher, which
    // owns the bulk lane's USB frames.
    let joined_pen_start = joined_pen_plan.map(|plan| {
        (
            plan,
            tablet_mode_result.clone(),
            joined_input_plan
                .as_ref()
                .map(super::joined_input::JoinedInputPlan::gate),
        )
    });
    // What the Deck was told, for a joined console whose pen is withdrawn
    // later (`net::joined_input`).
    let tablet_mode_settled = tablet_mode_result.clone();
    let tablet_mode_result =
        serde_json::to_string(&tablet_mode_result).expect("TabletModeResultMsg must serialize");
    if !send_critical_control(
        &mut sink,
        Message::Text(tablet_mode_result),
        arcen_protocol::messages::TABLET_MODE_RESULT,
    )
    .await
    {
        if let Some(agent) = microphone_agent.take() {
            shutdown_microphone_agent(agent).await;
        }
        capenc.shutdown().await;
        return AttachmentEnd::terminal(SessionEndReason::WriterEnded);
    }

    // Cursor streaming: only active in Local cursor mode. An Xorg desktop's
    // watcher runs in a dedicated OS thread and reports the X cursor's image
    // and name whenever it changes; the input lane sends a Deck that
    // declared `cursor_image_v1` the image, and any other Deck its named
    // shape (`cursor_shape`), as before.
    let cursor_feed = if let Some(hub) = wayland_cursor_hub.as_ref() {
        Some(lane_workers::CursorFeed::Images {
            facts: hub.subscribe(),
            deck_draws_images: deck_cursor_images,
            pointer: desktop_pointer
                .as_ref()
                .map(|pointer| lane_workers::PointerFeed {
                    samples: pointer.subscribe(),
                    outputs: None,
                }),
        })
    } else if x11_cursor_watcher {
        #[cfg(target_os = "linux")]
        {
            let (display, xauthority) = x11_cursor_display(
                session_lease.map(|lease| {
                    (
                        lease.metadata.display.as_str(),
                        lease.execution.environment.get("XAUTHORITY"),
                    )
                }),
                // Without a session this is the display being captured (`--display`)
                // and its own authority file, the same pair capture and input use.
                (cfg.display.as_str(), cfg.xauthority.as_deref()),
            );
            let samples = desktop_pointer.as_ref().map(|pointer| pointer.subscribe());
            crate::cursor_watcher::spawn(display, xauthority, desktop_pointer.clone()).map(
                |watcher| lane_workers::CursorFeed::Images {
                    facts: watcher.facts,
                    deck_draws_images: deck_cursor_images,
                    pointer: samples.map(|samples| lane_workers::PointerFeed {
                        samples,
                        outputs: multi_monitor_committed.map(|(plan, _)| x11_pointer_layout(plan)),
                    }),
                },
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    } else {
        if wayland_session && media_plan.cursor_mode == CursorMode::Local {
            info!(
                target: INPUT,
                "Wayland session without cursor metadata: cursor shapes are not streamed"
            );
        }
        None
    };

    let mut all_monitor_bitrates: Vec<BitrateRequester> = Vec::new();
    let idr = match &capenc {
        CapencHandle::Single(session) => session.idr(),
        CapencHandle::Multi(_) => primary_idr
            .clone()
            .expect("multi-monitor primary idr captured at spawn"),
    };
    // Where input was applied, for the canvas's input priority (ADR 0028).
    let canvas_input = match &capenc {
        CapencHandle::Single(session) => {
            lane_workers::CanvasInputForward::new(session.canvas_plan(), idr.clone())
        }
        CapencHandle::Multi(_) => None,
    };
    let bitrate = match &capenc {
        CapencHandle::Single(session) => session.bitrate(),
        CapencHandle::Multi(_) => primary_bitrate
            .clone()
            .expect("multi-monitor primary bitrate captured at spawn"),
    };
    all_monitor_bitrates.insert(0, bitrate.clone());
    if attachment_requires_fresh_idr(force_fresh_idr) {
        idr.request();
        // IDR barrier: every applied monitor's first frame must be a
        // keyframe, not just the primary's — a mid-attachment client sees a
        // fully decodable picture on every monitor from the first delivered
        // frame.
        for source in &multi_monitor_secondary_sources {
            source.idr.request();
        }
    }
    let frames_rx = match &mut capenc {
        CapencHandle::Single(session) => session
            .take_frames()
            .expect("capenc frames receiver available exactly once"),
        CapencHandle::Multi(_) => primary_frames_rx
            .take()
            .expect("multi-monitor primary frames receiver captured at spawn"),
    };
    let audio_queue = Arc::new(AudioQueue::new());
    let audio_binary = if cfg.audio_enabled {
        cfg.resolve_audiocap_binary()
    } else {
        None
    };
    if cfg.audio_enabled && audio_binary.is_none() {
        warn!(target: AUDIO, "native audiocap binary not found; continuing without audio");
    }
    let session_audio = session_lease.and_then(|lease| lease.metadata.audio.clone());
    let audio_config = audio_binary.map(|binary| AudioConfig {
        binary,
        source: session_audio
            .as_ref()
            .and_then(|audio| audio.capture_source.clone()),
        execution: if cfg.audio_user_mode == AudioUserMode::Session {
            user_execution.clone()
        } else {
            None
        },
        session_log_id: session_log_id.clone(),
    });
    let audio_policy = AudioPolicy::configured(audio_config.is_some(), cfg.audio_compressed);
    let mut initial_audio_stream = audio_policy.resolve(
        client_hello.audio_output.as_ref(),
        initial_quality.enable_audio,
    );
    let mut audio_fallback_reason = None;
    let audio_encoder = match AudioFrameEncoder::new(initial_audio_stream) {
        Ok(encoder) => encoder,
        Err(_) if initial_audio_stream.codec == Some(AudioCodec::Opus) => {
            audio_fallback_reason = Some("opus_encoder_unavailable");
            let fallback_policy = audio_policy.without_opus();
            initial_audio_stream = fallback_policy.resolve(
                client_hello.audio_output.as_ref(),
                initial_quality.enable_audio,
            );
            AudioFrameEncoder::new(initial_audio_stream).unwrap_or_else(|_| {
                initial_audio_stream = ResolvedAudioStream::disabled(
                    initial_audio_stream.mode,
                    arcen_protocol::messages::AudioStreamReason::CodecUnavailable,
                );
                AudioFrameEncoder::new(initial_audio_stream)
                    .expect("disabled audio encoder is infallible")
            })
        }
        Err(_) => {
            initial_audio_stream = ResolvedAudioStream::disabled(
                initial_audio_stream.mode,
                arcen_protocol::messages::AudioStreamReason::CodecUnavailable,
            );
            AudioFrameEncoder::new(initial_audio_stream)
                .expect("disabled audio encoder is infallible")
        }
    };
    if let Some(reason) = audio_fallback_reason {
        warn!(
            target: AUDIO,
            event = "audio_output_codec_unavailable",
            sid = %session_log_id,
            requested_codec = "opus",
            fallback_codec = ?initial_audio_stream.codec,
            fallback_enabled = initial_audio_stream.is_enabled(),
            configured_compressed = cfg.audio_compressed,
            reason,
            "configured audio output codec is unavailable"
        );
    }
    info!(
        target: AUDIO,
        event = "audio_output_negotiated",
        sid = %session_log_id,
        enabled = initial_audio_stream.is_enabled(),
        codec = ?initial_audio_stream.codec,
        bitrate = ?initial_audio_stream.bitrate,
        configured_compressed = cfg.audio_compressed,
        requested_bitrate_kbps = initial_quality.audio_bitrate_kbps,
        sample_rate_hz = 48_000u32,
        channels = 2u8,
        packet_duration_ms = 20u16,
        capture_backend = "pulseaudio_monitor",
        reason = ?initial_audio_stream.reason,
        "audio output negotiation completed"
    );
    if let Some(result) = initial_audio_stream.result() {
        let result = serde_json::to_string(&result).expect("AudioStreamResultMsg must serialize");
        if !send_critical_control(
            &mut sink,
            Message::Text(result),
            arcen_protocol::messages::AUDIO_STREAM_RESULT,
        )
        .await
        {
            if let Some(agent) = microphone_agent.take() {
                shutdown_microphone_agent(agent).await;
            }
            capenc.shutdown().await;
            return AttachmentEnd::terminal(SessionEndReason::WriterEnded);
        }
    }
    let (audio_failure_tx, mut audio_failure_rx) = mpsc::channel(1);
    let audio_encoder = Arc::new(Mutex::new(audio_encoder));
    let mut audio_session = if initial_audio_stream.is_enabled() {
        match audiocap::spawn(
            audio_config
                .clone()
                .expect("enabled audio stream requires capture configuration"),
            Arc::clone(&audio_queue),
            Arc::clone(&audio_encoder),
            audio_failure_tx.clone(),
        ) {
            Ok(session) => {
                info!(
                    target: AUDIO,
                    event = "audio_output_capture_started",
                    sid = %session_log_id,
                    capture_backend = "pulseaudio_monitor",
                    codec = ?initial_audio_stream.codec,
                    fallback_reason = audio_fallback_reason.unwrap_or("none"),
                    "audio output capture started"
                );
                Some(session)
            }
            Err(error) => {
                warn!(target: AUDIO, %error, "native audiocap spawn failed; continuing without audio");
                initial_audio_stream = ResolvedAudioStream::disabled(
                    initial_audio_stream.mode,
                    arcen_protocol::messages::AudioStreamReason::CaptureUnavailable,
                );
                audio_encoder
                    .lock()
                    .expect("audio encoder poisoned")
                    .reconfigure(initial_audio_stream)
                    .expect("disabling audio is infallible");
                if let Some(result) = initial_audio_stream.result() {
                    let result = serde_json::to_string(&result)
                        .expect("AudioStreamResultMsg must serialize");
                    let _ = send_critical_control(
                        &mut sink,
                        Message::Text(result),
                        arcen_protocol::messages::AUDIO_STREAM_RESULT,
                    )
                    .await;
                }
                None
            }
        }
    } else {
        None
    };
    let audio_stats = Arc::new(RwLock::new(
        audio_session.as_ref().map(|session| session.stats()),
    ));
    let audio_control = AudioControl::new(
        cfg.audio_enabled,
        cfg.audio_compressed,
        audio_config.is_some(),
        client_hello.audio_output.clone(),
        initial_audio_stream,
    );
    let audio_runtime = Arc::new(tokio::sync::Mutex::new(audio_session.take()));

    let active_served_pipeline = served_pipeline_from_admission(admitted_epoch, || {
        served_stream_pipeline_for_backend(
            &cfg,
            &media_plan,
            active_motion_priority,
            active_aggregate_backend,
        )
    });
    let effective_qp_map = active_capenc_config.qp_map;
    if let Some(served_policy) = cfg
        .qp_map_config
        .as_ref()
        .and_then(|config| config.effective_token(active_served_pipeline.token()).ok())
        .and_then(arcen_media::video::QpMapPolicy::from_token)
    {
        if served_policy != effective_qp_map {
            tracing::info!(
                target: SESSION,
                pipeline = active_served_pipeline.token(),
                configured_qp_map = served_policy.token(),
                running_qp_map = effective_qp_map.token(),
                "served pipeline changed after capenc launch; keeping the running QP map policy until the next encoder restart"
            );
        }
    }
    tracing::info!(
        target: SESSION,
        pipeline = active_served_pipeline.token(),
        qp_map = effective_qp_map.token(),
        "effective QP map policy"
    );

    // Media, display, input, and audio setup have all completed and
    // `server_hello` was delivered: the stream is now truly active.
    emit_session_stream_start(
        emitter,
        session_log_id.clone(),
        &media_plan,
        active_aggregate_backend,
        ServedStreamLabels {
            pipeline: Some(active_served_pipeline.clone()),
            // The dedicated Xorg display is driven through NV-CONTROL; a
            // headless Wayland session's output belongs to its compositor.
            display_backend: if session_lease.is_some_and(|lease| lease.metadata.wayland.is_some())
            {
                "wayland"
            } else {
                "nvctrl"
            },
            frame_rate: Some(cfg.served_frame_rate(media_plan.fps)),
        },
        session_user.as_deref(),
        Some(remote_host),
    );
    {
        let key = lifecycle_key(session_lease, &session_log_id);
        let evidence = arcen_session::host_lifecycle::NativeReadinessEvidence {
            // PAM opened this desktop for the user, or the operator runs the
            // Pier without authentication and serves its own display.
            session_identity: session_lease.is_some() || cfg.auth_mode != AuthMode::Pam,
            // capenc's READY resolved a real output geometry.
            outputs_verified: media_plan.width > 0 && media_plan.height > 0,
            // `media_plan` exists only once capenc announced READY.
            media_verified: media_plan.fps > 0,
            // Input setup completed above, before `server_hello`.
            input_verified: true,
        };
        log_lifecycle(
            &key,
            "stream_started",
            LIFECYCLES.stream_started(&key, evidence),
        );
    }
    emit_color_plan_resolved(
        emitter,
        session_log_id.clone(),
        &initial_quality,
        &media_plan,
        session_user.as_deref(),
        Some(remote_host),
    );
    info!(
        target: MEDIA,
        event = "media_plan_resolved",
        sid = %session_log_id,
        requested_codec = %initial_quality.codec,
        requested_fps = initial_quality.max_fps,
        requested_bandwidth_mbps = initial_quality.max_bandwidth_mbps,
        resolved_codec = media_plan.codec_token(),
        resolved_encoder_backend = aggregate_encoder_backend_label(&media_plan, active_aggregate_backend),
        resolved_width = media_plan.width,
        resolved_height = media_plan.height,
        resolved_fps = media_plan.fps,
        ready = true,
        idr_requested = attachment_requires_fresh_idr(force_fresh_idr),
        "media plan active"
    );
    let session_started_at = Instant::now();

    // Host-side health assessment for this session: hysteresis over shared,
    // pure `arcen_telemetry::{assess_health, HealthTracker}`, fed by the
    // dispatcher's `HEALTH_PING.client_telemetry` and the health beat's host
    // counters below. Seeded from the shared, SIGHUP-reloadable cell rather
    // than `cfg`'s startup snapshot, so a session started before a reload
    // still begins with the latest validated thresholds.
    let session_health = Arc::new(Mutex::new(
        arcen_observability::session_health::SessionHealth::new_with_fps_warmup(
            qos_targets
                .read()
                .map(|targets| *targets)
                .unwrap_or(cfg.logging.qos_targets),
        ),
    ));

    // One-time bounded network-path probe (sysfs/procfs; no packet capture,
    // no SSID/RSSI disclosure). Absent entirely when no usable interface is
    // found, rather than reporting fabricated facts. The result seeds the
    // health tick's own off-hot-path re-probe below so a later
    // change/loss/restoration is diffed against the path actually active at
    // session start, not a stale default.
    let initial_network = crate::netinfo::snapshot(remote_host, remote_scope_id);
    if let Some(network) = &initial_network {
        let context = emitter.session_context(
            session_log_id.clone(),
            session_user.clone(),
            Some(remote_host.to_string()),
            None,
        );
        crate::emit_lifecycle_event_with_context(
            emitter,
            LifecycleEventKind::NetworkPathActive,
            context,
            crate::netinfo::lifecycle_fields(network),
        );
    }

    // 4. Backpressure queue + control channel (health_pong / Pong).
    let queue = Arc::new(FrameQueue::new(idr.clone()));
    queue.apply_backlog_budget(media_plan.fps);
    // Every applied monitor's own `IdrRequester`: just the primary's for a
    // legacy single-monitor session (unchanged behavior), or primary +
    // every secondary's for a committed multi-monitor plan (populated
    // below, alongside `mux_queues`, before `multi_monitor_secondary_sources`
    // is consumed). A client-triggered `request_full_frame` — or any other
    // whole-session recovery/discontinuity trigger — requests a fresh IDR
    // from every one of these exactly once, not only the primary's.
    let mut all_monitor_idrs: Vec<IdrRequester> = vec![idr.clone()];
    let clipboard_queue = ClipboardWriterQueue::new();
    if clipboard_agent.is_none() {
        clipboard_queue.close();
    }
    let (ctrl_tx, ctrl_rx) = ControlSender::channel(CONTROL_CHANNEL_CAPACITY);
    if let Some(message) =
        served_downgrade_message(&cfg, &active_served_pipeline, active_aggregate_backend)
    {
        match serde_json::to_string(&message) {
            Ok(text) => {
                if !ctrl_tx
                    .send_required(Message::Text(text), "served_pipeline")
                    .await
                {
                    warn!(target: MEDIA, reason = message.reason.as_deref().unwrap_or_default(), "the Deck could not be told why its preset was served as another");
                }
            }
            Err(error) => warn!(target: MEDIA, %error, "served_pipeline could not be encoded"),
        }
    }

    // Carrier A tags every wire frame with its owning session monitor id;
    // the plan's primary monitor id (or the legacy `0` for a single-monitor
    // session) — never the plan-roster position — is what
    // `media::build_video_frame` stamps into `VideoHeader.monitor_id`.
    let primary_monitor_id = multi_monitor_committed
        .map(|(plan, _carrier)| plan.primary().session_monitor_id.get())
        .unwrap_or(0);
    let region_topology_generation = multi_monitor_committed
        .map(|(plan, _carrier)| plan.generation.get())
        .unwrap_or(0);

    // Mid-session resize requests flow dispatcher → supervisor through a
    // watch channel: latest-wins coalescing, no queue growth during storms.
    let (resize_tx, mut resize_rx) = tokio::sync::watch::channel::<Option<ResizeRequest>>(None);

    let video_writes = Arc::new(arcen_media::video::VideoWriteMeter::default());

    // 3b. Sender: owns the sink; drains the queue + forwards control messages.
    //
    // Carrier A (multi-monitor): every other applied monitor gets its own
    // queue here, muxed together with the primary's queue — the mux is
    // fully built, with every monitor's queue in it, before *any* pump
    // (primary's or any secondary's) is spawned. Every pump, once spawned,
    // gets the resulting `Arc<MonitorMux>` passed in directly as its own
    // `on_ended` hook (see `spawn_frame_pump`): the instant that pump's
    // frame channel ends (pipeline crash or normal end), it calls
    // `MonitorMux::close_and_clear_all` from inside its own task body,
    // before its `JoinHandle` can resolve for any consumer — atomically
    // closing *and clearing any buffered frames from* every monitor's
    // queue, not only the one that ended, no matter which monitor's pump
    // is the one that ends first. That is what actually guarantees no
    // stale, already-buffered frame from a still-nominally-open sibling
    // queue can leak out of `MonitorMux::dequeue` afterward; see that
    // method's doc comment for the ordering hazard a plain single-queue
    // `FrameQueue::close` cannot close on its own. There is deliberately no
    // detached "watcher" task for any monitor any more — every pump's own
    // task body is the sole place that ever calls `close_and_clear_all` for
    // it, so the guarantee is identical and inline for all of them. Note
    // this is strictly a superset of the single-monitor legacy guarantee:
    // that path's only pump also gets `on_ended: None` unchanged (no mux
    // exists to tear down). `mux_handle` below keeps the same mux reachable
    // from the post-`select!`-loop teardown code too, so a
    // sender/dispatcher/owner-command/shutdown-triggered end (i.e. nothing
    // to do with any one pump) still tears every monitor down the same way.
    let mut mux_handle: Option<Arc<MonitorMux>> = None;
    // Only used for a committed multi-monitor plan: every secondary's
    // pump-spawn inputs, held here until the mux exists so no secondary
    // pump is ever spawned before it.
    struct PendingSecondaryPump {
        plan: ResolvedMediaPlan,
        frames: mpsc::Receiver<crate::media::annexb::AccessUnit>,
        queue: Arc<FrameQueue>,
        monitor_id: u16,
        topology_generation: u64,
        stream_epoch: u64,
    }
    // Every monitor's queue, primary first: the rate controller samples the
    // whole session, because its target is applied to every pipeline.
    let mut rate_queues: Vec<Arc<FrameQueue>> = vec![queue.clone()];
    // Each monitor's queue by its id, for its own line in health_stats.
    let mut monitor_queues: Vec<(SessionMonitorId, Arc<FrameQueue>)> = Vec::new();
    let video_source = match multi_monitor_committed {
        None => VideoSource::Single(queue.clone()),
        Some((plan, _carrier)) => {
            let mut mux_queues: Vec<(SessionMonitorId, Arc<FrameQueue>)> =
                vec![(plan.primary().session_monitor_id, queue.clone())];
            let mut pending_secondaries: Vec<PendingSecondaryPump> = Vec::new();
            for source in multi_monitor_secondary_sources {
                all_monitor_idrs.push(source.idr.clone());
                all_monitor_bitrates.push(source.bitrate.clone());
                let secondary_queue = Arc::new(FrameQueue::new(source.idr));
                secondary_queue.apply_backlog_budget(source.plan.fps);
                rate_queues.push(secondary_queue.clone());
                mux_queues.push((source.session_monitor_id, secondary_queue.clone()));
                pending_secondaries.push(PendingSecondaryPump {
                    plan: source.plan,
                    frames: source.frames,
                    queue: secondary_queue,
                    monitor_id: source.session_monitor_id.get(),
                    topology_generation: plan.generation.get(),
                    stream_epoch: plan.generation.get(),
                });
            }
            monitor_queues.clone_from(&mux_queues);
            match MonitorMux::new(mux_queues) {
                Ok(mux) => {
                    let mux = Arc::new(mux);
                    for pending in pending_secondaries {
                        // Fire-and-forget: this pump's own task body (via
                        // `on_ended`) is now the only thing responsible for
                        // tearing the mux down when it ends, so nothing
                        // outside needs to hold or await its `JoinHandle` —
                        // dropping it here does not cancel or detach the
                        // spawned task; it keeps running to completion
                        // exactly as it always did.
                        spawn_frame_pump(
                            pending.plan,
                            pending.frames,
                            pending.queue,
                            None,
                            pending.monitor_id,
                            pending.topology_generation,
                            pending.stream_epoch,
                            Some(Arc::clone(&mux)),
                        );
                    }
                    mux_handle = Some(Arc::clone(&mux));
                    VideoSource::Muxed(mux)
                }
                Err(error) => {
                    warn!(
                        target: MEDIA,
                        %error,
                        "multi-monitor mux construction failed — closing connection"
                    );
                    capenc.shutdown().await;
                    return AttachmentEnd::terminal(SessionEndReason::MediaEnded);
                }
            }
        }
    };

    // 3a. Frame pump: capenc AUs → wire frames → queue. Respawned together
    // with capenc on a mid-session stream resize (single-monitor only;
    // structurally inert for multi-monitor — see `resize_supported` above).
    //
    // Spawned only now, after `mux_handle` above is known: a committed
    // multi-monitor plan's primary pump gets `mux_handle.clone()` as its
    // `on_ended` hook, so it gets *exactly the same* immediate,
    // inline-in-its-own-task-body atomic-teardown guarantee every secondary
    // pump above now gets too — the instant *this* (root) monitor's
    // pipeline ends, not only once the outer `select!` loop below happens
    // to notice `pump` completed and falls through to the shared post-loop
    // teardown code. That hook runs from inside this pump's own completing
    // task body (see `spawn_frame_pump`): the `JoinHandle` this function
    // returns cannot resolve `Ready` for any consumer (the video lane writer
    // included) until that call has already finished running, since it is
    // sequenced before this same task's return.
    let mut pump = spawn_frame_pump(
        media_plan,
        frames_rx,
        queue.clone(),
        None,
        primary_monitor_id,
        region_topology_generation,
        region_topology_generation,
        mux_handle.clone(),
    );
    let sender_audio = audio_queue.clone();
    let sender_clipboard = Arc::clone(&clipboard_queue);
    let sender_audio_control = audio_control.clone();
    let audio_metrics = audio_control.clone();
    let loss_clock = refresh
        .as_ref()
        .map(|refresh| Arc::clone(&refresh.session_registry));
    let write_timeout = refresh
        .as_ref()
        .map(|refresh| resumable_write_timeout(refresh.window_secs))
        .unwrap_or(WS_SEND_TIMEOUT);
    // 3b. Lane writers: video, audio, control and bulk each own a task and a
    // lane (ADR 0014); none awaits another role's lane.
    let input_slot =
        arcen_transport::quic::LaneSenderSlot::new(arcen_protocol::lanes::LaneRole::InputCursor);
    let bulk_slot =
        arcen_transport::quic::LaneSenderSlot::new(arcen_protocol::lanes::LaneRole::BulkAux);
    // Exact still image's lane budget (ADR 0016 R6): the refine writer
    // counts and waits on it, the rate task below sets it from the link.
    let refine_meter = Arc::new(arcen_transport::RefineLaneMeter::default());
    let mut sender = lane_workers::spawn_lane_writers(lane_workers::LaneWriters {
        lanes: lanes.clone(),
        control_sink: sink,
        control: ctrl_rx,
        refresh,
        write_timeout,
        video: video_source,
        video_writes: Arc::clone(&video_writes),
        idrs: all_monitor_idrs.clone(),
        audio: sender_audio,
        audio_control: sender_audio_control,
        audio_failure: audio_failure_tx.clone(),
        clipboard: sender_clipboard,
        clipboard_notices: ctrl_tx.clone(),
        input_slot: input_slot.clone(),
        bulk_slot: bulk_slot.clone(),
        refine: refine_plan.is_on().then(|| lane_workers::RefineLane {
            records: refine_lane_rx,
            control: idr.clone(),
            meter: Arc::clone(&refine_meter),
            video: Arc::clone(&queue),
        }),
    });
    let microphone_state = Arc::new(Mutex::new(lane_workers::MicrophoneIngressState::new(
        microphone_agent
            .as_ref()
            .map(crate::microphone_input::MicrophoneAgent::frame_sender),
        microphone_stream
            .codec
            .map(|codec| MicrophoneIngressValidator::new(codec, microphone_generation)),
    )));
    let mut microphone_events = microphone_agent
        .as_ref()
        .map(crate::microphone_input::MicrophoneAgent::events);
    let microphone_transport_started_at = Instant::now();
    let microphone_transport_stats = Arc::new(Mutex::new(MicrophoneStatsTracker::default()));
    let microphone_transport_summary_reported = Arc::new(AtomicBool::new(false));
    let microphone_transport_telemetry =
        spawn_linux_transport_telemetry(session_log_id.clone(), microphone_generation);
    // Text results and the session's layout go to a Deck that advertised
    // committed text, on its input lane.
    let text_notices = if supports_text_commit_v1(client_hello.input_capabilities) {
        input_controller
            .as_mut()
            .and_then(PierInput::take_text_notices)
    } else {
        None
    };
    let input_controller = Arc::new(Mutex::new(input_controller));
    // A joined console's devices stay admitted only while they are proved
    // to reach its desktop alone; the watch ends with the attachment.
    let mut joined_input_watch = joined_input_plan
        .map(|plan| super::joined_input::watch(plan, Arc::clone(&input_controller)));

    // 3c. Lane readers for the lanes the Deck opens: input/cursor (injection
    // and the host cursor shape), microphone, and bulk (forwarded to the
    // dispatcher, which owns clipboard and USB state).
    let (bulk_tx, bulk_rx) = mpsc::channel::<Message>(BULK_FORWARD_CAPACITY);
    let (bulk_unavailable_tx, bulk_unavailable_rx) = mpsc::channel::<()>(4);
    let (usb_out_tx, usb_out_rx) =
        mpsc::channel::<arcen_protocol::lanes::SessionRecord>(lane_workers::USB_BULK_BACKLOG);
    // A Deck that speaks the per-device records hears the hello tablet's
    // generation ahead of its first URB (ADR 0030).
    let hello_device_record = client_hello
        .usb_hard_devices_v1()
        .then(|| client_hello.usb_hard_device.clone())
        .flatten();
    if let (Some(bridge), Some(device)) = (usb_bridge.as_ref(), hello_device_record.as_ref()) {
        if let Some(generation) = std::num::NonZeroU64::new(bridge.generation().get()) {
            let record = arcen_protocol::messages::UsbDeviceResultMsg::attached(
                arcen_protocol::messages::HELLO_USB_DEVICE,
                device,
                generation,
            );
            if let Ok(text) = serde_json::to_string(&record) {
                let _ = usb_out_tx.try_send(arcen_protocol::lanes::SessionRecord::Text(text));
            }
        }
    }
    let disp_device_forwarding = super::usb_devices::DeviceForwarding::new(
        current_metadata.clone(),
        client_hello.usb_hard_devices_v1(),
        client_hello.usb_hid_forward_v1(),
        usize::from(usb_bridge.is_some() || joined_pen_start.is_some()),
    );
    let lane_readers = [
        tokio::spawn(
            lane_workers::input_lane_worker(
                lanes.clone(),
                Arc::clone(&input_controller),
                cursor_feed,
                text_notices,
                input_slot,
                canvas_input,
            )
            .instrument(tracing::Span::current()),
        ),
        tokio::spawn(
            lane_workers::microphone_lane_worker(
                lanes.clone(),
                Arc::clone(&microphone_state),
                Arc::clone(&microphone_transport_stats),
                ctrl_tx.clone(),
                microphone_generation,
                session_log_id.clone(),
            )
            .instrument(tracing::Span::current()),
        ),
        tokio::spawn(
            lane_workers::bulk_lane_reader(
                lanes.clone(),
                bulk_slot.clone(),
                bulk_tx,
                bulk_unavailable_tx.clone(),
            )
            .instrument(tracing::Span::current()),
        ),
        tokio::spawn(
            lane_workers::usb_bulk_writer(
                usb_out_rx,
                bulk_slot.clone(),
                CRITICAL_CONTROL_TIMEOUT,
                bulk_unavailable_tx,
            )
            .instrument(tracing::Span::current()),
        ),
    ];

    // 3d. Dispatcher: inbound control (and forwarded bulk) messages.
    //
    // Carrier A: `all_monitor_idrs` holds every applied monitor's own
    // `IdrRequester` (primary + every secondary); a legacy single-monitor
    // session's copy holds just the one, so `request_full_frame` behaves
    // exactly as before for it. See `handle_control_json`'s
    // `REQUEST_FULL_FRAME` arm for the fanout.
    let disp_idrs = all_monitor_idrs;
    let disp_ctrl = ctrl_tx.clone();
    let disp_plan = media_plan;
    let disp_session_health = Arc::clone(&session_health);
    let disp_session_log_id = session_log_id.clone();
    let disp_timezone = authoritative_timezone;
    let disp_started_at = session_started_at;
    let disp_clipboard = clipboard_agent;
    let disp_clipboard_stopper = clipboard_process
        .as_ref()
        .map(crate::clipboard::ClipboardAgentProcess::stopper);
    let disp_joined_console = session_lease.is_some_and(|lease| lease.metadata.console);
    let disp_clipboard_queue = Arc::clone(&clipboard_queue);
    let disp_audio_control = audio_control;
    let disp_audio_encoder = Arc::clone(&audio_encoder);
    let disp_audio_queue = Arc::clone(&audio_queue);
    let disp_audio_config = audio_config;
    let disp_audio_runtime = Arc::clone(&audio_runtime);
    let disp_audio_stats = Arc::clone(&audio_stats);
    let disp_audio_failure_tx = audio_failure_tx;
    let disp_microphone_state = Arc::clone(&microphone_state);
    let disp_resize_tx = resize_tx;
    let disp_microphone_stats = Arc::clone(&microphone_transport_stats);
    let disp_microphone_summary_reported = Arc::clone(&microphone_transport_summary_reported);
    let disp_microphone_telemetry = microphone_transport_telemetry.clone();
    let disp_usb_bridge = usb_bridge.take();
    let disp_joined_pen = joined_pen_start;
    let disp_hello_device_record = hello_device_record;
    let disp_hello_forwarded = hello_forwarded;
    let disp_input = Arc::clone(&input_controller);
    let disp_usb_verdict = usb_verdict.take();
    // SEC-raw-hid. Mutual, explicit negotiation for the quarantined
    // experimental raw-HID passthrough: this host must have its own runtime
    // opt-in AND the connecting client must have explicitly asserted the
    // capability in ClientHello. An old/unknown client (field absent, so
    // `false`) or a host without its own opt-in never activates this,
    // regardless of what the other side claims. A uhid device reaches the
    // machine's seat exactly as a bridged USB device does, so a seatless
    // (Wayland) session never activates it either.
    #[cfg(all(target_os = "linux", feature = "experimental-raw-hid"))]
    let disp_raw_hid_permitted = client_hello.experimental_raw_hid
        && crate::input::experimental_raw_hid_runtime_enabled()
        && usb_hard_session.is_ok();
    let dispatcher_span = tracing::Span::current();
    let mut dispatcher = tokio::spawn(
        async move {
            let mut last_display_update_seq: u64 = 0;
            let mut full_frame_requests =
                arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_IDR_GUARD);
            let mut input_sequence = InputSequenceTracker::default();
            let mut full_frame_tick = tokio::time::interval(Duration::from_millis(50));
            full_frame_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut clipboard_agent = disp_clipboard;
            let mut deck_reassembler = clipboard_negotiation
                .and_then(|negotiation| {
                    arcen_protocol::clipboard::ClipboardReassembler::new(
                        negotiation.policy().max_bytes,
                    )
                    .ok()
                });
            let mut agent_reassembler = clipboard_negotiation
                .and_then(|negotiation| {
                    arcen_protocol::clipboard::ClipboardReassembler::new(
                        negotiation.policy().max_bytes,
                    )
                    .ok()
                });
            // One desktop copy can reach the Pier twice, from either bridge.
            let mut host_copy_repeats = arcen_media::clipboard::RepeatedCopyFilter::new();
            let mut clipboard_expiry = tokio::time::interval(Duration::from_secs(1));
            let mut microphone_stats_tick = tokio::time::interval(MICROPHONE_STATS_INTERVAL);
            clipboard_expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            microphone_stats_tick
                .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            microphone_stats_tick.tick().await;
            let mut bulk_rx = Some(bulk_rx);
            // Experimental raw-HID passthrough (quarantined): virtual devices
            // keyed by the client-assigned device_id. Only compiled in with
            // `experimental-raw-hid`; still requires `disp_raw_hid_permitted`
            // at runtime before anything is admitted. Not USB bridging.
            #[cfg(all(target_os = "linux", feature = "experimental-raw-hid"))]
            let mut hid_devices: std::collections::HashMap<u8, crate::input::UhidDevice> =
                std::collections::HashMap::new();
            // Vendor-neutral admission: only interfaces whose report
            // descriptor classifies as a pen tablet become uhid devices.
            #[cfg(all(target_os = "linux", feature = "experimental-raw-hid"))]
            let mut hid_admission =
                arcen_usb_bridge::RawHidAdmission::new(MAX_EXPERIMENTAL_RAW_HID_DEVICES);
            let mut usb_bridge = disp_usb_bridge;
            let mut usb_verdict = disp_usb_verdict;
            let mut bulk_unavailable_rx = bulk_unavailable_rx;
            let usb_out = usb_out_tx;
            // Native tablet on a joined console (`net::joined_pen`): the pen
            // read here, posted through the session's typed pen device.
            let mut joined_pen: Option<super::joined_pen::JoinedNativePen> = None;
            let mut joined_pen_poll =
                tokio::time::interval(arcen_input::bridged_pen::BRIDGED_PEN_POLL);
            joined_pen_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut joined_pen_recheck = tokio::time::interval(super::joined_pen::RECHECK);
            joined_pen_recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            joined_pen_recheck.tick().await;
            let mut joined_pen_failed = false;
            let mut joined_pen_check: Option<super::joined_pen::RecheckTask> = None;
            let mut device_forwarding = disp_device_forwarding;
            if let Some((plan, result, gate)) = disp_joined_pen {
                let (mut pen, output) = super::joined_pen::JoinedNativePen::start(plan, &result);
                if let Some(gate) = gate {
                    pen.follow_gate(gate);
                }
                if let (Some(device), Some(generation)) = (
                    disp_hello_device_record.as_ref(),
                    std::num::NonZeroU64::new(pen.generation().get()),
                ) {
                    let record = arcen_protocol::messages::UsbDeviceResultMsg::attached(
                        arcen_protocol::messages::HELLO_USB_DEVICE,
                        device,
                        generation,
                    );
                    if let Ok(text) = serde_json::to_string(&record) {
                        let _ = usb_out
                            .send(arcen_protocol::lanes::SessionRecord::Text(text))
                            .await;
                    }
                }
                joined_pen = Some(pen);
                joined_pen_failed =
                    deliver_joined_pen(output, &usb_out, &disp_ctrl, &disp_input).await.is_err();
            }
            if let Some(device) = disp_hello_forwarded {
                device_forwarding
                    .attach(
                        arcen_protocol::messages::HELLO_USB_DEVICE,
                        device,
                        "offered in the hello",
                        &usb_out,
                    )
                    .await;
            }
            let reason = loop {
                if joined_pen_failed {
                    break SessionEndReason::WriterEnded;
                }
                tokio::select! {
                    event = device_forwarding.next_event(&usb_out) => {
                        device_forwarding.handle(event, &usb_out).await;
                    }
                    _ = clipboard_expiry.tick() => {
                        if let Some(reassembler) = deck_reassembler.as_mut() {
                            let _ = reassembler.expire(Instant::now());
                        }
                        if let Some(reassembler) = agent_reassembler.as_mut() {
                            let _ = reassembler.expire(Instant::now());
                        }
                    }
                    _ = full_frame_tick.tick() => {
                        if full_frame_requests.poll(Instant::now()).deliver_now {
                            request_full_frame_idr(&disp_idrs);
                        }
                    }
                    _ = microphone_stats_tick.tick(),
                        if lock_recover(&disp_microphone_state).ingress.is_some() =>
                    {
                        let stats = lock_recover(&disp_microphone_stats).take_interval();
                        disp_microphone_telemetry.try_snapshot(
                            stats,
                            false,
                            microphone_transport_started_at.elapsed(),
                            "running",
                        );
                    }
                    bridge_event = next_clipboard_bridge_event(&mut clipboard_agent) => {
                        let agent_message = match bridge_event {
                            crate::clipboard::ClipboardBridgeEvent::Message(message) => message,
                            crate::clipboard::ClipboardBridgeEvent::Failure(failure) => {
                                let (stalled, error) = match failure {
                                    crate::clipboard::ClipboardBridgeFailure::Stalled { sequence } => (
                                        Some(sequence),
                                        format!("the session agent took nothing for clipboard item {sequence} in time"),
                                    ),
                                    crate::clipboard::ClipboardBridgeFailure::Closed(error) => (None, error),
                                };
                                match clipboard_bridge_loss(
                                    clipboard_bridge_kind,
                                    disp_joined_console,
                                    stalled.is_some(),
                                ) {
                                    ClipboardBridgeLoss::AbandonItem => {
                                        // The Xorg child stopped taking this item; it is
                                        // dropped and the next one is tried. The
                                        // attachment never waits on the child.
                                        warn!(
                                            target: SESSION,
                                            event = "clipboard_transfer_abandoned",
                                            direction = "client_to_host",
                                            backend = "x11_child",
                                            sequence = stalled.unwrap_or_default(),
                                            "clipboard item not taken by the session helper in time; abandoned"
                                        );
                                    }
                                    ClipboardBridgeLoss::EndAttachment => {
                                        warn!(target: SESSION, %error, "clipboard agent injection IPC failed");
                                        break SessionEndReason::TransportError;
                                    }
                                    ClipboardBridgeLoss::ClipboardOff => disable_clipboard_bridge(
                                        &mut clipboard_agent,
                                        &disp_clipboard_queue,
                                        &mut deck_reassembler,
                                        &mut agent_reassembler,
                                        clipboard_bridge_kind,
                                        disp_clipboard_stopper,
                                        &error,
                                    ),
                                }
                                continue;
                            }
                        };
                        let lost = match agent_message {
                            Some(Ok(message)) => {
                                handle_agent_clipboard_message(
                                    message,
                                    clipboard_negotiation,
                                    agent_reassembler.as_mut(),
                                    &disp_clipboard_queue,
                                    &mut host_copy_repeats,
                                );
                                None
                            }
                            Some(Err(error)) => Some(error.to_string()),
                            None if clipboard_agent.is_some() => {
                                Some("clipboard bridge closed".to_string())
                            }
                            None => None,
                        };
                        if let Some(error) = lost {
                            if clipboard_bridge_loss(
                                clipboard_bridge_kind,
                                disp_joined_console,
                                false,
                            ) == ClipboardBridgeLoss::EndAttachment
                            {
                                warn!(target: SESSION, %error, "clipboard agent IPC failed");
                                break SessionEndReason::TransportError;
                            }
                            disable_clipboard_bridge(
                                &mut clipboard_agent,
                                &disp_clipboard_queue,
                                &mut deck_reassembler,
                                &mut agent_reassembler,
                                clipboard_bridge_kind,
                                disp_clipboard_stopper,
                                &error,
                            );
                        }
                    }
                    codec_failure = audio_failure_rx.recv() => {
                        if let Some(reason) = codec_failure {
                            if !disable_audio_after_codec_failure(
                                reason,
                                &disp_ctrl,
                                &disp_audio_control,
                                &disp_audio_encoder,
                                &disp_audio_queue,
                                &disp_audio_runtime,
                            ).await {
                                break SessionEndReason::WriterEnded;
                            }
                        }
                    }
                    microphone_event = next_microphone_agent_event(&mut microphone_events) => {
                        match microphone_event {
                            Some(crate::microphone_input::MicrophoneAgentEvent::Failed) => {
                                microphone_events = None;
                                let already_ended = {
                                    let mut state = lock_recover(&disp_microphone_state);
                                    let ended = state.terminated;
                                    state.stop();
                                    state.terminated = true;
                                    ended
                                };
                                if already_ended {
                                    continue;
                                }
                                warn!(target: AUDIO, "microphone helper exited unexpectedly");
                                if !send_microphone_failure(&disp_ctrl, microphone_generation).await {
                                    break SessionEndReason::WriterEnded;
                                }
                            }
                            Some(crate::microphone_input::MicrophoneAgentEvent::Stopped) => {
                                microphone_events = None;
                                let mut state = lock_recover(&disp_microphone_state);
                                state.ingress = None;
                                state.frames = None;
                                state.terminated = true;
                            }
                            _ => {}
                        }
                    }
                    Some(outcome) = async {
                        match usb_verdict.as_mut() {
                            Some(verdict) => verdict.recv().await,
                            None => std::future::pending().await,
                        }
                    }, if usb_verdict.is_some() => {
                        usb_verdict = None;
                        match outcome {
                            Ok(()) => info!(
                                target: NET,
                                "the bridged tablet is verified and belongs to this desktop alone"
                            ),
                            Err(reason) => {
                                if let Some(bridge) = usb_bridge.take() {
                                    device_forwarding.tablet_ended();
                                    warn!(
                                        target: NET,
                                        %reason,
                                        "the bridged tablet was refused; Native tablet stops, the session goes on"
                                    );
                                    bridge.shutdown_because(&reason).await;
                                    if let Some(accepted) = usb_refused_notice.as_ref() {
                                        let notice = usb_bridge_ended(accepted, &reason);
                                        if let Ok(notice) = serde_json::to_string(&notice) {
                                            disp_ctrl.send_best_effort(
                                                Message::Text(notice),
                                                arcen_protocol::messages::TABLET_MODE_RESULT,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ = joined_pen_poll.tick(),
                        if joined_pen.as_ref().is_some_and(super::joined_pen::JoinedNativePen::needs_poll) =>
                    {
                        let output = joined_pen
                            .as_mut()
                            .map(super::joined_pen::JoinedNativePen::poll)
                            .unwrap_or_default();
                        joined_pen_failed =
                            deliver_joined_pen(output, &usb_out, &disp_ctrl, &disp_input).await.is_err();
                    }
                    // The proof is repeated off the dispatcher: the scan
                    // never holds up a pen completion.
                    _ = joined_pen_recheck.tick(),
                        if joined_pen_check.is_none()
                            && joined_pen.as_ref().is_some_and(super::joined_pen::JoinedNativePen::is_active) =>
                    {
                        joined_pen_check = joined_pen
                            .as_ref()
                            .and_then(super::joined_pen::JoinedNativePen::start_recheck);
                    }
                    proof = async {
                        match joined_pen_check.as_mut() {
                            Some(check) => check.await,
                            None => std::future::pending().await,
                        }
                    }, if joined_pen_check.is_some() => {
                        joined_pen_check = None;
                        let output = joined_pen
                            .as_mut()
                            .and_then(|pen| pen.finish_recheck(proof));
                        if let Some(output) = output {
                            joined_pen_failed =
                                deliver_joined_pen(output, &usb_out, &disp_ctrl, &disp_input).await.is_err();
                        }
                    }
                    Some(()) = bulk_unavailable_rx.recv() => {
                        // Clipboard and Hard USB are off for the session; the
                        // session itself goes on.
                        if let Some(pen) = joined_pen
                            .as_mut()
                            .filter(|pen| pen.is_active())
                        {
                            warn!(
                                target: NET,
                                "bulk lane unavailable; Native tablet stopped for this session"
                            );
                            let mut output = pen.end_lifting(
                                "the bulk stream is unavailable; mouse compatibility remains active",
                            );
                            // Nothing more reaches the Deck's tablet.
                            output.frames.clear();
                            joined_pen_failed =
                                deliver_joined_pen(output, &usb_out, &disp_ctrl, &disp_input).await.is_err();
                        }
                        device_forwarding
                            .shutdown("the bulk lane is unavailable")
                            .await;
                        if let Some(bridge) = usb_bridge.take() {
                            device_forwarding.tablet_ended();
                            warn!(
                                target: NET,
                                "bulk lane unavailable; Hard USB stopped for this session"
                            );
                            bridge.shutdown_because("the bulk lane is unavailable").await;
                            if let Some(notice) = usb_stopped_notice.clone() {
                                disp_ctrl.send_best_effort(
                                    Message::Text(notice),
                                    arcen_protocol::messages::TABLET_MODE_RESULT,
                                );
                            }
                        }
                    }
                    // A frame is taken from the helper only when the USB
                    // writer has room, so a congested bulk lane slows the
                    // helper, never this dispatcher.
                    usb_frame = async {
                        let permit = usb_out.clone().reserve_owned().await.ok()?;
                        let bridge = usb_bridge.as_mut()?;
                        Some((permit, bridge.next_frame().await))
                    }, if usb_bridge.is_some() => {
                        let usb_frame = usb_frame.map(|(permit, frame)| {
                            frame.map(|frame| permit.send(arcen_protocol::lanes::SessionRecord::Binary(frame)))
                        });
                        match usb_frame {
                            Some(Ok(_)) => {}
                            Some(Err(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
                                warn!(
                                    target: NET,
                                    event = "usb_hard_device_refused",
                                    reason = %error,
                                    "Hard USB device refused: a descriptor it served contradicts its authorization; detaching"
                                );
                                break SessionEndReason::ProtocolError;
                            }
                            Some(Err(error)) => {
                                let diagnostic = usb_bridge
                                    .as_mut()
                                    .map(|bridge| bridge.diagnostic());
                                let diagnostic = match diagnostic {
                                    Some(diagnostic) => diagnostic.await,
                                    None => String::new(),
                                };
                                warn!(
                                    target: NET,
                                    %error,
                                    helper_diagnostic = %diagnostic,
                                    "Hard USB helper IPC failed"
                                );
                                break SessionEndReason::TransportError;
                            }
                            None => {}
                        }
                    }
                    deck_message = next_deck_message(&mut stream, &mut bulk_rx, READ_LIVENESS_TIMEOUT) => {
                        let (source_lane, msg) = match deck_message {
                            Ok(Some(message)) => message,
                            Ok(None) => break SessionEndReason::TransportError,
                            Err(_) => {
                                warn!(target: NET, "client read-liveness timeout");
                                break SessionEndReason::ReadLivenessTimeout;
                            }
                        };
                        if let Ok(message) = &msg {
                            if let Some(lane) = deck_message_lane(message) {
                                if lane != source_lane {
                                    warn!(
                                        target: NET,
                                        received_on = %source_lane,
                                        belongs_on = %lane,
                                        "Deck message on the wrong lane dropped"
                                    );
                                    continue;
                                }
                            }
                        }
                        match msg {
                    Ok(Message::Text(text)) => {
                        let microphone_stop = serde_json::from_str::<serde_json::Value>(&text)
                            .ok()
                            .filter(|value| msg_type(value) == Some(MICROPHONE_STREAM_STOP));
                        if let Some(value) = microphone_stop {
                            let stop =
                                serde_json::from_value::<MicrophoneStreamStopMsg>(value);
                            match stop {
                                Ok(stop)
                                    if stop.is_valid()
                                        && stop.generation == microphone_generation =>
                                {
                                    lock_recover(&disp_microphone_state).stop();
                                    info!(
                                        target: AUDIO,
                                        reason = ?stop.reason,
                                        "client stopped microphone publication"
                                    );
                                }
                                _ => break SessionEndReason::ProtocolError,
                            }
                        } else if let Some(record) =
                            arcen_protocol::messages::DeckUsbDeviceRecord::parse(&text)
                        {
                            match record {
                                arcen_protocol::messages::DeckUsbDeviceRecord::Attach(attach) => {
                                    device_forwarding
                                        .attach(
                                            attach.device,
                                            attach.usb_device,
                                            attach.reason.as_str(),
                                            &usb_out,
                                        )
                                        .await;
                                }
                                arcen_protocol::messages::DeckUsbDeviceRecord::Detach(detach) => {
                                    device_forwarding
                                        .detach(detach.device, detach.reason.as_str(), &usb_out)
                                        .await;
                                }
                                arcen_protocol::messages::DeckUsbDeviceRecord::Malformed => {
                                    warn!(target: NET, "malformed USB device record from the Deck ignored");
                                }
                            }
                        } else if is_clipboard_data_message(&text) {
                            handle_deck_clipboard_offer(
                                &text,
                                clipboard_negotiation,
                                deck_reassembler.as_mut(),
                            );
                        } else if let Some(update) = parse_display_update(&text) {
                            if !resize_supported {
                                send_display_update_result(
                                    &disp_ctrl,
                                    update.sequence,
                                    false,
                                    disp_plan.width,
                                    disp_plan.height,
                                    display_update_rejection_message(display_mode),
                                );
                            } else if update.sequence <= last_display_update_seq {
                                debug!(
                                    target: DISPLAY,
                                    sequence = update.sequence,
                                    "stale display_update ignored"
                                );
                            } else {
                                last_display_update_seq = update.sequence;
                                let _ = disp_resize_tx.send(Some(ResizeRequest {
                                    sequence: update.sequence,
                                    width: update.width,
                                    height: update.height,
                                    reason: update.reason,
                                }));
                            }
                        } else {
                            if let Ok(quality) = serde_json::from_str::<QualitySettings>(&text) {
                                if quality.msg_type == "quality_settings" {
                                    if !apply_audio_quality(
                                        quality,
                                        &disp_ctrl,
                                        &disp_audio_control,
                                        &disp_audio_encoder,
                                        &disp_audio_queue,
                                        disp_audio_config.as_ref(),
                                        &disp_audio_runtime,
                                        &disp_audio_stats,
                                        &disp_audio_failure_tx,
                                    ).await {
                                        break SessionEndReason::WriterEnded;
                                    }
                                }
                            }
                            // Input arrives on the input lane only; the
                            // lane check above already dropped it here.
                            handle_control_json(
                                &text,
                                &disp_idrs,
                                &disp_ctrl,
                                &disp_plan,
                                &disp_session_log_id,
                                disp_timezone.as_ref(),
                                None,
                                &mut full_frame_requests,
                                &mut input_sequence,
                                disp_plan.cursor_mode,
                                &disp_session_health,
                                disp_started_at,
                            );
                        }
                    }
                    Ok(Message::Binary(bytes)) => {
                        match bytes.first().copied().and_then(|b| FrameType::try_from(b).ok()) {
                            Some(FrameType::Clipboard) => {
                                if let Some(item) = handle_deck_clipboard_binary(
                                    &bytes,
                                    clipboard_negotiation,
                                    deck_reassembler.as_mut(),
                                ) {
                                    // Handed to the bridge's own writer:
                                    // this loop never waits on the helper.
                                    crate::clipboard::offer_deck_item(
                                        &mut host_copy_repeats,
                                        clipboard_agent.as_ref(),
                                        item,
                                    );
                                }
                            }
                            #[cfg(all(target_os = "linux", feature = "experimental-raw-hid"))]
                            Some(FrameType::HidDeviceAdded) => {
                                use arcen_protocol::decode_hid_device_added;
                                if !disp_raw_hid_permitted {
                                    warn!(
                                        target: NET,
                                        event = "raw_hid_rejected",
                                        reason = "not_negotiated",
                                        "experimental raw-HID frame rejected: capability not negotiated"
                                    );
                                } else if let Ok((hdr, descriptor)) = decode_hid_device_added(&bytes) {
                                    match hid_admission.offer(
                                        hdr.device_id,
                                        hdr.vendor_id,
                                        hdr.product_id,
                                        descriptor,
                                    ) {
                                        Err(refusal) => warn!(
                                            target: NET,
                                            event = "raw_hid_rejected",
                                            reason = %refusal,
                                            vid = hdr.vendor_id,
                                            "experimental raw-HID device rejected: not a pen tablet interface"
                                        ),
                                        Ok(admitted) if admitted.is_empty() => debug!(
                                            target: NET,
                                            device_id = hdr.device_id,
                                            "raw-HID interface held until its device classifies as a pen tablet"
                                        ),
                                        Ok(admitted) => {
                                            for device in admitted {
                                                let name = format!(
                                                    "Arcen HID {:04x}:{:04x}",
                                                    device.vendor_id, device.product_id
                                                );
                                                match crate::input::UhidDevice::create(
                                                    &name,
                                                    device.vendor_id,
                                                    device.product_id,
                                                    &device.descriptor,
                                                    device.device_id,
                                                ) {
                                                    Ok(dev) => {
                                                        debug!(target: NET, device_id = device.device_id, vid = device.vendor_id, pid = device.product_id, "uhid device created");
                                                        hid_devices.insert(device.device_id, dev);
                                                    }
                                                    Err(e) => warn!(target: NET, %e, "uhid device creation failed"),
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            #[cfg(all(target_os = "linux", feature = "experimental-raw-hid"))]
                            Some(FrameType::HidReport) => {
                                use arcen_protocol::decode_hid_report;
                                if disp_raw_hid_permitted {
                                    if let Ok((device_id, report)) = decode_hid_report(&bytes) {
                                        if let Some(dev) = hid_devices.get(&device_id) {
                                            if let Err(e) = dev.write_report(report) {
                                                warn!(target: NET, %e, device_id, "uhid report write failed");
                                            }
                                        }
                                    }
                                }
                            }
                            #[cfg(all(target_os = "linux", feature = "experimental-raw-hid"))]
                            Some(FrameType::HidDeviceRemoved) => {
                                use arcen_protocol::decode_hid_device_removed;
                                if let Ok(device_id) = decode_hid_device_removed(&bytes) {
                                    hid_admission.remove(device_id);
                                    hid_devices.remove(&device_id);
                                    debug!(target: NET, device_id, "uhid device removed");
                                }
                            }
                            Some(FrameType::UsbBridgeUrbComplete)
                                if joined_pen.as_ref().is_some_and(|pen| pen.takes(&bytes)) =>
                            {
                                let Some(output) = joined_pen.as_mut().map(|pen| pen.on_deck_frame(&bytes)) else {
                                    continue;
                                };
                                if deliver_joined_pen(output, &usb_out, &disp_ctrl, &disp_input)
                                    .await
                                    .is_err()
                                {
                                    break SessionEndReason::WriterEnded;
                                }
                            }
                            Some(FrameType::UsbBridgeUrbComplete) => {
                                // A forwarded device's completion goes to its
                                // own bridge; the tablet's (or any, for an
                                // older Deck) to the tablet's, as before.
                                let generation = arcen_protocol::decode_usb_urb_complete(&bytes)
                                    .ok()
                                    .map(|(header, _)| header.generation);
                                match super::usb_devices::completion_route(
                                    generation,
                                    usb_bridge.as_ref().map(crate::usb_bridge::BridgeAttachment::generation),
                                ) {
                                    super::usb_devices::CompletionRoute::Tablet => {}
                                    super::usb_devices::CompletionRoute::Forwarded(generation) => {
                                        if !device_forwarding.deck_frame(generation, &bytes, &usb_out).await {
                                            // A device given back, stopped or
                                            // refused: its late completions
                                            // end here, never at the tablet.
                                            trace!(target: NET, generation = generation.get(), "USB completion for a device no longer attached; dropped");
                                        }
                                        continue;
                                    }
                                    super::usb_devices::CompletionRoute::Drop => {
                                        trace!(target: NET, "USB completion for no attached device; dropped");
                                        continue;
                                    }
                                }
                                let Some(bridge) = usb_bridge.as_mut() else {
                                    continue;
                                };
                                if let Err(error) = bridge.send_frame(&bytes).await {
                                    if error.kind() == std::io::ErrorKind::InvalidData {
                                        warn!(
                                            target: NET,
                                            event = "usb_hard_device_refused",
                                            reason = %error,
                                            "Hard USB device refused: a descriptor it served contradicts its authorization; detaching"
                                        );
                                        break SessionEndReason::ProtocolError;
                                    }
                                    warn!(target: NET, %error, "Hard USB completion IPC failed");
                                    break SessionEndReason::TransportError;
                                }
                            }
                            _ => {
                                trace!(target: NET, "ignoring unexpected binary frame from client")
                            }
                        }
                    }
                    Ok(Message::Ping(p)) => {
                        disp_ctrl.send_best_effort(Message::Pong(p), "ws_pong");
                    }
                    Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
                    Ok(Message::Close(_)) => {
                        debug!(target: NET, "client sent close");
                        break SessionEndReason::ClientClosed;
                    }
                    Err(e) => {
                        warn!(target: NET, error = %e, "ws read error");
                        break SessionEndReason::TransportError;
                    }
                }
                    }
                }
            };
            if let Some(bridge) = usb_bridge.take() {
                bridge
                    .shutdown_because(&format!("the session ended ({reason:?})"))
                    .await;
            }
            device_forwarding
                .shutdown(&format!("the session ended ({reason:?})"))
                .await;
            if let Some(check) = joined_pen_check.take() {
                check.abort();
            }
            if let Some(pen) = joined_pen.as_mut() {
                pen.shutdown();
            }
            if !disp_microphone_summary_reported.swap(true, Ordering::AcqRel) {
                disp_microphone_telemetry.try_snapshot(
                    lock_recover(&disp_microphone_stats).total(),
                    true,
                    microphone_transport_started_at.elapsed(),
                    microphone_stop_reason(reason),
                );
            }
            debug!(target: NET, ?reason, "dispatcher task ended");
            reason
        }
        .instrument(dispatcher_span),
    );

    let rate_control_enabled = std::env::var("ARCEN_RATE_CONTROL").as_deref() != Ok("0");
    let health_path_connection = path_signal_connection.clone();
    let pipeline_stats = PipelineStatsCell::default();
    follow_pipeline_stats(&pipeline_stats, Some(&capenc));
    // The rate the governor holds the session at, for health's target.
    let governed_fps = Arc::new(AtomicU32::new(media_plan.fps));
    let mut rate_task = path_signal_connection.map(|connection| {
        let bitrate_senders = all_monitor_bitrates.clone();
        let pipeline_stats = Arc::clone(&pipeline_stats);
        let governed_fps = Arc::clone(&governed_fps);
        let rate_queues = rate_queues.clone();
        let video_writes = Arc::clone(&video_writes);
        // The refinement budget from the link (ADR 0016 R6), only for an
        // attachment that refines.
        let mut refine_budget = match refine_plan {
            arcen_media::refine::RefinePlan::On { max_mbps, .. } => Some((
                arcen_media::refine::budget::RefineBudgetSampler::new(max_mbps),
                Arc::clone(&refine_meter),
                idr.clone(),
            )),
            arcen_media::refine::RefinePlan::Off(_) => None,
        };
        let plan = media_plan;
        let served_pipeline = active_served_pipeline.clone();
        let motion_priority = arcen_media::video::operational_motion_priority(
            Some(&served_pipeline),
            active_motion_priority,
        );
        tokio::spawn(async move {
            let policy = arcen_media::video::operational_rate_control_policy(
                Some(&served_pipeline),
                plan.width,
                plan.height,
                plan.fps,
                plan.video.chroma,
                plan.video.bit_depth,
                active_motion_priority,
            );
            let start_bps = policy.start_bps;
            let mut controller = arcen_media::rate_control::RateController::new(policy);
            let mut pipeline_sync = arcen_media::rate_control::PipelineRateSync::new(
                bitrate_senders.len(),
                start_bps,
                plan.fps.max(1),
            );
            let mut path_state = arcen_telemetry::PathSignalState::default();
            let path_started = tokio::time::Instant::now();
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let session_bytes = |queues: &[Arc<FrameQueue>]| {
                queues.iter().map(|queue| queue.bytes_sent()).sum::<u64>()
            };
            let pipeline_bytes = |queues: &[Arc<FrameQueue>]| {
                queues
                    .iter()
                    .map(|queue| queue.bytes_sent())
                    .collect::<Vec<_>>()
            };
            let session_frames = |queues: &[Arc<FrameQueue>]| {
                queues.iter().map(|queue| queue.frames_sent()).sum::<u64>()
            };
            let session_keyframe_bytes = |queues: &[Arc<FrameQueue>]| {
                queues
                    .iter()
                    .map(|queue| queue.keyframe_bytes_sent())
                    .sum::<u64>()
            };
            let mut last_bytes = session_bytes(&rate_queues);
            let mut last_frames = session_frames(&rate_queues);
            let mut last_keyframe_bytes = session_keyframe_bytes(&rate_queues);
            let mut last_pipeline_bytes = pipeline_bytes(&rate_queues);
            let mut last_detail_framerate = None;
            // Holds a follow-display session at the rate this host proves it
            // encodes (Auto and Speed), on capenc's own counts.
            let mut governor = arcen_media::video::PipelineId::from_served_wire(&served_pipeline)
                .and_then(|pipeline| {
                    arcen_media::video::HostRateGovernor::for_pipeline(pipeline, plan.fps)
                });
            // The rate the encoder was last asked for (the link's Detail
            // shedding or the governor), which the governor judges against.
            let mut asked_fps = plan.fps;
            loop {
                ticker.tick().await;
                if connection.close_reason().is_some() {
                    break;
                }
                let bytes = session_bytes(&rate_queues);
                let frames = session_frames(&rate_queues);
                let keyframe_bytes = session_keyframe_bytes(&rate_queues);
                let pipeline_bytes_now = pipeline_bytes(&rate_queues);
                let peak_pipeline_delivered_bytes = pipeline_bytes_now
                    .iter()
                    .zip(&last_pipeline_bytes)
                    .map(|(now, last)| now.saturating_sub(*last))
                    .max()
                    .unwrap_or(0);
                let wait = arcen_media::video::VideoQueueWaitStats::combine(
                    rate_queues.iter().map(|queue| queue.take_wait_stats()),
                );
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
                    pipeline_count: u32::try_from(bitrate_senders.len()).unwrap_or(u32::MAX),
                    path: Some(arcen_transport::observe_quinn_path_signal(
                        &mut path_state,
                        path_started.elapsed(),
                        &connection,
                    )),
                };
                let refine_tick = refine_budget.as_mut().map(|(sampler, meter, capenc)| {
                    let tick = sampler.window(arcen_media::refine::budget::RefineBudgetInputs {
                        elapsed: Duration::from_secs(1),
                        path: sample.path,
                        interactive_bytes: sample.delivered_bytes,
                        refine_bytes_total: meter.written_bytes(),
                        video_backlog: rate_queues.iter().any(|queue| queue.has_backlog()),
                        video_frame_wait: sample.mean_frame_wait,
                        video_target_bps: controller.target_bps(),
                    });
                    meter.set_held(tick.decision.hold.is_some());
                    if let Some(command) = tick.decision.capenc_command() {
                        let _ = capenc.request_refine(command);
                    }
                    tick
                });
                let hints = arcen_media::rate_control::RateHints {
                    keyframe_bytes: keyframe_bytes.saturating_sub(last_keyframe_bytes),
                    refine_active: refine_tick.is_some_and(|tick| tick.decision.refine_active),
                    video_backlog: Some(
                        video_writes.unsent(rate_queues.iter().any(|queue| queue.has_backlog())),
                    ),
                };
                last_bytes = bytes;
                last_frames = frames;
                last_keyframe_bytes = keyframe_bytes;
                last_pipeline_bytes = pipeline_bytes_now;
                if rate_control_enabled {
                    let change = controller.observe_with(sample, hints);
                    if controller.last_refine_deferral().is_some() {
                        if let Some((sampler, _, _)) = refine_budget.as_mut() {
                            sampler.note_video_deferral();
                        }
                    }
                    let want_bps = controller.target_bps();
                    if let (Some(governor), Some(second)) =
                        (governor.as_mut(), take_pipeline_second(&pipeline_stats))
                    {
                        if let Some(step) =
                            governor.observe(
                                second.encoded,
                                second.source_evidence().source_fps(),
                                asked_fps,
                                second.encoder_load(),
                            )
                        {
                            log_governor_step(step, plan.fps);
                            governed_fps.store(step.fps, Ordering::Relaxed);
                        }
                    }
                    let host_fps = governor
                        .as_ref()
                        .map_or(plan.fps, arcen_media::video::HostRateGovernor::fps);
                    let detail = (motion_priority == arcen_media::video::MotionPriority::Detail)
                        .then(|| controller.detail_framerate(host_fps));
                    // A Motion stream keeps its rate unless the host cannot.
                    let want_fps = detail
                        .map(|detail| detail.fps)
                        .or_else(|| governor.as_ref().map(|_| host_fps));
                    asked_fps = want_fps.unwrap_or(plan.fps);
                    let loss = controller.last_loss_evidence();
                    // Every tick, not only on a change: a pipeline whose
                    // mailbox was full catches up with the latest target.
                    let outcome = pipeline_sync.sync(
                        want_bps,
                        want_fps,
                        |index, bps| bitrate_senders[index].request(bps),
                        |index, fps| bitrate_senders[index].request_framerate(fps),
                    );
                    if let Some(change) = change {
                        tracing::info!(
                            target: CAPENC,
                            previous_bps = change.previous_bps,
                            target_bps = change.target_bps,
                            reason = change.reason.token(),
                            pipelines = bitrate_senders.len(),
                            pipelines_pending = outcome.pending,
                            fps = want_fps,
                            fps_reason = detail.map(|detail| detail.reason.token()),
                            bitrate_bound = controller.bitrate_bound(),
                            delivered_bps = sample.delivered_bytes.saturating_mul(8),
                            keyframe_bytes = hints.keyframe_bytes,
                            rtt_ms = sample.path.map(|path| path.rtt().as_millis()),
                            queue_delay_ms = controller.last_queue_delay().map(|delay| delay.as_millis()),
                            path_queue_delay_ms = sample.path.map(|path| path.queue_delay().as_millis()),
                            idle_queue = controller.last_idle_queue(),
                            loss_rate_permille =
                                loss.map(|loss| (loss.rate * 1000.0).round() as u64),
                            loss_sample_packets = loss.map(|loss| loss.sent_packets),
                            refine_deferred = controller.last_refine_deferral().map(|reason| reason.token()),
                            "encoder bitrate follows QUIC path"
                        );
                    }
                    // A frame rate below the contract is never silent: every
                    // change of the Detail decision is logged with its reason.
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
                if let (Some(tick), Some((sampler, _, _))) = (refine_tick, refine_budget.as_ref()) {
                    let summary = sampler.summary(&tick);
                    if tick.changed {
                        info!(target: CAPENC, "{} {summary}", arcen_telemetry::names::refine::BUDGET);
                    } else {
                        debug!(target: CAPENC, "{} {summary}", arcen_telemetry::names::refine::BUDGET);
                    }
                }
            }
        })
    });

    // 3d. Health beat: periodic health_pong (server_state), like health_loop.py.
    let health_ctrl = ctrl_tx.clone();
    let health_span = tracing::Span::current();
    let content_stats = ContentStatsCell::default();
    follow_content_stats(&content_stats, Some(&capenc));
    let health_content_stats = Arc::clone(&content_stats);
    // Every monitor's queue: a multi-monitor session's health covers each
    // output it streams, not only the primary.
    let monitors_served = u32::try_from(rate_queues.len()).ok();
    let health_queues = rate_queues.clone();
    let health_monitor_queues = monitor_queues;
    let health_input_stats = input_stats.clone();
    let health_session_health = Arc::clone(&session_health);
    let health_emitter = emitter.clone();
    let health_session_log_id = session_log_id.clone();
    let health_media_plan = media_plan;
    let health_governed_fps = Arc::clone(&governed_fps);
    let health_service_health = service_health;
    let health_qos_targets = Arc::clone(&qos_targets);
    let health_started_at = session_started_at;
    let health_user = session_user.clone();
    let health_remote_host = remote_host.to_string();
    let health_remote_scope_id = remote_scope_id;
    let health_initial_network = initial_network;
    let health = tokio::spawn(
        async move {
            let mut seq: u64 = 0;
            let mut monitor_rates = arcen_observability::MonitorRates::default();
            let mut ticker = tokio::time::interval(HEALTH_BEAT);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // consume the immediate first tick
                                 // Five-sample (10s) aggregation window for a Level2 (Info)
                                 // summary; the existing per-tick Level3 (Debug) line below keeps
                                 // its 2s detail unchanged.
            let mut window_frames_sent: u64 = 0;
            let mut window_frames_dropped: u64 = 0;
            let mut window_input_events: u64 = 0;
            let mut window_worst_overall: Option<arcen_telemetry::HealthState> = None;
            let mut window_ticks: u32 = 0;
            // Off-hot-path network-path monitor: re-probed only at the
            // same bounded 10s cadence as the Level2 aggregation window
            // below, never per-tick/per-frame. Tracks the last known path so
            // a change/loss/restoration is only ever emitted on an actual
            // transition, and the lost-at timestamp so `NETWORK_PATH_RESTORED`
            // can report a real outage duration.
            let mut network_last = health_initial_network;
            let mut network_lost_at_ms: Option<u64> = None;
            let mut path_quality = arcen_transport::PathQualityTracker::default();
            loop {
                ticker.tick().await;
                seq += 1;
                let pong = HealthPongMsg {
                    msg_type: HEALTH_PONG.to_string(),
                    ping_timestamp_ms: 0,
                    sequence: seq,
                    server_timestamp_ms: now_ms_u64(),
                    server_state: "streaming".to_string(),
                };
                match serde_json::to_string(&pong) {
                    Ok(j) => {
                        health_ctrl.send_best_effort(Message::Text(j), "health_beat");
                    }
                    Err(_) => break,
                }
                if seq % 5 == 0 {
                    health_ctrl.send_best_effort(
                        Message::Ping(seq.to_be_bytes().to_vec()),
                        "liveness_ping",
                    );
                }

                // Aggregate atomics only — no per-frame/per-input logging;
                // this is the existing 2s cadence, not a hot loop.
                let input_events = health_input_stats.as_ref().map_or(0, |stats| {
                    stats
                        .key_events()
                        .saturating_add(stats.mouse_moves())
                        .saturating_add(stats.mouse_buttons())
                        .saturating_add(stats.scroll_events())
                        .saturating_add(stats.pen_events())
                });
                // The rate the host holds the session at now (the governor's,
                // below the session's when the host cannot keep up), so the
                // Deck sees the lowered rate and health judges against it.
                let target_fps = health_governed_fps.load(Ordering::Relaxed).max(1);
                let (content, monitor_content) = current_content(&health_content_stats, target_fps);
                let mut counters = arcen_observability::session_health::HostCounters {
                    frames_sent: health_queues.iter().map(|queue| queue.frames_sent()).sum(),
                    frames_dropped: health_queues
                        .iter()
                        .map(|queue| queue.frames_dropped())
                        .sum(),
                    bytes_sent: health_queues.iter().map(|queue| queue.bytes_sent()).sum(),
                    input_events,
                    // Not currently tracked by `InputController`/`InputStats`;
                    // a documented scoped gap rather than a fabricated value.
                    last_input_sequence: 0,
                    last_input_type: "",
                    content: arcen_observability::ContentEvidence::Rate(content.fps_content),
                    outputs: u32::try_from(health_queues.len()).unwrap_or(u32::MAX),
                    // Each monitor at its own rate.
                    outputs_fps_target: content.fps_target,
                    stalled_outputs: 0,
                    stalled_stream: None,
                };
                // SIGHUP may have replaced the validated thresholds since the
                // last tick; apply the shared cell's current value before
                // assessing so an active session never keeps stale limits.
                if let Ok(targets) = health_qos_targets.read() {
                    lock_recover(&health_session_health).set_targets(*targets);
                } else {
                    warn!(
                        target: HEALTH,
                        sid = %health_session_log_id,
                        "qos_targets shared cell is poisoned; keeping session's prior thresholds"
                    );
                }
                // The hysteresis tracker requires a monotonic clock (see
                // `arcen_telemetry::HealthTracker::update`); wall-clock time
                // is reserved for each lifecycle event's own record
                // timestamp (`eventlog::canonical_now`), set independently.
                let monotonic_now_ms =
                    u64::try_from(health_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                // Each monitor's own rate, and the one that fell behind its
                // content named with why (ADR 0026: degrade visibly).
                // Observed first: a monitor that sent nothing while its
                // content changed makes the session's window critical.
                let mut monitor_lines = Vec::new();
                if !health_monitor_queues.is_empty() {
                    let monitor_counters: Vec<arcen_observability::MonitorCounters> =
                        health_monitor_queues
                            .iter()
                            .map(|(id, queue)| {
                                let evidence =
                                    monitor_content.iter().find(|(monitor, _, _)| monitor == id);
                                arcen_observability::MonitorCounters {
                                    session_monitor_id: id.get(),
                                    fps_target: evidence.map_or(target_fps, |(_, fps, _)| *fps),
                                    frames_sent: queue.frames_sent(),
                                    content_fps: evidence.and_then(|(_, _, content)| *content),
                                }
                            })
                            .collect();
                    let targets = lock_recover(&health_session_health).targets();
                    let (monitors, changes) =
                        monitor_rates.observe(monotonic_now_ms, &monitor_counters, &targets);
                    for change in &changes {
                        arcen_observability::log_monitor_rate_change(change);
                    }
                    monitor_lines = monitors;
                    counters.stalled_outputs = monitor_rates.stalled_outputs();
                    counters.stalled_stream = monitor_rates.stalled_stream();
                }
                let observation = lock_recover(&health_session_health).observe(
                    monotonic_now_ms,
                    target_fps,
                    counters,
                );
                if let Some(error) = &observation.clock_error {
                    warn!(
                        target: HEALTH,
                        sid = %health_session_log_id,
                        %error,
                        "health tracker rejected a non-monotonic tick; assessment skipped, \
                         not silently swallowed"
                    );
                }
                let mut stats = arcen_observability::session_health::SessionHealth::health_stats(
                    &observation,
                    counters,
                    target_fps,
                    health_media_plan.codec_token(),
                    health_media_plan.chroma_token(),
                    format!("{}x{}", health_media_plan.width, health_media_plan.height),
                );
                stats.path = health_path_connection
                    .as_ref()
                    .map(|connection| path_quality.sample(health_started_at.elapsed(), connection));
                stats.monitors = monitor_lines;
                if let Some(path) = &stats.path {
                    debug!(
                        target: HEALTH,
                        sid = %health_session_log_id,
                        congestion_control = %path.congestion_control,
                        rtt_us = path.rtt_us,
                        min_rtt_us = path.min_rtt_us,
                        cwnd_bytes = path.cwnd_bytes,
                        sent_packets = path.sent_packets,
                        lost_packets = path.lost_packets,
                        congestion_events = path.congestion_events,
                        wire_bytes = path.wire_bytes,
                        window_ms = path.window_ms,
                        mtu_bytes = path.mtu_bytes,
                        black_holes = path.black_holes,
                        "quic path sample"
                    );
                }
                if let Ok(j) = serde_json::to_string(&stats) {
                    health_ctrl.send_best_effort(Message::Text(j), "health_stats");
                }
                health_service_health.record(observation.committed);
                // Built before any emit below so both the state transition
                // and the 60s snapshot carry the same explicit top-level
                // session identity (`user`/`peer_addr`) — never a nested
                // `sid` field, and never the identity-less default.
                let context = health_emitter.session_context(
                    health_session_log_id.clone(),
                    health_user.clone(),
                    Some(health_remote_host.clone()),
                    observation.committed,
                );
                if let Some((kind, fields)) = observation.transition.clone() {
                    crate::emit_lifecycle_event_with_context(
                        &health_emitter,
                        kind,
                        context.clone(),
                        fields,
                    );
                }
                if observation.snapshot_due {
                    let client_network = lock_recover(&health_session_health)
                        .client()
                        .and_then(|telemetry| telemetry.network.as_ref())
                        .cloned();
                    crate::emit_lifecycle_event_with_context(
                        &health_emitter,
                        LifecycleEventKind::HealthSnapshot,
                        context,
                        arcen_observability::session_health::snapshot_fields(
                            &observation,
                            client_network.as_ref(),
                        ),
                    );
                    // Sink-loss notices are drained exclusively at the
                    // service heartbeat (`emit_service_loss_notices`, called
                    // from `serve`'s own independent timer), not here: loss
                    // is a process-level fact, not a per-session one, and
                    // draining only on a session's own tick could lose a
                    // short session's contribution if it ends before its
                    // first snapshot.
                }
                // Level3 (Debug) only: shows client-experience facts on the
                // host side without altering the client's own profile.
                debug!(
                    target: HEALTH,
                    sid = %health_session_log_id,
                    host_state = ?observation.assessment.host_delivery.state,
                    client_state = ?observation.assessment.client_experience.state,
                    overall_state = ?observation.assessment.overall,
                    fps_actual = ?observation.sample.fps_actual,
                    bandwidth_mbps = observation.bandwidth_mbps,
                    "session health tick"
                );

                // Level2 (Info): a coarser 10s summary over the last five 2s
                // samples, distinct from — and never a substitute for —
                // Level3's per-tick detail above.
                accumulate_health_window(
                    &mut window_frames_sent,
                    &mut window_frames_dropped,
                    &mut window_input_events,
                    &mut window_worst_overall,
                    &observation.sample,
                    observation.assessment.overall,
                );
                window_ticks += 1;
                if window_ticks >= 5 {
                    // Explicit CanonicalRecord/session-context path (finding
                    // #2): top-level sid/user/host/peer_addr, Level2 minimum
                    // profile, and Info severity — never a `tracing`
                    // diagnostic macro, whose fields carry no top-level
                    // identity promotion.
                    let summary_context = health_emitter.session_context(
                        health_session_log_id.clone(),
                        health_user.clone(),
                        Some(health_remote_host.clone()),
                        observation.committed,
                    );
                    health_emitter.emit_summary(
                        summary_context,
                        TelemetryTarget::new(arcen_telemetry::names::target::HEALTH)
                            .expect("HEALTH is a canonical arcen:: target"),
                        "session health 10s summary",
                        OperationalProfile::Info,
                        arcen_observability::session_health::window_summary_fields(
                            window_ticks,
                            window_frames_sent,
                            window_frames_dropped,
                            window_input_events,
                            window_worst_overall,
                        ),
                    );
                    window_frames_sent = 0;
                    window_frames_dropped = 0;
                    window_input_events = 0;
                    window_worst_overall = None;
                    window_ticks = 0;

                    // Off-hot-path network-path re-probe: bounded
                    // sysfs/procfs read at the same 10s cadence as the
                    // summary above, diffed against the last known path.
                    let network_context = health_emitter.session_context(
                        health_session_log_id.clone(),
                        health_user.clone(),
                        Some(health_remote_host.clone()),
                        observation.committed,
                    );
                    let probed =
                        crate::netinfo::snapshot(&health_remote_host, health_remote_scope_id);
                    match (&network_last, &probed) {
                        (Some(old), Some(new)) if old != new => {
                            crate::emit_lifecycle_event_with_context(
                                &health_emitter,
                                LifecycleEventKind::NetworkPathChanged,
                                network_context,
                                crate::netinfo::changed_fields(old, new),
                            );
                        }
                        (Some(old), None) => {
                            crate::emit_lifecycle_event_with_context(
                                &health_emitter,
                                LifecycleEventKind::NetworkPathLost,
                                network_context,
                                crate::netinfo::lost_fields(old),
                            );
                            network_lost_at_ms = Some(monotonic_now_ms);
                        }
                        (None, Some(new)) => {
                            let gap_ms = network_lost_at_ms
                                .map_or(0, |lost_at| monotonic_now_ms.saturating_sub(lost_at));
                            crate::emit_lifecycle_event_with_context(
                                &health_emitter,
                                LifecycleEventKind::NetworkPathRestored,
                                network_context,
                                crate::netinfo::restored_fields(new, gap_ms),
                            );
                            network_lost_at_ms = None;
                        }
                        _ => {}
                    }
                    network_last = probed;
                }
            }
            debug!(target: HEALTH, "health beat ended");
        }
        .instrument(health_span),
    );

    // 4. Run until any half ends — or swap the media pipeline on a resize —
    // then tear down cleanly. A resize is always a `continue`; only the four
    // original completion branches (plus a failed respawn) reach teardown.
    let mut capenc = Some(capenc);
    // A Wayland Speed epoch on a copying route is judged on the host's own
    // delivered and encoded rates; a shortfall serves the rest of the
    // attachment as Auto, saying so.
    let mut speed_guard = speed_guard_for(capenc.as_ref(), &active_capenc_config);
    let mut capture_restarts = arcen_media::video::CaptureRestartBudget::new();
    let attachment_clock = Instant::now();
    let mut current_plan = media_plan.clone();
    let mut last_resize_apply: Option<Instant> = None;
    // Sizes whose resized Wayland epoch failed: refused at once from then on.
    let mut refused_resize_sizes = arcen_media::video::RefusedResizeSizes::new();
    let mut resize_open = true;
    let mut input_status = lock_recover(&input_controller)
        .as_ref()
        .and_then(PierInput::wayland_status);
    // A desktop another product owns is shared with nobody: its own client
    // connecting ends this attachment, with the reason (ADR 0025 §8).
    // Any other joined console steps aside when another product starts a
    // desktop of its own on the console (it is the display manager again).
    let console_guest = session_lease.is_some_and(|lease| lease.metadata.console_guest);
    let console_joined = session_lease
        .filter(|lease| lease.metadata.console)
        .map(|lease| lease.metadata.session_id.clone());
    // The other products' desktops already there; `None` until logind
    // answers completely (an unreadable look is no baseline: the first
    // complete one becomes it, so nothing already there is taken for new).
    let foreign_baseline = |sessions: &[arcen_session::console_session::ConsoleSessionFact],
                            joined: &str| {
        arcen_session::console_session::other_product_desktops(sessions, joined)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<String>>()
    };
    let mut foreign_before: Option<Vec<String>> = match (&console_joined, console_guest) {
        (Some(joined), false) => crate::session::console::read_sessions()
            .await
            .ok()
            .map(|sessions| foreign_baseline(&sessions, joined)),
        _ => Some(Vec::new()),
    };
    let mut guest_check = tokio::time::interval(Duration::from_secs(2));
    guest_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let end_reason = loop {
        tokio::select! {
            changed = async {
                match desk_updates.as_mut() {
                    Some(updates) => updates.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                let now = match (changed, desk_updates.as_mut()) {
                    (Ok(()), Some(updates)) => *updates.borrow_and_update(),
                    _ => {
                        desk_updates = None;
                        continue;
                    }
                };
                let status = match desk_change(now, &mut desk_told) {
                    DeskChange::Unchanged => continue,
                    DeskChange::Tell(status) => status,
                    DeskChange::End(cause) => {
                        error!(
                            target: SESSION,
                            cause = cause.token(),
                            "desk privacy is required (privacy.desk) and the joined console's desk is no longer private; the attachment ends and the console is handed back locked"
                        );
                        if ctrl_tx
                            .send_required(
                                close_with_reason(&cause.deck_reason()),
                                "desk_privacy_lost_close",
                            )
                            .await
                        {
                            let _ = ctrl_tx.barrier().await;
                        }
                        break SessionEndReason::DeskPrivacyLost;
                    }
                };
                if let Ok(json) = serde_json::to_string(
                    &arcen_protocol::messages::DeskPrivacyUpdateMsg::new(status.token()),
                ) {
                    let _ = ctrl_tx
                        .send_required(
                            Message::Text(json.into()),
                            arcen_protocol::messages::DESK_PRIVACY_UPDATE,
                        )
                        .await;
                }
            }
            _ = guest_check.tick(), if console_joined.is_some() => {
                use arcen_session::console_session::{
                    other_product_started, ConsoleNotice, ConsoleRefusal,
                };
                let notice: ConsoleNotice = if console_guest {
                    let Some(device) = crate::session::console::another_products_client().await else {
                        continue;
                    };
                    // Named as the launcher's own refusals of this desktop
                    // name it (#567).
                    let service = match console_joined.as_deref() {
                        Some(joined) => crate::session::console::session_fact(joined)
                            .await
                            .map(|fact| crate::session::console::foreign_service(&fact)),
                        None => None,
                    };
                    let notice = ConsoleNotice::naming(ConsoleRefusal::InUseOtherProduct, service);
                    let service = notice.service();
                    error!(
                        target: SESSION,
                        %device,
                        pam_service = service.and_then(|s| s.pam_service()).unwrap_or("unknown"),
                        unit = service.and_then(|s| s.unit()).unwrap_or("unknown"),
                        process = service.and_then(|s| s.process()).unwrap_or("unknown"),
                        "another remote-desktop product's client connected to this desktop; the attachment ends"
                    );
                    notice
                } else {
                    // An unreadable logind concludes nothing.
                    let Ok(sessions) = crate::session::console::read_sessions().await else {
                        continue;
                    };
                    let joined = console_joined.as_deref().unwrap_or("");
                    let Some(before) = foreign_before.as_deref() else {
                        foreign_before = Some(foreign_baseline(&sessions, joined));
                        continue;
                    };
                    if !other_product_started(&sessions, joined, before) {
                        continue;
                    }
                    error!(
                        target: SESSION,
                        "another remote-desktop product started its own desktop on the console; the attachment ends and the session is kept"
                    );
                    ConsoleRefusal::OtherProductStarted.into()
                };
                let reason = notice.deck_reason();
                if ctrl_tx
                    .send_required(close_with_reason(&reason), "console_taken_over_close")
                    .await
                {
                    let _ = ctrl_tx.barrier().await;
                }
                break SessionEndReason::ConsoleTakenOver;
            }
            event = async {
                match joined_input_watch.as_mut() {
                    Some(watch) => watch.next().await,
                    None => std::future::pending().await,
                }
            } => {
                match event {
                    super::joined_input::JoinedInputEvent::PenWithdrawn(gap) => {
                        // Tablet support stops and the pen works as a
                        // mouse; Native tablet ends through its own
                        // attachment.
                        if let Some(result) =
                            arcen_input::joined_input::pen_withdrawn_result(&tablet_mode_settled, &gap)
                        {
                            if let Ok(json) = serde_json::to_string(&result) {
                                ctrl_tx.send_best_effort(
                                    Message::Text(json),
                                    arcen_protocol::messages::TABLET_MODE_RESULT,
                                );
                            }
                        }
                    }
                    super::joined_input::JoinedInputEvent::End(reason) => {
                        // Fail safe: nothing reached another session; the
                        // desktop is handed back as on any detach.
                        warn!(target: INPUT, %reason, "joined console input could not be kept to the desktop; ending the attachment");
                        if ctrl_tx
                            .send_required(close_with_reason(&reason), "joined_input_lost_close")
                            .await
                        {
                            let _ = ctrl_tx.barrier().await;
                        }
                        break SessionEndReason::InputLost;
                    }
                }
            }
            loss = wait_for_input_loss(&mut input_status) => {
                // Input that can no longer reach the session would leave the
                // Deck typing into nothing; end the attachment and say why.
                warn!(target: INPUT, reason = %loss, "session input lost; ending the attachment");
                let reason = match loss {
                    crate::input::wayland::InjectorLoss::Superseded => {
                        "session input was taken by another connection"
                    }
                    _ => "session input could not be restored",
                };
                if ctrl_tx
                    .send_required(close_with_reason(reason), "input_lost_close")
                    .await
                {
                    let _ = ctrl_tx.barrier().await;
                }
                break SessionEndReason::InputLost;
            }
            r = &mut pump => {
                let reason = r.unwrap_or(SessionEndReason::MediaEnded);
                // A single capture epoch that ended on its own (capture
                // process died, its source was replaced) is restarted inside
                // this attachment, keyframe first; audio, microphone and input
                // keep running. A capture that keeps failing ends it.
                if reason != SessionEndReason::MediaEnded
                    || !matches!(capenc, Some(CapencHandle::Single(_)))
                {
                    debug!(target: MEDIA, "pump completed → teardown");
                    break reason;
                }
                queue.begin_generation();
                if let Some(session) = capenc.take() {
                    session.shutdown().await;
                }
                // Each try consumes one restart of the shared budget: a
                // replacement that fails to start or to deliver a keyframe
                // (a Wayland agent that has not yet replaced a closed stream,
                // or one still tearing down) is retried, not fatal, until
                // the budget is spent.
                let mut tries = 0_u32;
                let replaced = loop {
                    let attempt = match capture_restarts.on_epoch_ended(attachment_clock.elapsed()) {
                        arcen_media::video::CaptureRestartDecision::Restart { attempt } => attempt,
                        arcen_media::video::CaptureRestartDecision::Exhausted => {
                            // A desktop that ended meanwhile is reported as
                            // such, not as a failing capture.
                            let reason = match (wayland_now.as_ref(), session_lease) {
                                (Some(ready), Some(lease)) => wayland_capture_source(ready, lease)
                                    .await
                                    .err()
                                    .unwrap_or("video capture keeps failing on the host"),
                                (None, Some(lease)) if x11_desktop_ended(lease) => {
                                    DESKTOP_ENDED_REASON
                                }
                                _ => "video capture keeps failing on the host",
                            };
                            warn!(target: MEDIA, reason, "video capture could not be replaced; ending the attachment");
                            break Err(reason);
                        }
                    };
                    if tries > 0 {
                        tokio::time::sleep(CAPTURE_RETRY_DELAY).await;
                    }
                    tries += 1;
                    if let (None, Some(lease)) = (wayland_now.as_ref(), session_lease) {
                        if x11_desktop_ended(lease) {
                            warn!(target: MEDIA, "X11 desktop gone; ending the attachment");
                            break Err(DESKTOP_ENDED_REASON);
                        }
                    }
                    warn!(target: MEDIA, attempt, "video capture epoch ended; starting a replacement");
                    // A Wayland session's stream may have been replaced (new
                    // node, next generation); a desktop whose agent is gone
                    // has ended.
                    let epoch_ready = match (wayland_now.as_ref(), session_lease) {
                        (Some(ready), Some(lease)) => match wayland_capture_source(ready, lease).await {
                            Ok(current) => Some(current),
                            Err(reason) => {
                                warn!(target: MEDIA, reason, "Wayland desktop gone; ending the attachment");
                                break Err(reason);
                            }
                        },
                        _ => None,
                    };
                    let mut epoch_config = active_capenc_config.clone();
                    if let Some(ready) = epoch_ready.as_ref() {
                        let wide = match session_lease {
                            Some(lease) => {
                                wayland_wide_streams(
                                    epoch_config.bit_depth == arcen_media::BitDepth::Ten,
                                    ready,
                                    lease,
                                )
                                .await
                            }
                            None => None,
                        };
                        if let Some(execution) = epoch_config.execution.as_mut() {
                            follow_wayland_outputs(execution, ready, wide.as_deref());
                        }
                    }
                    let (mut session, plan) = match capenc::spawn(epoch_config.clone()).await {
                        Ok(spawned) => spawned,
                        Err(error) => {
                            warn!(target: CAPENC, %error, attempt, "replacement capture epoch failed to start");
                            continue;
                        }
                    };
                    if plan.width != current_plan.width
                        || plan.height != current_plan.height
                        || !resize_contract_matches(current_plan, plan)
                    {
                        session.shutdown().await;
                        warn!(target: CAPENC, attempt, "replacement capture epoch changed geometry or media contract");
                        continue;
                    }
                    match pump_replacement_epoch(&mut session, plan, &queue, mux_handle.clone(), &idr).await {
                        Ok(replacement_pump) => {
                            break Ok((session, replacement_pump, epoch_ready, epoch_config, attempt));
                        }
                        Err(()) => {
                            session.shutdown().await;
                        }
                    }
                };
                let (session, replacement_pump, epoch_ready, epoch_config, attempt) = match replaced {
                    Ok(replaced) => replaced,
                    Err(reason) => {
                        if ctrl_tx
                            .send_required(close_with_reason(reason), "capture_replacement_close")
                            .await
                        {
                            let _ = ctrl_tx.barrier().await;
                        }
                        break SessionEndReason::MediaEnded;
                    }
                };
                pump = replacement_pump;
                capenc = Some(CapencHandle::Single(session));
                follow_content_stats(&content_stats, capenc.as_ref());
                follow_pipeline_stats(&pipeline_stats, capenc.as_ref());
                speed_guard = speed_guard_for(capenc.as_ref(), &epoch_config);
                if let (Some(ready), Some(previous), Some(lease), Some(retarget)) = (
                    epoch_ready.as_ref(),
                    wayland_now.as_ref(),
                    session_lease,
                    wayland_retarget.as_ref(),
                ) {
                    if ready.generation != previous.generation {
                        let followed = crate::input::wayland::WaylandInputTarget::from_session(
                            ready,
                            lease.metadata.uid,
                            &lease.metadata.session_id,
                            lease.metadata.agent_pid,
                        )
                        .map_err(|error| error.to_string())
                        .and_then(|target| retarget.retarget(target).map_err(|error| error.to_string()));
                        if let Err(error) = followed {
                            warn!(target: INPUT, %error, "Wayland input could not follow the replaced stream");
                        }
                    }
                }
                if epoch_ready.is_some() {
                    wayland_now = epoch_ready;
                }
                active_capenc_config = epoch_config;
                if !queue.activate_generation() {
                    tracing::error!(target: MEDIA, "replacement generation lost its pinned recovery AU");
                    break SessionEndReason::MediaEnded;
                }
                info!(
                    target: MEDIA,
                    attempt,
                    generation = wayland_now.as_ref().map(|ready| ready.generation),
                    "video capture epoch replaced; streaming resumed with a keyframe"
                );
                continue;
            }
            verdict = next_speed_guard_verdict(&mut speed_guard), if speed_guard.is_some() => {
                speed_guard = None;
                let arcen_media::video::SpeedGuardVerdict::BelowFloor { encoded_fps, source_fps } = verdict else {
                    info!(
                        target: MEDIA,
                        "Speed held its floor on this host (runtime guard): delivered and encoded \
                         at Speed's rate while the content moved"
                    );
                    continue;
                };
                warn!(
                    target: MEDIA,
                    encoded_fps,
                    source_fps,
                    reason = arcen_media::video::AdmissionReason::SpeedRuntimeBelowFloor.token(),
                    "Speed encoded below its floor while the source delivered at Speed's rate; \
                     serving this attachment as Auto"
                );
                // Retire the Speed generation completely (as a resize does)
                // so no access unit of the old chain follows the Auto IDR.
                queue.begin_generation();
                pump.abort();
                let _ = (&mut pump).await;
                if !ctrl_tx.barrier().await {
                    break SessionEndReason::WriterEnded;
                }
                if let Some(session) = capenc.take() {
                    session.shutdown().await;
                }
                let mut epoch_config = active_capenc_config.clone();
                epoch_config.speed_runtime_shortfall = true;
                let replaced = match capenc::spawn(epoch_config.clone()).await {
                    Ok((mut session, plan)) => {
                        if plan.width != current_plan.width || plan.height != current_plan.height {
                            session.shutdown().await;
                            Err("the Auto capture changed geometry")
                        } else {
                            match pump_replacement_epoch(&mut session, plan, &queue, mux_handle.clone(), &idr).await {
                                Ok(replacement_pump) => Ok((session, plan, replacement_pump)),
                                Err(()) => {
                                    session.shutdown().await;
                                    Err("the Auto capture delivered no keyframe")
                                }
                            }
                        }
                    }
                    Err(error) => {
                        warn!(target: CAPENC, %error, "the Auto capture after a Speed shortfall failed to start");
                        Err("the Auto capture failed to start")
                    }
                };
                let (session, plan, replacement_pump) = match replaced {
                    Ok(replaced) => replaced,
                    Err(reason) => {
                        warn!(target: MEDIA, reason, "Speed could not be replaced by Auto; ending the attachment");
                        if ctrl_tx
                            .send_required(close_with_reason("video capture could not continue after Speed fell below its floor"), "speed_guard_close")
                            .await
                        {
                            let _ = ctrl_tx.barrier().await;
                        }
                        break SessionEndReason::MediaEnded;
                    }
                };
                pump = replacement_pump;
                let served = served_pipeline_from_admission(session.capture_admission().and_then(|notice| notice.served()?.epoch()), || {
                    arcen_protocol::messages::ServedStreamPipeline::Auto
                });
                capenc = Some(CapencHandle::Single(session));
                follow_content_stats(&content_stats, capenc.as_ref());
                follow_pipeline_stats(&pipeline_stats, capenc.as_ref());
                current_plan = plan;
                active_capenc_config = epoch_config;
                if !queue.activate_generation() {
                    tracing::error!(target: MEDIA, "the Auto generation lost its pinned recovery AU");
                    break SessionEndReason::MediaEnded;
                }
                let message = arcen_protocol::messages::ServedPipelineMsg::new(
                    served.clone(),
                    "hardware",
                    Some(arcen_media::video::AdmissionReason::SpeedRuntimeBelowFloor.token().to_owned()),
                );
                match serde_json::to_string(&message) {
                    Ok(text) => {
                        if !ctrl_tx.send_required(Message::Text(text.into()), "served_pipeline").await {
                            warn!(target: MEDIA, "the Deck could not be told Speed is now served as Auto");
                        }
                    }
                    Err(error) => warn!(target: MEDIA, %error, "served_pipeline could not be encoded"),
                }
                info!(
                    target: MEDIA,
                    served = served.token(),
                    fps = current_plan.fps,
                    reason = arcen_media::video::AdmissionReason::SpeedRuntimeBelowFloor.token(),
                    "Speed is served as Auto for the rest of this attachment; streaming resumed with a keyframe"
                );
                continue;
            }
            r = &mut sender => {
                debug!(target: NET, "sender completed → teardown");
                break r.unwrap_or(SessionEndReason::WriterEnded);
            }
            r = &mut dispatcher => {
                debug!(target: NET, "dispatcher completed → teardown");
                break r.unwrap_or(SessionEndReason::TransportError);
            }
            _ = receive_owner_command(owner_commands.as_deref_mut()) => {
                debug!(target: SESSION, "resume owner command ended active attachment");
                break SessionEndReason::HostShutdown;
            }
            ended = lanes.wait_ended() => {
                debug!(target: NET, reason = ended.token(), "lane attachment ended → teardown");
                break SessionEndReason::TransportError;
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    debug!(target: SESSION, "service shutdown ended active attachment");
                    break SessionEndReason::HostShutdown;
                }
            }
            changed = resize_rx.changed(), if resize_open => {
                if changed.is_err() {
                    // Dispatcher ended; its completion branch reports why.
                    resize_open = false;
                    continue;
                }
                // Rate limit: at most one applied resize per second. The
                // watch holds only the latest request, so waiting here
                // naturally coalesces resize storms.
                if let Some(last) = last_resize_apply {
                    let since = last.elapsed();
                    if since < RESIZE_MIN_INTERVAL {
                        tokio::time::sleep(RESIZE_MIN_INTERVAL - since).await;
                    }
                }
                let request = resize_rx.borrow_and_update().clone();
                let Some(request) = request else { continue };
                let resolution = match nvctrl::requested_resolution(request.width, request.height)
                    .ok()
                    .flatten()
                    .and_then(|resolution| {
                        resize_target(
                            resolution.width,
                            resolution.height,
                            current_plan.backend == EncoderBackend::OpenH264,
                            wayland_resizable,
                            wayland_now.is_none()
                                && arcen_capenc::linux_capture_is_host_converted(
                                    current_plan.video.bit_depth,
                                ),
                        )
                    })
                    .and_then(|(width, height)| nvctrl::Resolution::new(width, height).ok())
                {
                    Some(resolution) => {
                        if (resolution.width, resolution.height) != (request.width, request.height)
                        {
                            info!(
                                target: DISPLAY,
                                requested_w = request.width,
                                requested_h = request.height,
                                served_w = resolution.width,
                                served_h = resolution.height,
                                "display_update fitted to the encoder's and capture path's limits"
                            );
                        }
                        resolution
                    }
                    _ => {
                        warn!(
                            target: DISPLAY,
                            width = request.width,
                            height = request.height,
                            "rejected invalid display_update resolution"
                        );
                        send_display_update_result(
                            &ctrl_tx,
                            request.sequence,
                            false,
                            current_plan.width,
                            current_plan.height,
                            "invalid resolution",
                        );
                        continue;
                    }
                };
                if resolution.width == current_plan.width
                    && resolution.height == current_plan.height
                {
                    if !send_authoritative_display_update_result(
                        &ctrl_tx,
                        request.sequence,
                        current_plan.width,
                        current_plan.height,
                    )
                    .await
                    {
                        break SessionEndReason::WriterEnded;
                    }
                    continue;
                }
                if let (true, Some(ready), Some(lease)) =
                    (wayland_resizable, wayland_now.clone(), session_lease)
                {
                    if refused_resize_sizes.refuses(resolution.width, resolution.height) {
                        send_display_update_result(
                            &ctrl_tx,
                            request.sequence,
                            false,
                            current_plan.width,
                            current_plan.height,
                            arcen_media::video::RESIZE_SIZE_REFUSED_REASON,
                        );
                        continue;
                    }
                    // What the epoch being replaced served: a resize never
                    // upgrades a served contract (Speed only from evidence
                    // at session start), and may only downgrade Speed.
                    let served_before = capenc
                        .as_ref()
                        .and_then(CapencHandle::admitted_epoch)
                        .map(|epoch| epoch.pipeline);
                    let Some(concrete_encoder) = concrete_encoder_for(current_plan) else {
                        send_display_update_result(
                            &ctrl_tx,
                            request.sequence,
                            false,
                            current_plan.width,
                            current_plan.height,
                            "active backend cannot be recreated on Linux",
                        );
                        continue;
                    };
                    let refresh_hz = ready.outputs.first().map_or(60, |output| output.refresh_hz);
                    let resize_density = lease
                        .metadata
                        .requested_outputs
                        .as_ref()
                        .and_then(|outputs| outputs.first())
                        .map(|output| output.density)
                        .unwrap_or_default();
                    info!(
                        target: DISPLAY,
                        sequence = request.sequence,
                        width = resolution.width,
                        height = resolution.height,
                        refresh_hz,
                        generation = ready.generation.saturating_add(1),
                        reason = %request.reason,
                        "mid-session Wayland output resize begin"
                    );
                    // The stream is renegotiated only while no capture epoch
                    // consumes it: retire the old generation first.
                    queue.begin_generation();
                    pump.abort();
                    let _ = (&mut pump).await;
                    if !ctrl_tx.barrier().await {
                        break SessionEndReason::WriterEnded;
                    }
                    if let Some(session) = capenc.take() {
                        session.shutdown().await;
                    }
                    // A resized epoch that cannot take over puts the output
                    // back at the size this attachment streamed at and
                    // streams on there (shared `resize_recovery`); a resize
                    // never ends the user's session.
                    let previous_size = (current_plan.width, current_plan.height);
                    let mut target = (resolution.width, resolution.height);
                    let mut live = ready.clone();
                    let mut restored_after: Option<arcen_media::video::ResizeFailure> = None;
                    let outcome = loop {
                        let configured = crate::session::wayland::output_client::configure(
                            &live,
                            lease.metadata.uid,
                            lease.metadata.agent_pid,
                            live.generation.saturating_add(1),
                            vec![crate::session::wayland::OutputPlacement {
                                width: target.0,
                                height: target.1,
                                refresh_hz,
                                x: 0,
                                y: 0,
                                // The display a window is resized on keeps its
                                // density (and so the output its UI scale).
                                width_mm: resize_density.width_mm,
                                height_mm: resize_density.height_mm,
                                logical_width: 0,
                            }],
                        )
                        .await;
                        // A refused transaction left the previous output in
                        // place; the replacement epoch then captures that one.
                        // The epoch that follows captures what the agent says is
                        // live: the resized output, or what a refused transaction
                        // kept (its reply, or a fresh `hello` when the exchange
                        // itself failed). Never assume the previous facts.
                        let (epoch_ready, refusal) = match configured {
                            Ok(reply) => (live.with_outputs(&reply), None),
                            Err(crate::session::wayland::output_client::OutputClientError::Refused {
                                reason,
                                live: kept,
                            }) => {
                                warn!(target: DISPLAY, %reason, generation = kept.generation, "Wayland output resize refused; the live output is kept");
                                (live.with_outputs(&kept), Some(format!("output resize failed: {reason}")))
                            }
                            Err(error) => {
                                warn!(target: DISPLAY, %error, "Wayland output resize exchange failed; reading the live output");
                                match crate::session::wayland::output_client::current(
                                    &live,
                                    lease.metadata.uid,
                                    lease.metadata.agent_pid,
                                )
                                .await
                                {
                                    Ok(kept) => (
                                        live.with_outputs(&kept),
                                        Some(format!("output resize failed: {error}")),
                                    ),
                                    Err(error) => {
                                        warn!(target: DISPLAY, %error, "Wayland session outputs unreadable after a resize; ending session media");
                                        break Err("the desktop's displays could not be read on the host");
                                    }
                                }
                            }
                        };
                        let epoch: Result<_, arcen_media::video::ResizeFailure> = 'epoch: {
                            use arcen_media::video::ResizeFailure;
                            let Some(stream) = epoch_ready.streams.first().cloned() else {
                                break 'epoch Err(ResizeFailure::NoStream);
                            };
                            let mut resize_config = active_capenc_config.clone();
                            let wide = wayland_wide_streams(
                                resize_config.bit_depth == arcen_media::BitDepth::Ten,
                                &epoch_ready,
                                lease,
                            )
                            .await;
                            if let Some(execution) = resize_config.execution.as_mut() {
                                follow_wayland_outputs(execution, &epoch_ready, wide.as_deref());
                            }
                            resize_config.width = stream.width;
                            resize_config.height = stream.height;
                            resize_config.encoder = concrete_encoder;
                            let rates = cfg.wayland_speed_capture_rates(
                                resize_config.execution.as_ref(),
                                resize_config.width,
                                resize_config.height,
                            );
                            resize_config.apply_resized_epoch_evidence(
                                served_before,
                                current_plan.fps,
                                rates,
                            );
                            let (mut session, plan) = match capenc::spawn(resize_config.clone()).await {
                                Ok(spawned) => spawned,
                                Err(error) => {
                                    warn!(
                                        target: CAPENC,
                                        %error,
                                        "capenc after a Wayland output resize failed"
                                    );
                                    break 'epoch Err(ResizeFailure::CaptureFailedToStart);
                                }
                            };
                            let served_after = session
                                .capture_admission()
                                .and_then(|notice| notice.served()?.epoch())
                                .map(|epoch| epoch.pipeline);
                            let downgrade_reason = session.capture_admission().and_then(|notice| {
                                match notice.admission {
                                    arcen_media::video::PresetAdmission::Downgrade { reason, .. } => {
                                        Some(reason.token())
                                    }
                                    _ => None,
                                }
                            });
                            if plan.width != stream.width
                                || plan.height != stream.height
                                || !resize_keeps_contract(current_plan, plan, served_before, served_after)
                            {
                                session.shutdown().await;
                                warn!(
                                    target: CAPENC,
                                    current_fps = current_plan.fps,
                                    replacement_fps = plan.fps,
                                    downgrade_reason,
                                    "replacement READY changed geometry or active media contract"
                                );
                                break 'epoch Err(ResizeFailure::ContractChanged);
                            }
                            match pump_replacement_epoch(&mut session, plan, &queue, mux_handle.clone(), &idr).await {
                                Ok(replacement_pump) => Ok((
                                    session,
                                    plan,
                                    replacement_pump,
                                    resize_config,
                                    served_after,
                                    downgrade_reason,
                                )),
                                Err(()) => {
                                    session.shutdown().await;
                                    Err(ResizeFailure::NoKeyframe)
                                }
                            }
                        };
                        match epoch {
                            Ok(epoch) => break Ok((epoch, epoch_ready, refusal)),
                            Err(failure) => {
                                queue.begin_generation();
                                refused_resize_sizes.remember(resolution.width, resolution.height);
                                match arcen_media::video::resize_recovery(restored_after.is_some()) {
                                    arcen_media::video::ResizeRecovery::RestorePrevious => {
                                        warn!(
                                            target: DISPLAY,
                                            reason = failure.token(),
                                            width = previous_size.0,
                                            height = previous_size.1,
                                            "the resized output could not be served; restoring the size this attachment streamed at"
                                        );
                                        restored_after = Some(failure);
                                        target = previous_size;
                                        live = epoch_ready;
                                    }
                                    arcen_media::video::ResizeRecovery::EndAttachment => {
                                        warn!(
                                            target: DISPLAY,
                                            reason = failure.token(),
                                            "the restored output could not be served either; ending the attachment (the desktop is kept)"
                                        );
                                        break Err(failure.deck_reason());
                                    }
                                }
                            }
                        }
                    };
                    let (
                        (session, plan, replacement_pump, resize_config, served_after, downgrade_reason),
                        epoch_ready,
                        refusal,
                    ) = match outcome {
                        Ok(served) => served,
                        Err(reason) => {
                            if ctrl_tx
                                .send_required(close_with_reason(reason), "wayland_resize_close")
                                .await
                            {
                                let _ = ctrl_tx.barrier().await;
                            }
                            break SessionEndReason::MediaEnded;
                        }
                    };
                    pump = replacement_pump;
                    capenc = Some(CapencHandle::Single(session));
                    follow_content_stats(&content_stats, capenc.as_ref());
                    follow_pipeline_stats(&pipeline_stats, capenc.as_ref());
                    speed_guard = speed_guard_for(capenc.as_ref(), &resize_config);
                    if served_before != served_after {
                        // Speed at a size this host has no evidence for:
                        // served as Auto from here, and the Deck is told.
                        let reason = downgrade_reason.unwrap_or("speed_not_qualified_at_size");
                        warn!(
                            target: MEDIA,
                            width = plan.width,
                            height = plan.height,
                            reason,
                            "Speed has no evidence at the resized output; serving this attachment as Auto"
                        );
                        crate::session::wayland::note_unqualified_speed_display(
                            &cfg.wayland_qualification_target,
                            plan.width,
                            plan.height,
                            refresh_hz,
                            arcen_session::wayland_qualification::QUALIFY_CODECS[0],
                        );
                        let message = arcen_protocol::messages::ServedPipelineMsg::new(
                            arcen_protocol::messages::ServedStreamPipeline::Auto,
                            "hardware",
                            Some(reason.to_owned()),
                        );
                        if let Ok(text) = serde_json::to_string(&message) {
                            if !ctrl_tx
                                .send_required(Message::Text(text.into()), "served_pipeline")
                                .await
                            {
                                break SessionEndReason::WriterEnded;
                            }
                        }
                    }
                    // Input follows the new generation before the Deck learns
                    // the new size from the result below.
                    if epoch_ready.generation != ready.generation {
                        if let Some(retarget) = wayland_retarget.as_ref() {
                            let successor = crate::input::wayland::WaylandInputTarget::from_session(
                                &epoch_ready,
                                lease.metadata.uid,
                                &lease.metadata.session_id,
                                lease.metadata.agent_pid,
                            );
                            if let Err(error) = successor.map_err(|error| error.to_string()).and_then(
                                |successor| retarget.retarget(successor).map_err(|error| error.to_string()),
                            ) {
                                warn!(target: INPUT, %error, "Wayland input could not follow the resized output");
                            }
                        }
                    }
                    let refusal = restored_after
                        .map(|failure| failure.deck_reason().to_owned())
                        .or(refusal);
                    let written = match refusal.as_deref() {
                        None => {
                            send_authoritative_display_update_result(
                                &ctrl_tx,
                                request.sequence,
                                plan.width,
                                plan.height,
                            )
                            .await
                        }
                        Some(reason) => {
                            send_display_update_result(
                                &ctrl_tx,
                                request.sequence,
                                false,
                                plan.width,
                                plan.height,
                                reason,
                            );
                            true
                        }
                    };
                    if !written {
                        break SessionEndReason::WriterEnded;
                    }
                    current_plan = plan;
                    active_capenc_config = resize_config;
                    wayland_now = Some(epoch_ready);
                    if !queue.activate_generation() {
                        tracing::error!(
                            target: MEDIA,
                            "replacement generation lost its pinned recovery AU"
                        );
                        break SessionEndReason::MediaEnded;
                    }
                    last_resize_apply = Some(Instant::now());
                    info!(
                        target: DISPLAY,
                        width = current_plan.width,
                        height = current_plan.height,
                        generation = wayland_now.as_ref().map_or(0, |ready| ready.generation),
                        accepted = refusal.is_none(),
                        "mid-session Wayland output resize generation activated"
                    );
                    continue;
                }
                let Some(display_resources) = display.as_mut() else {
                    send_display_update_result(
                        &ctrl_tx,
                        request.sequence,
                        false,
                        current_plan.width,
                        current_plan.height,
                        "no display control",
                    );
                    continue;
                };
                let Some(concrete_encoder) = concrete_encoder_for(current_plan) else {
                    send_display_update_result(
                        &ctrl_tx,
                        request.sequence,
                        false,
                        current_plan.width,
                        current_plan.height,
                        "active backend cannot be recreated on Linux",
                    );
                    continue;
                };
                info!(
                    target: DISPLAY,
                    sequence = request.sequence,
                    width = resolution.width,
                    height = resolution.height,
                    reason = %request.reason,
                    "mid-session stream resize begin"
                );
                // Freeze and clear the old generation before waiting for the
                // writer. Once the barrier completes, no old-size AU is queued
                // or in flight.
                queue.begin_generation();
                pump.abort();
                let _ = (&mut pump).await;
                if !ctrl_tx.barrier().await {
                    break SessionEndReason::WriterEnded;
                }
                if let Some(session) = capenc.take() {
                    session.shutdown().await;
                }

                // Borrowed capture/mapping state is gone before the X screen is
                // retargeted. Failure is terminal because the old media
                // generation has already been retired.
                match display_resources.reassign(resolution).await {
                    Ok(()) => {}
                    Err(error) => {
                        warn!(
                            target: DISPLAY,
                            %error,
                            "mid-session display retarget failed"
                        );
                        send_display_update_result(
                            &ctrl_tx,
                            request.sequence,
                            false,
                            current_plan.width,
                            current_plan.height,
                            &format!("display retarget failed: {error}"),
                        );
                        break SessionEndReason::MediaEnded;
                    }
                }

                // Pin the concrete backend resolved for this attachment. Auto
                // fallback is legal only before hello, never during resize.
                let mut resize_config = active_capenc_config.clone();
                resize_config.width = resolution.width;
                resize_config.height = resolution.height;
                resize_config.encoder = concrete_encoder;
                resize_config.capture_rates_by_codec = cfg.wayland_speed_capture_rates(
                    resize_config.execution.as_ref(),
                    resize_config.width,
                    resize_config.height,
                );
                let (mut session, plan) = match capenc::spawn(resize_config.clone()).await {
                    Ok(spawned) => spawned,
                    Err(error) => {
                        warn!(
                            target: CAPENC,
                            %error,
                            "capenc respawn after resize failed; retrying pinned media contract"
                        );
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        match capenc::spawn(resize_config.clone()).await {
                            Ok(spawned) => {
                                info!(
                                    target: CAPENC,
                                    "capenc retry after resize failure succeeded"
                                );
                                spawned
                            }
                            Err(retry_error) => {
                                warn!(
                                    target: CAPENC,
                                    error = %retry_error,
                                    "capenc retry after resize failed — ending session media"
                                );
                                break SessionEndReason::MediaEnded;
                            }
                        }
                    }
                };
                if plan.width != resolution.width
                    || plan.height != resolution.height
                    || !resize_contract_matches(current_plan, plan)
                {
                    session.shutdown().await;
                    warn!(
                        target: CAPENC,
                        "replacement READY changed geometry or active media contract"
                    );
                    break SessionEndReason::MediaEnded;
                }

                // Every IdrRequester clone (FrameQueue backpressure,
                // dispatcher full-frame requests) follows the new child.
                idr.retarget(&session);
                let frames = session
                    .take_frames()
                    .expect("fresh capenc frames receiver available");
                let (keyframe_ready, keyframe_wait) = oneshot::channel();
                pump = spawn_frame_pump(
                    plan,
                    frames,
                    queue.clone(),
                    Some(keyframe_ready),
                    0,
                    0,
                    0,
                    mux_handle.clone(),
                );
                idr.request();
                if !matches!(
                    tokio::time::timeout(Duration::from_secs(10), keyframe_wait).await,
                    Ok(Ok(()))
                ) {
                    session.shutdown().await;
                    warn!(target: MEDIA, "replacement media generation did not produce an IDR");
                    break SessionEndReason::MediaEnded;
                }
                capenc = Some(CapencHandle::Single(session));
                follow_content_stats(&content_stats, capenc.as_ref());
                follow_pipeline_stats(&pipeline_stats, capenc.as_ref());
                speed_guard = speed_guard_for(capenc.as_ref(), &resize_config);

                // Keep the replacement IDR paused until the accepted result is
                // physically written. Deck updates display/input geometry from
                // this control before it can observe a new-size AU.
                if !send_authoritative_display_update_result(
                    &ctrl_tx,
                    request.sequence,
                    plan.width,
                    plan.height,
                )
                .await
                {
                    break SessionEndReason::WriterEnded;
                }
                current_plan = plan;
                active_capenc_config = resize_config;
                if !queue.activate_generation() {
                    tracing::error!(
                        target: MEDIA,
                        "replacement generation lost its pinned recovery AU"
                    );
                    break SessionEndReason::MediaEnded;
                }
                last_resize_apply = Some(Instant::now());
                info!(
                    target: DISPLAY,
                    width = current_plan.width,
                    height = current_plan.height,
                    "mid-session stream resize generation activated"
                );
            }
        }
    };
    let end_reason = during_service_stop(end_reason, *shutdown.borrow());
    let transport_loss_observed_at = if resumable_transport_loss(end_reason) {
        loss_clock
            .as_ref()
            .map(|registry| registry.resume().monotonic_now())
    } else {
        None
    };

    queue.close(); // wake sender to drain & exit
    if let Some(mux) = &mux_handle {
        // Multi-monitor atomic teardown: no matter which half of the
        // `select!` loop above ended it (primary pump, sender, dispatcher,
        // owner command, shutdown, or a failed resize), no further frame
        // may be emitted for *any* monitor once we reach here. Discard any
        // frames already buffered in any monitor's queue — including the
        // primary's — rather than letting the legacy single-queue
        // drain-then-close behavior (just applied to `queue` above) leak
        // one more frame out for a monitor whose pipeline already ended.
        mux.close_and_clear_all();
    }
    audio_queue.close();
    clipboard_queue.close();
    drop(ctrl_tx);
    if let Some(agent) = microphone_agent.take() {
        shutdown_microphone_agent(agent).await;
    }
    if let Some(session) = capenc.take() {
        session.shutdown().await; // stop child → frames_rx closes → pump exits
    }
    if let Some(audio) = audio_runtime.lock().await.take() {
        audio.shutdown().await;
    }
    pump.abort();
    sender.abort();
    for task in &lane_readers {
        task.abort();
    }
    abort_and_reap_if_pending(&mut dispatcher).await;
    // Held keys, buttons and pen state never outlive the attachment.
    if let Some(controller) = lock_recover(&input_controller).as_mut() {
        let _ = controller.reset_held();
    }
    lanes.end(arcen_transport::lanes::LaneEndReason::Closed);
    if !microphone_transport_summary_reported.swap(true, Ordering::AcqRel) {
        microphone_transport_telemetry.try_snapshot(
            lock_recover(&microphone_transport_stats).total(),
            true,
            microphone_transport_started_at.elapsed(),
            microphone_stop_reason(end_reason),
        );
    }

    // Abort AND await: a bare `abort()` only requests cancellation, and does
    // not guarantee the task has actually stopped before this function
    // continues to the terminal SESSION_END/final-telemetry emission below.
    // Awaiting the (now-aborted) handle guarantees no health-tick emission
    // can race with or follow SESSION_END.
    if let Some(task) = rate_task.take() {
        task.abort();
    }
    health.abort();
    let _ = health.await;
    if let Some(process) = clipboard_process.take() {
        process.shutdown().await;
    }

    let session_end_client_network = lock_recover(&session_health)
        .client()
        .and_then(|telemetry| telemetry.network.as_ref())
        .cloned();
    let session_summary = arcen_telemetry::SessionSummary {
        monitors_requested,
        monitors_served,
        text_commits: input_stats.as_ref().map(|stats| stats.text_commits()),
        caps_lock_used: input_stats.as_ref().map(|stats| stats.caps_lock_used()),
        worst_health: lock_recover(&session_health).worst_committed(),
        ..arcen_telemetry::SessionSummary::default()
    }
    .with_deck(deck_product.as_deref(), deck_version.as_deref());
    emit_session_end_or_interrupted(
        emitter,
        session_log_id,
        end_reason,
        session_started_at.elapsed(),
        queue.frames_sent(),
        queue.frames_dropped(),
        session_user.as_deref(),
        Some(remote_host),
        session_end_client_network.as_ref(),
        &session_summary,
    );
    let audio_stats = audio_stats
        .read()
        .expect("audio stats lock poisoned")
        .clone();

    info!(
        target: SESSION,
        ?end_reason,
        frames_sent = queue.frames_sent(),
        frames_dropped = queue.frames_dropped(),
        audio_frames_dequeued = audio_queue.sent(),
        audio_frames_dropped = audio_queue.dropped(),
        audio_frames_sent = audio_metrics.wire_frames_sent(),
        audio_bytes_sent = audio_metrics.wire_bytes_sent(),
        audio_encode_failures = audio_metrics.encode_failures(),
        audio_frames_captured = audio_stats
            .as_ref()
            .map_or(0, |stats| stats.captured_frames()),
        audio_restarts = audio_stats.as_ref().map_or(0, |stats| stats.restarts()),
        audio_restart_failures = audio_stats
            .as_ref()
            .map_or(0, |stats| stats.restart_failures()),
        audio_capture_gaps = audio_stats
            .as_ref()
            .map_or(0, |stats| stats.capture_gaps()),
        audio_idle_periods = audio_stats.as_ref().map_or(0, |stats| stats.idle_periods()),
        audio_termination_failures = audio_stats
            .as_ref()
            .map_or(0, |stats| stats.termination_failures()),
        key_events = input_stats.as_ref().map_or(0, |stats| stats.key_events()),
        mouse_moves = input_stats.as_ref().map_or(0, |stats| stats.mouse_moves()),
        mouse_buttons = input_stats.as_ref().map_or(0, |stats| stats.mouse_buttons()),
        scroll_events = input_stats.as_ref().map_or(0, |stats| stats.scroll_events()),
        pen_events = input_stats.as_ref().map_or(0, |stats| stats.pen_events()),
        input_resets = input_stats.as_ref().map_or(0, |stats| stats.resets()),
        unmapped_keys = input_stats.as_ref().map_or(0, |stats| stats.unmapped_keys()),
        input_unavailable_drops = input_stats
            .as_ref()
            .map_or(0, |stats| stats.unavailable_drops()),
        "session ended"
    );
    AttachmentEnd {
        reason: end_reason,
        transport_loss_observed_at,
        reached_usable: true,
    }
}

async fn abort_and_reap_if_pending<T>(handle: &mut tokio::task::JoinHandle<T>) {
    if handle.is_finished() {
        return;
    }
    handle.abort();
    let _ = handle.await;
}

async fn receive_owner_command(
    commands: Option<&mut mpsc::UnboundedReceiver<OwnerCommand>>,
) -> Option<OwnerCommand> {
    match commands {
        Some(commands) => commands.recv().await,
        None => std::future::pending().await,
    }
}

/// One validated mid-session resize request, dispatcher → supervisor.
#[derive(Clone, Debug)]
struct ResizeRequest {
    sequence: u64,
    width: u32,
    height: u32,
    reason: String,
}

/// Parse a `display_update` control message; `None` for any other type.
fn parse_display_update(text: &str) -> Option<DisplayUpdateMsg> {
    let update: DisplayUpdateMsg = serde_json::from_str(text).ok()?;
    (update.msg_type == DISPLAY_UPDATE).then_some(update)
}

fn display_update_rejection_message(mode: auth::SessionDisplayMode) -> &'static str {
    match mode {
        auth::SessionDisplayMode::Windowed => "resize not supported for this session",
        auth::SessionDisplayMode::SinglePrimary | auth::SessionDisplayMode::MatchLayout => {
            "display mode is pinned to the negotiated client monitor size; choose Windowed in Deck Settings → Displays to resize the stream"
        }
    }
}

/// Answer a `display_update` with the size actually streaming. Best-effort:
/// a full control channel drops the ack and the client's fit tracker
/// self-resyncs against the received frame size.
fn send_display_update_result(
    ctrl: &ControlSender,
    sequence: u64,
    accepted: bool,
    width: u32,
    height: u32,
    message: &str,
) {
    let result = DisplayUpdateResultMsg {
        sequence,
        accepted,
        width,
        height,
        message: message.to_string(),
        ..DisplayUpdateResultMsg::default()
    };
    if let Ok(json) = serde_json::to_string(&result) {
        ctrl.send_best_effort(Message::Text(json), "display_update_result");
    }
}

async fn send_authoritative_display_update_result(
    ctrl: &ControlSender,
    sequence: u64,
    width: u32,
    height: u32,
) -> bool {
    let Some(json) = authoritative_display_update_result_json(sequence, width, height) else {
        return false;
    };
    ctrl.send_required_with_timeout(
        Message::Text(json),
        "display_update_result",
        CRITICAL_CONTROL_TIMEOUT,
    )
    .await
        && ctrl.barrier().await
}

fn authoritative_display_update_result_json(
    sequence: u64,
    width: u32,
    height: u32,
) -> Option<String> {
    let result = DisplayUpdateResultMsg {
        sequence,
        accepted: true,
        width,
        height,
        ..DisplayUpdateResultMsg::default()
    };
    serde_json::to_string(&result).ok()
}

/// The host-side reason for a refused Native tablet request in an admitted
/// session: the administrator has not enabled it (`usb.native_tablet`), or
/// the virtual host controller is missing. `None` when the reason does not
/// fit the wire bound: the generic one stays.
fn usb_hard_host_reason(
    requested: TabletModeMsg,
    accepted: bool,
    session_admitted: bool,
    runtime_refusal: Option<&str>,
) -> Option<TabletModeReason> {
    let refusal = runtime_refusal?;
    if requested != TabletModeMsg::UsbTabletBridge || accepted || !session_admitted {
        return None;
    }
    TabletModeReason::try_from(format!(
        "{}. Use Tablet support instead.",
        refusal.trim_end_matches('.')
    ))
    .ok()
}

/// The specific reason for a refused Native tablet request on a host that has
/// the USB backend and admits the session: the device is absent or refused.
///
/// A Deck that captured nothing advertises `usb_hard_v1: false`, so this does
/// not depend on that flag; otherwise an absent tablet was reported as a
/// missing host backend. `None` keeps the host reason
/// ([`usb_hard_host_reason`]) or the generic one.
fn usb_hard_device_reason(
    client_hello: &ClientHelloMsg,
    device_refusal: Option<&str>,
    tablet_mode_accepted: bool,
    session_admitted: bool,
    runtime_available: bool,
) -> Option<TabletModeReason> {
    let refusal = device_refusal?;
    (client_hello.tablet_mode_requested == TabletModeMsg::UsbTabletBridge
        && !tablet_mode_accepted
        && session_admitted
        && runtime_available)
        .then(|| {
            TabletModeReason::try_from(format!(
                "Native tablet (USB bridged) refused: {refusal}. Use Tablet support instead."
            ))
            .unwrap_or_default()
        })
}

fn resolve_linux_tablet_mode_result(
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
                "local termination unavailable: host pen backend did not initialize"
            }
            TabletModeMsg::UsbTabletBridge => {
                "Native tablet (USB bridged) is unavailable on this Linux host: it needs the USB virtualization backend and a host driver for the tablet. Use Tablet support instead: it needs no host driver and works over any network."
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

/// Posts what a joined console's Native tablet step read through the
/// session's typed pen device, then sends its USB frames and any ending
/// notice to the Deck, in order.
///
/// # Errors
///
/// When the USB writer is gone (the attachment is ending).
async fn deliver_joined_pen(
    output: arcen_input::bridged_pen::NativeTabletOutput,
    usb_out: &mpsc::Sender<arcen_protocol::lanes::SessionRecord>,
    ctrl: &ControlSender,
    input: &Mutex<Option<PierInput>>,
) -> Result<(), ()> {
    super::joined_pen::log_output(&output);
    if !output.pens.is_empty() {
        let mut input = lock_recover(input);
        match input.as_mut() {
            Some(input) => {
                for pen in &output.pens {
                    if let Err(error) = input.pen_event(pen) {
                        debug!(target: INPUT, %error, "Native tablet pen event not posted");
                    }
                }
            }
            None => {
                debug!(target: INPUT, "Native tablet pen events dropped: input backend disabled")
            }
        }
    }
    for frame in output.frames {
        usb_out
            .send(arcen_protocol::lanes::SessionRecord::Binary(frame))
            .await
            .map_err(|_| ())?;
    }
    if let Some(notice) = output.notice {
        ctrl.send_best_effort(
            Message::Text(notice),
            arcen_protocol::messages::TABLET_MODE_RESULT,
        );
    }
    Ok(())
}

/// The tablet-mode result telling the Deck that Native tablet (requested as
/// the USB bridge) is not, or no longer, active: mouse compatibility with the
/// reason, and `reconnect_required`, which the Deck's consistency check
/// demands for every unaccepted bridge request.
fn usb_bridge_ended(result: &TabletModeResultMsg, reason: &str) -> TabletModeResultMsg {
    let mut ended = result.clone();
    ended.accepted = false;
    ended.active = TabletModeMsg::DisabledMouseCompat;
    ended.reconnect_required = ended.requested == TabletModeMsg::UsbTabletBridge;
    ended.reason = TabletModeReason::try_from(reason.to_owned())
        .ok()
        .filter(|reason| !reason.as_str().is_empty())
        .unwrap_or_else(|| {
            TabletModeReason::try_from("Native tablet stopped on the host".to_owned())
                .unwrap_or_default()
        });
    ended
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

fn concrete_encoder_for(plan: ResolvedMediaPlan) -> Option<EncoderRequest> {
    match plan.backend {
        EncoderBackend::NativeNvenc => Some(EncoderRequest::NativeNvenc),
        EncoderBackend::OpenH264 => Some(EncoderRequest::SoftwareH264),
        // Neither can be opened on this host: Media Foundation is Windows and
        // VideoToolbox is macOS. Both are in the shared vocabulary because
        // another Pier reports them, and neither is a request this one can
        // turn into a concrete encoder.
        EncoderBackend::MediaFoundationHardware | EncoderBackend::VideoToolbox => None,
        EncoderBackend::Rav1e => Some(EncoderRequest::SoftwareAv1),
    }
}

fn served_pipeline_contract_for_quality(
    requested_pipeline: Option<arcen_media::video::PipelineId>,
    media_plan: ResolvedMediaPlan,
    current_priority: arcen_media::video::MotionPriority,
    aggregate_backend: Option<arcen_media::video::AcceleratorClass>,
    exact_or_admin_override: bool,
) -> Option<arcen_media::video::PipelineContract> {
    requested_pipeline.and_then(|_| {
        let served = arcen_media::video::served_pipeline(
            requested_pipeline,
            media_plan.video,
            media_plan.fps,
            current_priority,
            arcen_media::video::ServedPipelineContext {
                backend: aggregate_backend,
                exact_or_admin_override,
            },
        );
        arcen_media::video::PipelineId::from_served_wire(&served)
            .map(arcen_media::video::pipeline_contract)
    })
}

/// Whether a resized epoch keeps the attachment's contract: only geometry
/// changes, except that an epoch served as Speed may come back served as
/// Auto (its frame rate with it) when the new size has no Speed evidence. A
/// resize never upgrades.
fn resize_keeps_contract(
    current: ResolvedMediaPlan,
    candidate: ResolvedMediaPlan,
    served_before: Option<arcen_media::video::PipelineId>,
    served_after: Option<arcen_media::video::PipelineId>,
) -> bool {
    use arcen_media::video::PipelineId;
    match (served_before, served_after) {
        (before, after) if before == after => resize_contract_matches(current, candidate),
        (Some(PipelineId::Speed), Some(PipelineId::Auto)) => resize_contract_matches(
            current,
            ResolvedMediaPlan {
                fps: current.fps,
                ..candidate
            },
        ),
        _ => false,
    }
}

fn resize_contract_matches(current: ResolvedMediaPlan, candidate: ResolvedMediaPlan) -> bool {
    current.backend == candidate.backend
        && current.video == candidate.video
        && current.fps == candidate.fps
        && current.cursor_mode == candidate.cursor_mode
        && current.cursor_in_video == candidate.cursor_in_video
        // Compare the capability sets directly: a resize must not quietly
        // change what the backend can do. Adding a codec needs no edit here.
        && current.codecs == candidate.codecs
        && current.chroma == candidate.chroma
}

/// Pumps a replacement single-capture epoch's frames into `queue`, asks it
/// for a keyframe and waits up to 10 s for that keyframe to be queued.
///
/// # Errors
///
/// When the epoch delivers no keyframe; the session is shut down.
async fn pump_replacement_epoch(
    session: &mut capenc::CapencSession,
    plan: ResolvedMediaPlan,
    queue: &Arc<FrameQueue>,
    mux: Option<Arc<MonitorMux>>,
    idr: &IdrRequester,
) -> Result<tokio::task::JoinHandle<SessionEndReason>, ()> {
    idr.retarget(session);
    let frames = session
        .take_frames()
        .expect("fresh capenc frames receiver available");
    let (keyframe_ready, keyframe_wait) = oneshot::channel();
    let pump = spawn_frame_pump(
        plan,
        frames,
        Arc::clone(queue),
        Some(keyframe_ready),
        0,
        0,
        0,
        mux,
    );
    idr.request();
    if matches!(
        tokio::time::timeout(Duration::from_secs(10), keyframe_wait).await,
        Ok(Ok(()))
    ) {
        Ok(pump)
    } else {
        pump.abort();
        warn!(target: MEDIA, "replacement media generation did not produce an IDR");
        Err(())
    }
}

/// Pump capenc access units into the backpressure queue as wire frames.
/// Ends (with `MediaEnded`) when the capenc frame channel closes — either a
/// dying child or a deliberate shutdown during a mid-session resize.
///
/// `monitor_id` is the `VideoHeader.monitor_id` tag stamped onto every wire
/// frame this pump produces. The legacy single-monitor path always passes
/// `0` (unchanged behavior); a Carrier A multi-monitor session passes one
/// pump per applied monitor, each with that monitor's own
/// `SessionMonitorId`.
///
/// `on_ended`, when `Some`, atomically tears down every monitor's queue
/// (`MonitorMux::close_and_clear_all`) from *inside this pump's own task
/// body*, right before it returns — guaranteeing that call has already run
/// to completion before this function's `JoinHandle` can resolve for any
/// consumer. Used only for the *primary* monitor's pump in a committed
/// multi-monitor session, so its completion gets the exact same
/// atomic-teardown guarantee a secondary pump's own detached watcher task
/// gives for its monitor — actually a strictly stronger one, since nothing
/// else can run in between "this pump ended" and "every queue is torn
/// down". `None` for the legacy single-monitor path and for every
/// secondary pump (which are torn down by their own watcher tasks instead;
/// see the call site in `run_attachment`).
#[allow(clippy::too_many_arguments)]
fn spawn_frame_pump(
    plan: ResolvedMediaPlan,
    mut frames_rx: mpsc::Receiver<crate::media::annexb::AccessUnit>,
    queue: Arc<FrameQueue>,
    mut generation_keyframe: Option<oneshot::Sender<()>>,
    monitor_id: u16,
    topology_generation: u64,
    stream_epoch: u64,
    on_ended: Option<Arc<MonitorMux>>,
) -> tokio::task::JoinHandle<SessionEndReason> {
    let span = tracing::Span::current();
    tokio::spawn(
        async move {
            while let Some(mut au) = frames_rx.recv().await {
                // Lossless-refinement records that precede this access unit
                // (ADR 0016); empty unless the session refines.
                let refine = std::mem::take(&mut au.refine);
                let classify_recovery =
                    generation_keyframe.is_some() || queue.requires_generation_recovery();
                // A canvas record (ADR 0028) is its own wire frame: a reset
                // is its recovery point, and a dropped frame makes the queue
                // ask capenc for one (`IDR` starts a new generation).
                let generation_recovery = classify_recovery
                    && if au.canvas {
                        au.is_keyframe
                    } else {
                        arcen_media::annexb::video_unit_is_recovery_point(
                            &au.data,
                            plan.video.codec,
                        )
                    };
                let frame = if au.canvas {
                    let mut record = std::mem::take(&mut au.data);
                    arcen_media::canvas::serve::stamp_canvas_frame(
                        &mut record,
                        wall_ms_u32_at(au.read_at),
                    );
                    record
                } else {
                    media::build_video_frame(
                        &plan,
                        &au,
                        wall_ms_u32_at(au.read_at),
                        monitor_id,
                        topology_generation,
                        stream_epoch,
                    )
                };
                if generation_recovery && generation_keyframe.is_some() {
                    if queue.pin_generation_recovery(frame, refine) {
                        if let Some(ready) = generation_keyframe.take() {
                            let _ = ready.send(());
                        }
                    }
                } else {
                    // The shared backpressure rule per record: a canvas
                    // frame waits for the writer however long the path
                    // stalls (a drop would cost a new canvas generation);
                    // an access unit at most `ROOM_WAIT`.
                    queue
                        .enqueue_with_backpressure(
                            arcen_media::video::OutboundVideoRecord::new(au.canvas, au.is_keyframe),
                            frame,
                            generation_recovery,
                            refine,
                        )
                        .await;
                }
            }
            debug!(target: MEDIA, "frame pump ended (capenc frames closed)");
            if let Some(mux) = on_ended {
                mux.close_and_clear_all();
            }
            SessionEndReason::MediaEnded
        }
        .instrument(span),
    )
}

/// Typed classification of why a resume-eligible handshake receive
/// (`receive_client_hello`/`receive_quality_settings`) failed, so
/// `run_attachment` can map each cause to the correct `SessionEndReason`
/// instead of collapsing every failure into a single non-resumable
/// "protocol failure" outcome as before. A transient read-liveness
/// timeout, a clean/erroring transport close, and a genuinely malformed or
/// protocol-violating message are meaningfully different: only the last
/// one proves the client itself sent something this host can never accept,
/// so only it must always stay terminal.
#[derive(Debug)]
enum HandshakeReceiveError {
    /// The read deadline elapsed before a complete message arrived — a
    /// transient condition (slow client, brief network stall), not proof
    /// of anything wrong with the session itself.
    Timeout,
    /// The stream ended (client closed the socket / EOF) before a
    /// complete message arrived — classified exactly like any other
    /// unexpected mid-session transport loss.
    Closed,
    /// The underlying transport reported a read error — classified
    /// exactly like any other unexpected mid-session transport loss.
    Transport(tokio_tungstenite::tungstenite::Error),
    /// The message was received intact at the transport layer but is
    /// malformed or violates the handshake protocol (undecodable JSON,
    /// wrong `msg_type`, non-text frame). Always terminal.
    Protocol(String),
}

impl std::fmt::Display for HandshakeReceiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "timed out waiting for message"),
            Self::Closed => write!(f, "connection closed before message"),
            Self::Transport(error) => write!(f, "transport read error: {error}"),
            Self::Protocol(message) => f.write_str(message),
        }
    }
}

impl HandshakeReceiveError {
    /// The `SessionEndReason` this failure must be classified as. A
    /// transient timeout maps to the same
    /// `SessionEndReason::ReadLivenessTimeout` a mid-session read-liveness
    /// deadline would, and a closed/erroring transport maps to the same
    /// `SessionEndReason::TransportError` an unexpected mid-session
    /// transport loss would — both already eligible for the existing
    /// `resumable_transport_loss` disconnect/reconnect-within-window
    /// policy, applied identically whether this handshake belongs to the
    /// very first attachment or a resumed one. A malformed/protocol
    /// violation maps to `SessionEndReason::ProtocolError`, which
    /// `resumable_transport_loss` never treats as resumable — it always
    /// stays terminal.
    const fn session_end_reason(&self) -> SessionEndReason {
        match self {
            Self::Timeout => SessionEndReason::ReadLivenessTimeout,
            Self::Closed | Self::Transport(_) => SessionEndReason::TransportError,
            Self::Protocol(_) => SessionEndReason::ProtocolError,
        }
    }
}

/// Builds the `AttachmentEnd` a ClientHello/`quality_settings` handshake
/// receive failure must return. Applies exactly the same
/// `transport_loss_observed_at` policy the main session select loop
/// applies for its own transport-loss exits: populated only when the
/// classified reason is itself eligible for `resumable_transport_loss`, so
/// a resumed attachment's own transient timeout/close during the handshake
/// gets exactly the same disconnect-and-hold-for-reconnect-within-window
/// treatment a mid-session transport loss would, while a malformed/
/// protocol-violating message stays terminal (`transport_loss_observed_at:
/// None`) regardless of whether this is the first or a resumed attachment.
fn handshake_receive_attachment_end(
    error: &HandshakeReceiveError,
    refresh: Option<&ResumeRefreshContext>,
) -> AttachmentEnd {
    let reason = error.session_end_reason();
    let transport_loss_observed_at = if resumable_transport_loss(reason) {
        refresh.map(|refresh| refresh.session_registry.resume().monotonic_now())
    } else {
        None
    };
    AttachmentEnd {
        reason,
        transport_loss_observed_at,
        reached_usable: false,
    }
}

async fn receive_client_hello<S>(
    stream: &mut S,
    timeout: Duration,
) -> Result<ClientHelloMsg, HandshakeReceiveError>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let message = tokio::time::timeout(timeout, stream.next())
            .await
            .map_err(|_| HandshakeReceiveError::Timeout)?
            .ok_or(HandshakeReceiveError::Closed)?
            .map_err(HandshakeReceiveError::Transport)?;
        match message {
            Message::Text(text) => {
                let hello: ClientHelloMsg = serde_json::from_str(&text).map_err(|error| {
                    HandshakeReceiveError::Protocol(format!("decode client hello: {error}"))
                })?;
                if hello.msg_type != CLIENT_HELLO {
                    return Err(HandshakeReceiveError::Protocol(
                        "first streaming control was not client_hello".to_string(),
                    ));
                }
                return Ok(hello);
            }
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            _ => {
                return Err(HandshakeReceiveError::Protocol(
                    "client hello must be a JSON text frame".to_string(),
                ));
            }
        }
    }
}

async fn receive_quality_settings<S>(
    stream: &mut S,
    timeout: Duration,
) -> Result<QualitySettings, HandshakeReceiveError>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let message = tokio::time::timeout(timeout, stream.next())
            .await
            .map_err(|_| HandshakeReceiveError::Timeout)?
            .ok_or(HandshakeReceiveError::Closed)?
            .map_err(HandshakeReceiveError::Transport)?;
        match message {
            Message::Text(text) => {
                let quality: QualitySettings = serde_json::from_str(&text).map_err(|error| {
                    HandshakeReceiveError::Protocol(format!("decode quality settings: {error}"))
                })?;
                if quality.msg_type != "quality_settings" {
                    return Err(HandshakeReceiveError::Protocol(
                        "second streaming control was not quality_settings".to_string(),
                    ));
                }
                return Ok(quality);
            }
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            _ => {
                return Err(HandshakeReceiveError::Protocol(
                    "quality settings must be a JSON text frame".to_string(),
                ));
            }
        }
    }
}

/// Whether losing this clipboard bridge leaves the attachment running. A
/// Wayland session's bridge, and the Xorg child on a joined console (the
/// desktop the user already had), are auxiliary channels: losing one turns
/// the clipboard off and the session goes on, the same rule as when one
/// cannot start. The dedicated-Xorg child is supervised as part of the
/// attachment (unchanged).
const fn clipboard_bridge_survivable(
    kind: Option<crate::clipboard::ClipboardBridgeKind>,
    joined_console: bool,
) -> bool {
    match kind {
        Some(crate::clipboard::ClipboardBridgeKind::WaylandSession) => true,
        Some(crate::clipboard::ClipboardBridgeKind::X11Child) => joined_console,
        None => false,
    }
}

/// What a clipboard bridge failure does to the attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardBridgeLoss {
    /// The Xorg child did not take one item in time: that item is dropped
    /// and the bridge kept.
    AbandonItem,
    /// The clipboard is off for the rest of the attachment, which goes on.
    ClipboardOff,
    /// The attachment ends.
    EndAttachment,
}

const fn clipboard_bridge_loss(
    kind: Option<crate::clipboard::ClipboardBridgeKind>,
    joined_console: bool,
    stalled: bool,
) -> ClipboardBridgeLoss {
    if stalled
        && !matches!(
            kind,
            Some(crate::clipboard::ClipboardBridgeKind::WaylandSession)
        )
    {
        ClipboardBridgeLoss::AbandonItem
    } else if clipboard_bridge_survivable(kind, joined_console) {
        ClipboardBridgeLoss::ClipboardOff
    } else {
        ClipboardBridgeLoss::EndAttachment
    }
}

/// Turns the clipboard off for the rest of this attachment: no more items
/// either way, partial transfers scrubbed, an Xorg child stopped (it is
/// reaped when the attachment ends). There is no wire message that
/// withdraws a negotiated clipboard, so the Deck is not told; its items are
/// dropped here.
fn disable_clipboard_bridge(
    agent: &mut Option<crate::clipboard::ClipboardBridgeLink>,
    outbound: &ClipboardWriterQueue,
    deck_reassembler: &mut Option<arcen_protocol::clipboard::ClipboardReassembler>,
    agent_reassembler: &mut Option<arcen_protocol::clipboard::ClipboardReassembler>,
    kind: Option<crate::clipboard::ClipboardBridgeKind>,
    stopper: Option<crate::clipboard::ClipboardAgentStopper>,
    error: &str,
) {
    let backend = kind.map_or("none", crate::clipboard::ClipboardBridgeKind::token);
    if kind == Some(crate::clipboard::ClipboardBridgeKind::X11Child) {
        info!(
            target: SESSION,
            event = "clipboard_bridge_lost",
            backend,
            error,
            "clipboard bridge lost; clipboard off for the rest of this attachment"
        );
    } else {
        warn!(
            target: SESSION,
            event = "clipboard_bridge_lost",
            backend,
            error,
            "clipboard bridge lost; clipboard off for the rest of this attachment"
        );
    }
    *agent = None;
    if let Some(stopper) = stopper {
        stopper.stop();
    }
    outbound.close();
    if let Some(reassembler) = deck_reassembler.as_mut() {
        reassembler.abort();
    }
    if let Some(reassembler) = agent_reassembler.as_mut() {
        reassembler.abort();
    }
    *deck_reassembler = None;
    *agent_reassembler = None;
}

async fn next_clipboard_bridge_event(
    agent: &mut Option<crate::clipboard::ClipboardBridgeLink>,
) -> crate::clipboard::ClipboardBridgeEvent {
    match agent {
        Some(agent) => agent.next_event().await,
        None => std::future::pending().await,
    }
}

fn is_clipboard_data_message(text: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    arcen_protocol::messages::msg_type(&value) == Some(CLIPBOARD_DATA)
}

fn handle_deck_clipboard_offer(
    text: &str,
    negotiation: Option<ClipboardNegotiation>,
    reassembler: Option<&mut arcen_protocol::clipboard::ClipboardReassembler>,
) {
    let (Some(negotiation), Some(reassembler)) = (negotiation, reassembler) else {
        return;
    };
    let Ok(offer) = serde_json::from_str::<ClipboardDataMsg>(text) else {
        warn!(target: SESSION, reason = "invalid_metadata", "clipboard offer rejected");
        return;
    };
    if !negotiation.allows(ClipboardFlow::ClientToHost, offer.kind.into())
        || negotiation
            .policy()
            .check_size(
                ClipboardFlow::ClientToHost,
                clipboard_kind(offer.kind),
                usize::try_from(offer.size_bytes).unwrap_or(usize::MAX),
            )
            .is_err()
    {
        warn!(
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
        warn!(
            target: SESSION,
            sequence = offer.sequence,
            kind = ?offer.kind,
            size = offer.size_bytes,
            reason = %error,
            "clipboard offer rejected"
        );
    }
}

fn handle_deck_clipboard_binary(
    bytes: &[u8],
    negotiation: Option<ClipboardNegotiation>,
    reassembler: Option<&mut arcen_protocol::clipboard::ClipboardReassembler>,
) -> Option<ClipboardItem> {
    let (negotiation, reassembler) = (negotiation?, reassembler?);
    let (header, payload) = decode_clipboard_chunk(bytes).ok()?;
    if !negotiation.allows(ClipboardFlow::ClientToHost, header.kind.into())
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
        return None;
    }
    let mut completed = match reassembler.push(header, payload) {
        Ok(Some(completed)) => completed,
        Ok(None) => return None,
        Err(_) => {
            reassembler.abort();
            return None;
        }
    };
    if !validate_clipboard_completed(
        negotiation.policy(),
        ClipboardFlow::ClientToHost,
        completed.kind,
        &completed.bytes,
    ) {
        return None;
    }
    ClipboardItem::new(
        completed.sequence,
        completed.kind,
        completed.take_bytes(),
        completed.truncated,
    )
}

fn handle_agent_clipboard_message(
    message: Message,
    negotiation: Option<ClipboardNegotiation>,
    reassembler: Option<&mut arcen_protocol::clipboard::ClipboardReassembler>,
    outbound: &ClipboardWriterQueue,
    repeats: &mut arcen_media::clipboard::RepeatedCopyFilter,
) {
    let (Some(negotiation), Some(reassembler)) = (negotiation, reassembler) else {
        return;
    };
    match message {
        Message::Text(text) => {
            if !is_clipboard_data_message(&text) {
                return;
            }
            let Ok(offer) = serde_json::from_str::<ClipboardDataMsg>(&text) else {
                return;
            };
            if negotiation.allows(ClipboardFlow::HostToClient, offer.kind.into())
                && negotiation
                    .policy()
                    .check_size(
                        ClipboardFlow::HostToClient,
                        clipboard_kind(offer.kind),
                        usize::try_from(offer.size_bytes).unwrap_or(usize::MAX),
                    )
                    .is_ok()
            {
                let _ = reassembler.begin(offer);
            }
        }
        Message::Binary(bytes) => {
            let Ok((header, payload)) = decode_clipboard_chunk(&bytes) else {
                reassembler.abort();
                return;
            };
            if !negotiation.allows(ClipboardFlow::HostToClient, header.kind.into()) {
                reassembler.abort();
                return;
            }
            let mut completed = match reassembler.push(header, payload) {
                Ok(Some(completed)) => completed,
                Ok(None) => return,
                Err(_) => {
                    reassembler.abort();
                    return;
                }
            };
            if validate_clipboard_completed(
                negotiation.policy(),
                ClipboardFlow::HostToClient,
                completed.kind,
                &completed.bytes,
            ) {
                if let Some(item) = ClipboardItem::new(
                    completed.sequence,
                    completed.kind,
                    completed.take_bytes(),
                    completed.truncated,
                ) {
                    let _ =
                        crate::clipboard::send_host_copy(repeats, outbound, item, Instant::now());
                }
            }
        }
        _ => {}
    }
}

fn validate_clipboard_completed(
    policy: arcen_media::clipboard::ClipboardPolicy,
    flow: ClipboardFlow,
    kind: arcen_protocol::messages::ClipboardContentKind,
    bytes: &[u8],
) -> bool {
    arcen_media::clipboard::formats::validate_payload(policy, flow, kind.into(), bytes).is_ok()
}

fn clipboard_kind(kind: arcen_protocol::messages::ClipboardContentKind) -> ClipboardKind {
    kind.into()
}

#[derive(Clone)]
struct AudioControl {
    policy: ConfiguredAudioPolicy,
    capture_available: bool,
    peer: Option<arcen_protocol::messages::AudioOutputCapabilitiesMsg>,
    stream: Arc<RwLock<ResolvedAudioStream>>,
    wire_frames_sent: Arc<AtomicU64>,
    wire_bytes_sent: Arc<AtomicU64>,
    encode_failures: Arc<AtomicU64>,
}

impl AudioControl {
    fn new(
        host_enabled: bool,
        compressed: bool,
        capture_available: bool,
        peer: Option<arcen_protocol::messages::AudioOutputCapabilitiesMsg>,
        stream: ResolvedAudioStream,
    ) -> Self {
        let policy = AudioPolicy::configured(host_enabled, compressed);
        Self {
            policy,
            capture_available,
            peer,
            stream: Arc::new(RwLock::new(stream)),
            wire_frames_sent: Arc::new(AtomicU64::new(0)),
            wire_bytes_sent: Arc::new(AtomicU64::new(0)),
            encode_failures: Arc::new(AtomicU64::new(0)),
        }
    }

    fn stream(&self) -> ResolvedAudioStream {
        *self.stream.read().expect("audio stream lock poisoned")
    }

    fn resolve(&self, enabled: bool, _bitrate_kbps: u32) -> ResolvedAudioStream {
        if enabled && !self.capture_available {
            let mode = if self.peer.is_some() {
                arcen_media::audio::AudioProtocolMode::V1
            } else {
                arcen_media::audio::AudioProtocolMode::Legacy
            };
            return ResolvedAudioStream::disabled(
                mode,
                arcen_protocol::messages::AudioStreamReason::CaptureUnavailable,
            );
        }
        self.policy.resolve(self.peer.as_ref(), enabled)
    }

    fn resolve_with_codec_preflight(
        &self,
        enabled: bool,
        _bitrate_kbps: u32,
    ) -> ResolvedAudioStream {
        let stream = self.resolve(enabled, 0);
        if AudioFrameEncoder::new(stream).is_ok() || stream.codec != Some(AudioCodec::Opus) {
            return stream;
        }
        self.policy
            .without_opus()
            .resolve(self.peer.as_ref(), enabled)
    }

    fn set_stream(&self, stream: ResolvedAudioStream) {
        *self.stream.write().expect("audio stream lock poisoned") = stream;
    }

    fn record_sent(&self, payload_bytes: usize) {
        self.wire_frames_sent.fetch_add(1, Ordering::Relaxed);
        self.wire_bytes_sent
            .fetch_add(payload_bytes as u64, Ordering::Relaxed);
    }

    fn record_encode_failure(&self) {
        self.encode_failures.fetch_add(1, Ordering::Relaxed);
    }

    fn wire_frames_sent(&self) -> u64 {
        self.wire_frames_sent.load(Ordering::Relaxed)
    }

    fn wire_bytes_sent(&self) -> u64 {
        self.wire_bytes_sent.load(Ordering::Relaxed)
    }

    fn encode_failures(&self) -> u64 {
        self.encode_failures.load(Ordering::Relaxed)
    }
}

async fn send_audio_result_required(control: &ControlSender, stream: ResolvedAudioStream) -> bool {
    let Some(result) = stream.result() else {
        return true;
    };
    let Ok(json) = serde_json::to_string(&result) else {
        return false;
    };
    control
        .send_required(
            Message::Text(json),
            arcen_protocol::messages::AUDIO_STREAM_RESULT,
        )
        .await
}

async fn apply_audio_quality(
    quality: QualitySettings,
    control: &ControlSender,
    audio: &AudioControl,
    encoder: &Arc<Mutex<AudioFrameEncoder>>,
    queue: &Arc<AudioQueue>,
    capture_config: Option<&AudioConfig>,
    capture: &Arc<tokio::sync::Mutex<Option<audiocap::AudioSession>>>,
    stats: &Arc<RwLock<Option<Arc<audiocap::AudioStats>>>>,
    failure_tx: &mpsc::Sender<arcen_protocol::messages::AudioStreamReason>,
) -> bool {
    let mut stream =
        audio.resolve_with_codec_preflight(quality.enable_audio, quality.audio_bitrate_kbps);
    if stream.is_enabled() {
        if !send_audio_result_required(control, stream).await {
            return false;
        }
        queue.clear();
        if encoder
            .lock()
            .expect("audio encoder poisoned")
            .reconfigure(stream)
            .is_err()
        {
            stream = ResolvedAudioStream::disabled(
                stream.mode,
                arcen_protocol::messages::AudioStreamReason::CodecUnavailable,
            );
            audio.set_stream(stream);
            encoder
                .lock()
                .expect("audio encoder poisoned")
                .reconfigure(stream)
                .expect("disabling audio is infallible");
            queue.clear();
            let session = capture.lock().await.take();
            if let Some(session) = session {
                session.shutdown_preserving_queue().await;
            }
            return send_audio_result_required(control, stream).await;
        }

        let mut capture = capture.lock().await;
        if capture.is_none() {
            let Some(config) = capture_config.cloned() else {
                stream = ResolvedAudioStream::disabled(
                    stream.mode,
                    arcen_protocol::messages::AudioStreamReason::CaptureUnavailable,
                );
                audio.set_stream(stream);
                encoder
                    .lock()
                    .expect("audio encoder poisoned")
                    .reconfigure(stream)
                    .expect("disabling audio is infallible");
                return send_audio_result_required(control, stream).await;
            };
            match audiocap::spawn(
                config,
                Arc::clone(queue),
                Arc::clone(encoder),
                failure_tx.clone(),
            ) {
                Ok(session) => {
                    *stats.write().expect("audio stats lock poisoned") = Some(session.stats());
                    *capture = Some(session);
                }
                Err(error) => {
                    warn!(target: AUDIO, %error, "native audiocap spawn failed after runtime enable");
                    stream = ResolvedAudioStream::disabled(
                        stream.mode,
                        arcen_protocol::messages::AudioStreamReason::CaptureUnavailable,
                    );
                    audio.set_stream(stream);
                    encoder
                        .lock()
                        .expect("audio encoder poisoned")
                        .reconfigure(stream)
                        .expect("disabling audio is infallible");
                    return send_audio_result_required(control, stream).await;
                }
            }
        }
        audio.set_stream(stream);
        return true;
    }

    audio.set_stream(stream);
    encoder
        .lock()
        .expect("audio encoder poisoned")
        .reconfigure(stream)
        .expect("disabling audio is infallible");
    queue.clear();
    let session = capture.lock().await.take();
    if let Some(session) = session {
        session.shutdown_preserving_queue().await;
    }
    send_audio_result_required(control, stream).await
}

async fn disable_audio_after_codec_failure(
    reason: arcen_protocol::messages::AudioStreamReason,
    control: &ControlSender,
    audio: &AudioControl,
    encoder: &Arc<Mutex<AudioFrameEncoder>>,
    queue: &Arc<AudioQueue>,
    capture: &Arc<tokio::sync::Mutex<Option<audiocap::AudioSession>>>,
) -> bool {
    if reason == arcen_protocol::messages::AudioStreamReason::CodecFailure {
        audio.record_encode_failure();
    }
    let stream = ResolvedAudioStream::disabled(audio.stream().mode, reason);
    audio.set_stream(stream);
    encoder
        .lock()
        .expect("audio encoder poisoned")
        .reconfigure(stream)
        .expect("disabling audio is infallible");
    queue.clear();
    let session = capture.lock().await.take();
    if let Some(session) = session {
        session.shutdown_preserving_queue().await;
    }
    send_audio_result_required(control, stream).await
}

/// Dispatch one inbound JSON control message.
///
/// `idr` is every applied monitor's own `IdrRequester` — one entry for a
/// legacy single-monitor session, primary + every secondary's for a
/// committed Carrier A multi-monitor plan (see `all_monitor_idrs` at the
/// call site). Any whole-session recovery trigger below (currently just
/// `REQUEST_FULL_FRAME`) requests a fresh IDR from every one of them
/// exactly once, so a client recovering from a video discontinuity gets a
/// fully decodable picture on every monitor, not only the primary's.
#[allow(clippy::too_many_arguments)] // Existing dispatcher inputs plus read-only TZ consistency state.
fn handle_control_json(
    text: &str,
    idr: &[IdrRequester],
    ctrl: &ControlSender,
    media_plan: &capenc::ResolvedMediaPlan,
    session_log_id: &CorrelationId,
    authoritative_timezone: Option<&IanaTimeZone>,
    input: Option<&mut PierInput>,
    full_frame_requests: &mut arcen_media::video::FullFrameRequestCoalescer,
    input_sequence: &mut InputSequenceTracker,
    active_cursor_mode: CursorMode,
    session_health: &Mutex<arcen_observability::session_health::SessionHealth>,
    session_started_at: Instant,
) {
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            debug!(target: NET, error = %e, "ignoring malformed control JSON");
            return;
        }
    };
    let msg_type = value.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if arcen_protocol::lanes::lane_for_message_type(msg_type)
        == arcen_protocol::lanes::LaneRole::InputCursor
    {
        handle_input_json(text, input, input_sequence, &mut None);
        return;
    }

    match msg_type {
        // Exact still image (ADR 0016): the Deck asks capenc to start a new
        // generation, or turns refinement off/on for its (only) monitor.
        "refine_reset" | "refine_control" => {
            use arcen_media::capenc_control::CapencControlCommand;
            use arcen_protocol::refine::RefineControlMsg;
            let command = match serde_json::from_str::<RefineControlMsg>(text) {
                Ok(RefineControlMsg::RefineReset { reason, .. }) => {
                    debug!(target: MEDIA, reason = %reason.chars().take(64).collect::<String>(), "Deck asked exact still image to start over");
                    CapencControlCommand::RefineReset
                }
                Ok(RefineControlMsg::RefineControl { enabled, .. }) => {
                    info!(target: MEDIA, enabled, "Deck switched exact still image for its display");
                    if enabled {
                        CapencControlCommand::RefineResume
                    } else {
                        CapencControlCommand::RefinePause
                    }
                }
                Err(error) => {
                    debug!(target: NET, %error, "invalid refine control message");
                    return;
                }
            };
            if let Some(primary) = idr.first() {
                primary.request_refine(command);
            }
        }
        // Canvas (ADR 0028): flow control and reset requests go to the
        // capture that serves the canvas, after the shared validation.
        "canvas_ack" | "canvas_reset_request" => {
            use arcen_media::capenc_control::CapencControlCommand;
            let Some(command) =
                serde_json::from_str::<arcen_protocol::canvas::CanvasControlMsg>(text)
                    .ok()
                    .as_ref()
                    .and_then(CapencControlCommand::from_canvas_control)
            else {
                debug!(target: NET, "invalid canvas control message");
                return;
            };
            if let Some(primary) = idr.first() {
                primary.request_canvas(command);
            }
        }
        REQUEST_FULL_FRAME => {
            if let Err(error) = serde_json::from_str::<RequestFullFrameMsg>(text) {
                debug!(target: NET, %error, "invalid request_full_frame message");
                return;
            }
            if idr.first().is_some_and(IdrRequester::serves_canvas) {
                // A canvas Deck recovers with `canvas_reset_request`; a
                // keyframe request would restart the canvas (ADR 0028).
                debug!(
                    target: MEDIA,
                    "request_full_frame ignored: the canvas recovers through canvas_reset_request"
                );
                return;
            }
            if full_frame_requests.request(Instant::now()).deliver_now {
                request_full_frame_idr(idr);
                debug!(
                    target: MEDIA,
                    monitor_count = idr.len(),
                    "request_full_frame → IDR (all applied monitors)"
                );
            } else {
                trace!(target: MEDIA, "request_full_frame coalesced (<500ms)");
            }
        }
        CLIENT_HELLO => {
            let parsed_hello = serde_json::from_str::<ClientHelloMsg>(text);
            let echoed_timezone = match &parsed_hello {
                Ok(hello) => hello.timezone.clone(),
                Err(error) => {
                    debug!(
                        target: NET,
                        %error,
                        "client_hello could not be fully typed; using bounded timezone field extraction"
                    );
                    value
                        .get("timezone")
                        .and_then(|timezone| timezone.as_str())
                        .map(str::to_string)
                }
            };
            if let Ok(hello) = parsed_hello {
                if hello.cursor_preference != active_cursor_mode {
                    let reason = CursorModeReason::try_from(
                        "cursor preference was unavailable before capture startup".to_string(),
                    )
                    .expect("static cursor reason is bounded");
                    let result = CursorModeResultMsg {
                        requested: hello.cursor_preference,
                        active: active_cursor_mode,
                        accepted: false,
                        reason,
                        ..CursorModeResultMsg::default()
                    };
                    if let Ok(json) = serde_json::to_string(&result) {
                        ctrl.send_best_effort(Message::Text(json), "cursor_mode_result");
                    }
                }
            }
            if timezone_echo_mismatch(authoritative_timezone, echoed_timezone.as_deref()) {
                warn!(
                    target: SESSION,
                    active_timezone = authoritative_timezone
                        .map_or("<none>", IanaTimeZone::as_str),
                    client_timezone_present = echoed_timezone.is_some(),
                    "client_hello timezone differs from authoritative desktop decision; retaining active timezone"
                );
            }
            match value.get("session_log_id").and_then(|value| value.as_str()) {
                Some(value) => match CorrelationId::parse_uuid(value) {
                    Ok(client_id) if client_id != *session_log_id => warn!(
                        target: SESSION,
                        client_sid = %client_id,
                        "late client session log id differs from the established host id"
                    ),
                    Ok(_) => {}
                    Err(_) => warn!(
                        target: SESSION,
                        "late client session log id is invalid and was ignored"
                    ),
                },
                None => {}
            }

            let w = value
                .get("screen_width")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let h = value
                .get("screen_height")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            info!(
                target: SESSION,
                client_w = w,
                client_h = h,
                "client_hello received (resolution ingest + resize land in Stage 2/3)"
            );
        }
        "quality_settings" => {
            let want_codec = value.get("codec").and_then(|v| v.as_str()).unwrap_or("");
            let want_chroma = value.get("chroma").and_then(|v| v.as_str()).unwrap_or("");
            let want_bit_depth = value
                .get("bit_depth")
                .and_then(|v| v.as_str())
                .unwrap_or("8");
            let want_color_range = value
                .get("color_range")
                .and_then(|v| v.as_str())
                .unwrap_or("limited");
            let want_color_matrix = value
                .get("color_matrix")
                .and_then(|v| v.as_str())
                .unwrap_or("bt709");
            // Logged, not compared: `ResolvedMediaPlan` carries the format the
            // encoder announces, not what it was told to optimise for, so this
            // handler has no active intent to diff against. A mid-session
            // change lands in the record and stops there, like every other
            // mid-session video change below.
            let want_encode_intent = value
                .get("encode_intent")
                .and_then(|v| v.as_str())
                .unwrap_or("interactive");
            let codec_mismatch = !want_codec.is_empty() && want_codec != media_plan.codec_token();
            let chroma_mismatch =
                !want_chroma.is_empty() && want_chroma != media_plan.chroma_token();
            let color_mismatch = want_bit_depth != media_plan.bit_depth_token()
                || want_color_range != media_plan.range_token()
                || want_color_matrix != media_plan.matrix_token();
            if codec_mismatch || chroma_mismatch || color_mismatch {
                // Mid-session quality_settings codec/colour changes are not
                // yet implemented: NVENC cannot reconfigure depth or chroma
                // without a session recreate, and this also requires capenc
                // respawn coordination with the active frame pump, which is
                // out of scope here. Log the mismatch for diagnostics; the
                // initial quality_settings at session setup already
                // honoured the client request if the backend could serve it.
                info!(
                    target: SESSION,
                    want_codec, want_chroma, want_bit_depth, want_color_range, want_color_matrix,
                    want_encode_intent,
                    host_codec = media_plan.codec_token(),
                    host_chroma = media_plan.chroma_token(),
                    host_bit_depth = media_plan.bit_depth_token(),
                    host_color_range = media_plan.range_token(),
                    host_color_matrix = media_plan.matrix_token(),
                    "mid-session quality_settings codec/depth/range/matrix change not yet implemented; keeping active plan"
                );
            } else {
                info!(
                    target: SESSION,
                    want_codec, want_chroma, want_bit_depth, want_color_range, want_color_matrix,
                    want_encode_intent,
                    "quality_settings acknowledged"
                );
            }
        }
        HEALTH_PING => {
            let ping = match serde_json::from_str::<HealthPingMsg>(text) {
                Ok(ping) => ping,
                Err(error) => {
                    debug!(target: NET, %error, "invalid health_ping message");
                    return;
                }
            };
            // Monotonic, not wall-clock: `SessionHealth::observe`'s
            // staleness check compares `client_received_ms` against its own
            // monotonic `timestamp_ms` (session-start-anchored elapsed
            // milliseconds), so recording receipt on the same basis avoids
            // a false-stale/false-fresh result across an NTP/DST/leap-second
            // wall-clock jump.
            let client_received_ms =
                u64::try_from(session_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
            lock_recover(session_health)
                .record_client_at(client_received_ms, ping.client_telemetry);
            let pong = HealthPongMsg {
                msg_type: HEALTH_PONG.to_string(),
                ping_timestamp_ms: ping.timestamp_ms,
                sequence: ping.sequence,
                server_timestamp_ms: now_ms_u64(),
                server_state: "streaming".to_string(),
            };
            if let Ok(j) = serde_json::to_string(&pong) {
                ctrl.send_best_effort(Message::Text(j), "health_reply");
            }
        }
        other => debug!(target: NET, msg_type = other, "unhandled control message (stage 1)"),
    }
}

/// Dispatch one inbound input message (the input/cursor lane's JSON).
/// Region messages carry their topology generation, so the shared region
/// state refuses a stale one whatever order the control and input lanes
/// delivered in.
/// Where a committed multi-head Xorg desktop's streamed monitors are, for
/// host pointer positions. A rotated monitor's stream does not map by scale
/// alone, so it is left out (a pointer there leaves the Deck its own).
fn x11_pointer_layout(
    plan: &crate::display::topology::LinuxTopologyPlan,
) -> arcen_input::host_pointer::HostPointerLayout {
    let generation = u32::try_from(plan.generation.get()).unwrap_or(u32::MAX);
    arcen_input::host_pointer::HostPointerLayout::new(
        plan.monitors
            .iter()
            .filter(|monitor| monitor.rotation == arcen_media::Rotation::Degrees0)
            .map(|monitor| arcen_input::host_pointer::HostPointerOutput {
                monitor_id: monitor.session_monitor_id.get(),
                // One X screen: its cursor images are output 0 too.
                output: 0,
                generation,
                desktop_x: monitor.x,
                desktop_y: monitor.y,
                desktop_width: monitor.width,
                desktop_height: monitor.height,
                stream_width: u16::try_from(monitor.width).unwrap_or(u16::MAX),
                stream_height: u16::try_from(monitor.height).unwrap_or(u16::MAX),
            })
            .collect(),
    )
}

/// Applies one input message. `applied_at` receives the normalised
/// position of a pointer or pen event the backend applied (absolute
/// moves, buttons with their position, pen samples): where the canvas's
/// encode loop keeps the neighbourhood mandatory (ADR 0028 §11).
fn handle_input_json(
    text: &str,
    input: Option<&mut PierInput>,
    input_sequence: &mut InputSequenceTracker,
    applied_at: &mut Option<(f64, f64)>,
) {
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            debug!(target: INPUT, error = %e, "ignoring malformed input JSON");
            return;
        }
    };
    let msg_type = value.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if is_legacy_region_input_message(msg_type)
        && input
            .as_ref()
            .is_some_and(|controller| controller.region_input_available())
    {
        warn!(
            target: INPUT,
            message_type = msg_type,
            "legacy input rejected in a region-authoritative session"
        );
        return;
    }

    match msg_type {
        "key_event" => {
            let Some(input) = input else {
                trace!(target: INPUT, "key_event ignored: input backend disabled");
                return;
            };
            match parse_sequenced_input::<KeyEventMsg>(text, input_sequence) {
                Ok(message) => {
                    if let Err(error) = input.key_event(&message) {
                        report_injection_error(&error, "key injection failed");
                    }
                }
                Err(error) => debug!(target: INPUT, %error, "invalid key_event"),
            }
        }
        TEXT_COMMIT => {
            let Some(input) = input else {
                trace!(target: INPUT, "text_commit ignored: input backend disabled");
                return;
            };
            match serde_json::from_str::<TextCommitMsg>(text) {
                Ok(message) => {
                    if let Err(error) = input.text_commit(&message) {
                        report_injection_error(&error, "committed text not typed");
                    }
                }
                Err(error) => debug!(target: INPUT, %error, "invalid text_commit"),
            }
        }
        KEY_RESET_MODIFIERS => {
            let Some(input) = input else {
                return;
            };
            match serde_json::from_str::<KeyResetModifiersMsg>(text) {
                Ok(message) => {
                    debug!(target: INPUT, reason = %message.reason, "releasing held input state");
                    if let Err(error) = input.reset_keyboard_held() {
                        report_injection_error(&error, "keyboard reset failed");
                    }
                }
                Err(error) => debug!(target: INPUT, %error, "invalid key_reset_modifiers"),
            }
        }
        REGION_POINTER_ENTER => {
            let Some(input) = input else {
                return;
            };
            if let Err(error) =
                dispatch_region_input::<RegionPointerEnterMsg, _>(text, input_sequence, |message| {
                    input.region_pointer_enter(message)
                })
            {
                debug!(target: INPUT, %error, "invalid region_pointer_enter");
            }
        }
        REGION_POINTER_LEAVE => {
            let Some(input) = input else {
                return;
            };
            if let Err(error) =
                dispatch_region_input::<RegionPointerLeaveMsg, _>(text, input_sequence, |message| {
                    input.region_pointer_leave(message)
                })
            {
                debug!(target: INPUT, %error, "invalid region_pointer_leave");
            }
        }
        REGION_POINTER_MOTION => {
            let Some(input) = input else {
                return;
            };
            if let Err(error) = dispatch_region_input::<RegionPointerMotionMsg, _>(
                text,
                input_sequence,
                |message| input.region_pointer_motion(message),
            ) {
                debug!(target: INPUT, %error, "invalid region_pointer_motion");
            }
        }
        REGION_POINTER_BUTTON => {
            let Some(input) = input else {
                return;
            };
            if let Err(error) = dispatch_region_input::<RegionPointerButtonMsg, _>(
                text,
                input_sequence,
                |message| input.region_pointer_button(message),
            ) {
                debug!(target: INPUT, %error, "invalid region_pointer_button");
            }
        }
        REGION_POINTER_SCROLL => {
            let Some(input) = input else {
                return;
            };
            if let Err(error) = dispatch_region_input::<RegionPointerScrollMsg, _>(
                text,
                input_sequence,
                |message| input.region_pointer_scroll(message),
            ) {
                debug!(target: INPUT, %error, "invalid region_pointer_scroll");
            }
        }
        REGION_PEN_EVENT => {
            let Some(input) = input else {
                trace!(target: INPUT, "region_pen_event ignored: input backend disabled");
                return;
            };
            if let Err(error) =
                dispatch_region_input::<RegionPenEventMsg, _>(text, input_sequence, |message| {
                    input.region_pen_event(message)
                })
            {
                debug!(target: INPUT, %error, "invalid region_pen_event");
            }
        }
        "mouse_move" => {
            let Some(input) = input else {
                return;
            };
            match parse_sequenced_input::<MouseMoveMsg>(text, input_sequence) {
                Ok(message) => match input.mouse_move(&message) {
                    Ok(()) => *applied_at = Some((message.x, message.y)),
                    Err(error) => report_injection_error(&error, "mouse move injection failed"),
                },
                Err(error) => debug!(target: INPUT, %error, "invalid mouse_move"),
            }
        }
        MOUSE_MOVE_RELATIVE => {
            let Some(input) = input else {
                return;
            };
            match parse_sequenced_input::<MouseMoveRelativeMsg>(text, input_sequence) {
                Ok(message) => {
                    if let Err(error) = input.mouse_move_relative(&message) {
                        report_injection_error(&error, "relative mouse move injection failed");
                    }
                }
                Err(error) => debug!(target: INPUT, %error, "invalid mouse_move_relative"),
            }
        }
        "mouse_button" => {
            let Some(input) = input else {
                return;
            };
            match parse_sequenced_input::<MouseButtonMsg>(text, input_sequence) {
                Ok(message) => match input.mouse_button(&message) {
                    Ok(()) => {
                        if message.motion_mode
                            == arcen_protocol::messages::PointerMotionMode::Absolute
                        {
                            *applied_at = Some((message.x, message.y));
                        }
                    }
                    Err(error) => report_injection_error(&error, "mouse button injection failed"),
                },
                Err(error) => debug!(target: INPUT, %error, "invalid mouse_button"),
            }
        }
        MOUSE_SCROLL => {
            let Some(input) = input else {
                return;
            };
            match parse_sequenced_input::<MouseScrollMsg>(text, input_sequence) {
                Ok(message) => {
                    if let Err(error) = input.mouse_scroll(&message) {
                        report_injection_error(&error, "mouse scroll injection failed");
                    }
                }
                Err(error) => debug!(target: INPUT, %error, "invalid mouse_scroll"),
            }
        }
        GESTURE_MAGNIFY => {
            let Some(input) = input else {
                return;
            };
            match parse_sequenced_input::<GestureMagnifyMsg>(text, input_sequence) {
                Ok(message) => {
                    if let Err(error) = input.gesture_magnify(&message) {
                        report_injection_error(&error, "gesture injection failed");
                    }
                }
                Err(error) => debug!(target: INPUT, %error, "invalid gesture_magnify"),
            }
        }
        GESTURE_ROTATE | GESTURE_SMART_ZOOM | GESTURE_SWIPE => {
            if let Some(declined) =
                arcen_input::gesture_fallback::DeclinedGesture::from_message_type(msg_type)
            {
                debug!(
                    target: INPUT,
                    gesture = declined.token(),
                    "gesture declined: no equivalent on this host"
                );
            }
        }
        PEN_EVENT => {
            let Some(input) = input else {
                trace!(target: INPUT, "pen_event ignored: input backend disabled");
                return;
            };
            match parse_sequenced_pen_event(text, input_sequence) {
                Ok(message) => {
                    trace!(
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
                    match input.pen_event(&message) {
                        Ok(()) => *applied_at = Some((message.x, message.y)),
                        Err(InputError::PenUnavailable) => {
                            trace!(
                                target: INPUT,
                                "pen_event ignored: tablet backend unavailable on this session"
                            );
                        }
                        Err(InputError::NotConfined) => {
                            trace!(
                                target: INPUT,
                                "pen_event dropped: the pen is not proved to reach this desktop alone"
                            );
                        }
                        Err(error) => warn!(target: INPUT, %error, "pen injection failed"),
                    }
                }
                Err(error) => debug!(target: INPUT, %error, "invalid pen_event"),
            }
        }

        other => debug!(target: INPUT, msg_type = other, "unhandled input message"),
    }
}

/// Resolves when a Wayland injector's input is lost for good; never for
/// uinput, or once the injector closed with its attachment.
async fn wait_for_input_loss(
    status: &mut Option<tokio::sync::watch::Receiver<crate::input::wayland::InjectorStatus>>,
) -> crate::input::wayland::InjectorLoss {
    use crate::input::wayland::{InjectorLoss, InjectorStatus};
    loop {
        let Some(receiver) = status.as_mut() else {
            return std::future::pending().await;
        };
        if let InjectorStatus::Lost(loss) = &*receiver.borrow_and_update() {
            if *loss != InjectorLoss::Closed {
                return loss.clone();
            }
        }
        if receiver.changed().await.is_err() {
            *status = None;
        }
    }
}

/// Logs an injection failure. A Wayland session input connection that is
/// down was logged once when it went down; each event refused meanwhile is
/// counted (`InputStats::unavailable_drops`), not logged at pointer rate.
fn report_injection_error(error: &InputError, what: &'static str) {
    match error {
        InputError::InjectorLost
        | InputError::InjectorReconnecting
        | InputError::TextUnavailable
        | InputError::NotConfined => {
            trace!(target: INPUT, %error, what, "input not delivered");
        }
        _ => warn!(target: INPUT, %error, "{what}"),
    }
}

fn match_layout_region_input_negotiated(
    host_region_input_available: bool,
    client_hello: &ClientHelloMsg,
) -> bool {
    host_region_input_available
        && supports_region_input_v1(
            client_hello.input_protocol_version,
            client_hello.input_capabilities,
        )
}

fn is_legacy_region_input_message(message_type: &str) -> bool {
    matches!(
        message_type,
        "mouse_move" | MOUSE_MOVE_RELATIVE | "mouse_button" | MOUSE_SCROLL | PEN_EVENT
    )
}

trait RegionWireInput: DeserializeOwned {
    fn sequence(&self) -> u64;
    fn validate_region(&self) -> Result<(), RegionInputValidationError>;
}

macro_rules! impl_region_wire_input {
    ($($message:ty),+ $(,)?) => {
        $(
            impl RegionWireInput for $message {
                fn sequence(&self) -> u64 {
                    self.metadata.sequence
                }

                fn validate_region(&self) -> Result<(), RegionInputValidationError> {
                    self.validate()
                }
            }
        )+
    };
}

impl_region_wire_input!(
    RegionPointerEnterMsg,
    RegionPointerLeaveMsg,
    RegionPointerMotionMsg,
    RegionPointerButtonMsg,
    RegionPointerScrollMsg,
    RegionPenEventMsg,
);

fn dispatch_region_input<T, F>(
    text: &str,
    input_sequence: &mut InputSequenceTracker,
    inject: F,
) -> Result<(), String>
where
    T: RegionWireInput,
    F: FnOnce(&T) -> Result<(), InputError>,
{
    let message: T = serde_json::from_str(text).map_err(|error| error.to_string())?;
    message
        .validate_region()
        .map_err(|error| error.to_string())?;
    let sequence = message.sequence();
    if sequence <= input_sequence.last_nonzero() {
        return Err(format!(
            "duplicate or out-of-order input sequence {sequence}; previous {}",
            input_sequence.last_nonzero()
        ));
    }
    inject(&message).map_err(|error| error.to_string())?;
    if !input_sequence.accept(sequence) {
        return Err(format!(
            "input sequence {sequence} became stale during region injection"
        ));
    }
    Ok(())
}

fn request_full_frame_idr(idr: &[IdrRequester]) {
    for monitor_idr in idr {
        monitor_idr.request();
    }
}

fn parse_sequenced_input<T>(
    text: &str,
    input_sequence: &mut InputSequenceTracker,
) -> Result<T, String>
where
    T: DeserializeOwned + SequencedInput,
{
    let message: T = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let sequence = message.sequence();
    if !input_sequence.accept(sequence) {
        return Err(format!(
            "duplicate or out-of-order input sequence {sequence}; previous {}",
            input_sequence.last_nonzero()
        ));
    }
    Ok(message)
}

/// Parses and validates one `PenEventMsg` before ever advancing the shared
/// [`InputSequenceTracker`], unlike `parse_sequenced_input` (no other
/// dispatched message type carries `PenEventMsg::validate`'s finite/
/// range-checked domain rules). A malformed or out-of-range payload is
/// rejected here and never reaches sequence acceptance or native injection.
fn parse_sequenced_pen_event(
    text: &str,
    input_sequence: &mut InputSequenceTracker,
) -> Result<PenEventMsg, String> {
    let message: PenEventMsg = serde_json::from_str(text).map_err(|error| error.to_string())?;
    message.validate().map_err(|error| error.to_string())?;
    let sequence = message.sequence;
    if !input_sequence.accept(sequence) {
        return Err(format!(
            "duplicate or out-of-order input sequence {sequence}; previous {}",
            input_sequence.last_nonzero()
        ));
    }
    Ok(message)
}

fn timezone_echo_mismatch(authoritative: Option<&IanaTimeZone>, echoed: Option<&str>) -> bool {
    authoritative.map(IanaTimeZone::as_str) != echoed
}

/// Wall-clock milliseconds since the Unix epoch (u64).
fn now_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Wire timestamp: `int(time.time()*1000) & 0xFFFFFFFF` (matches Python).
fn now_ms_u32() -> u32 {
    (now_ms_u64() & 0xFFFF_FFFF) as u32
}

/// The wall clock, in wire milliseconds, at the monotonic instant `at`.
fn wall_ms_u32_at(at: std::time::Instant) -> u32 {
    let age = u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX);
    (now_ms_u64().saturating_sub(age) & 0xFFFF_FFFF) as u32
}

/// Why a Wayland attachment's cursor authority differs from the Deck's
/// request: its desktop fixed how the cursor is reported when it opened.
/// The X display and authority file the XFixes cursor watcher reads: the
/// attachment's own desktop and its `XAUTHORITY` whenever the attachment has
/// a session, so it can never read another display's cursor; the
/// configured display only for an attachment without one (`--no-auth`).
fn x11_cursor_display(
    session: Option<(&str, Option<&str>)>,
    configured: (&str, Option<&str>),
) -> (String, Option<String>) {
    let (display, xauthority) = session.unwrap_or(configured);
    (display.to_owned(), xauthority.map(str::to_owned))
}

/// Why the active cursor authority differs from the requested one; empty
/// only when they agree. `wide_capture`: the stream carries more than eight
/// bits (an Xorg desktop then captures through XShm, which cannot draw the
/// cursor).
fn cursor_authority_reason(
    requested: CursorMode,
    active: CursorMode,
    stream: Option<crate::session::wayland::StreamCursorMode>,
    wide_capture: bool,
) -> CursorModeReason {
    use crate::session::wayland::StreamCursorMode;
    if requested == active {
        return CursorModeReason::default();
    }
    let reason = match (requested, active, stream) {
        (CursorMode::Host, CursorMode::Local, Some(StreamCursorMode::Metadata)) => {
            "this desktop reports its cursor separately; start a new desktop to have it drawn into the video"
        }
        (CursorMode::Host, CursorMode::Local, Some(StreamCursorMode::Hidden)) => {
            "this desktop leaves its cursor to the Deck; start a new desktop to have it drawn into the video"
        }
        (CursorMode::Local, CursorMode::Host, Some(StreamCursorMode::Embedded)) => {
            "this desktop draws its cursor into the video; start a new desktop to have the Deck draw it"
        }
        (CursorMode::Host, CursorMode::Local, None) if wide_capture => {
            "ten-bit capture of this desktop cannot draw the cursor into the video; the Deck draws the host's cursor"
        }
        (CursorMode::Host, CursorMode::Local, _) => {
            "this stream cannot have the cursor drawn into the video; the Deck draws the host's cursor"
        }
        (CursorMode::Local, CursorMode::Host, _) => {
            "this stream draws the cursor into the video; the Deck shows the host's cursor there"
        }
        _ => "this host serves another cursor authority than the one asked for",
    };
    CursorModeReason::try_from(reason.to_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_clipboard_bridge_ends_only_a_dedicated_xorg_attachment() {
        use crate::clipboard::ClipboardBridgeKind::{WaylandSession, X11Child};
        let x11 = Some(X11Child);
        let wayland = Some(WaylandSession);
        assert_eq!(
            clipboard_bridge_loss(x11, true, false),
            ClipboardBridgeLoss::ClipboardOff
        );
        assert_eq!(
            clipboard_bridge_loss(x11, false, false),
            ClipboardBridgeLoss::EndAttachment
        );
        for console in [false, true] {
            assert_eq!(
                clipboard_bridge_loss(x11, console, true),
                ClipboardBridgeLoss::AbandonItem
            );
            assert_eq!(
                clipboard_bridge_loss(wayland, console, false),
                ClipboardBridgeLoss::ClipboardOff
            );
            assert_eq!(
                clipboard_bridge_loss(wayland, console, true),
                ClipboardBridgeLoss::ClipboardOff
            );
        }
    }

    #[tokio::test]
    async fn a_joined_consoles_xorg_child_that_closes_turns_only_the_clipboard_off() {
        use crate::clipboard::{ClipboardAgentIo, ClipboardBridgeEvent, ClipboardBridgeKind};
        let (pier, helper) = tokio::net::UnixStream::pair().unwrap();
        let websocket = tokio_tungstenite::WebSocketStream::from_raw_socket(
            ClipboardAgentIo::Session(pier),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            Some(crate::clipboard::bridge_websocket_config()),
        )
        .await;
        let kind = Some(ClipboardBridgeKind::X11Child);
        let mut agent = Some(crate::clipboard::ClipboardBridgeLink::new(
            websocket,
            ClipboardBridgeKind::X11Child,
        ));
        let queue = ClipboardWriterQueue::new();
        let mut deck_reassembler =
            arcen_protocol::clipboard::ClipboardReassembler::new(2 * 1024 * 1024).ok();
        let mut agent_reassembler =
            arcen_protocol::clipboard::ClipboardReassembler::new(2 * 1024 * 1024).ok();
        assert!(deck_reassembler.is_some() && agent_reassembler.is_some());
        // The child dies mid-attachment.
        drop(helper);
        let event = tokio::time::timeout(
            Duration::from_secs(5),
            next_clipboard_bridge_event(&mut agent),
        )
        .await
        .expect("the closed bridge is reported");
        let error = match event {
            ClipboardBridgeEvent::Message(Some(Err(error))) => error.to_string(),
            ClipboardBridgeEvent::Message(None) => "clipboard bridge closed".to_string(),
            ClipboardBridgeEvent::Failure(crate::clipboard::ClipboardBridgeFailure::Closed(
                error,
            )) => error,
            ClipboardBridgeEvent::Message(Some(Ok(_)))
            | ClipboardBridgeEvent::Failure(crate::clipboard::ClipboardBridgeFailure::Stalled {
                ..
            }) => panic!("unexpected clipboard bridge event"),
        };
        assert_eq!(
            clipboard_bridge_loss(kind, true, false),
            ClipboardBridgeLoss::ClipboardOff,
            "a joined console keeps its attachment"
        );
        disable_clipboard_bridge(
            &mut agent,
            &queue,
            &mut deck_reassembler,
            &mut agent_reassembler,
            kind,
            None,
            &error,
        );
        assert!(agent.is_none() && queue.is_closed());
        assert!(deck_reassembler.is_none() && agent_reassembler.is_none());
        // With the clipboard off, the dispatcher's clipboard arm never fires
        // again, so the attachment's other arms go on.
        assert!(tokio::time::timeout(
            Duration::from_millis(100),
            next_clipboard_bridge_event(&mut agent)
        )
        .await
        .is_err());
    }

    #[test]
    fn the_x11_cursor_watcher_reads_the_attachments_own_display() {
        assert_eq!(
            x11_cursor_display(
                Some((":62", Some("/run/arcen/sessions/7/Xauthority"))),
                (":11", Some("/etc/arcen/Xauthority")),
            ),
            (
                ":62".to_owned(),
                Some("/run/arcen/sessions/7/Xauthority".to_owned())
            )
        );
        // A session without its own authority never borrows the configured one.
        assert_eq!(
            x11_cursor_display(Some((":62", None)), (":11", Some("/etc/arcen/Xauthority"))),
            (":62".to_owned(), None)
        );
        // Without a session: the captured display and its own authority file.
        assert_eq!(
            x11_cursor_display(None, (":0", Some("/etc/arcen/Xauthority"))),
            (":0".to_owned(), Some("/etc/arcen/Xauthority".to_owned()))
        );
    }

    #[test]
    fn only_a_plan_downgrade_tells_the_deck_why_after_the_hello() {
        use arcen_protocol::messages::{ServedStreamPipeline, SDR_DESKTOP_DETAIL};
        let hardware = Some(arcen_media::video::AcceleratorClass::Hardware);
        assert!(served_downgrade_message(
            &Config::default(),
            &ServedStreamPipeline::Grading,
            hardware
        )
        .is_none());
        let sdr_desktop = Config {
            served_downgrade: Some(crate::cli::ServedDowngrade {
                reason: "sdr_source".to_owned(),
                detail: Some(SDR_DESKTOP_DETAIL),
            }),
            ..Config::default()
        };
        let message =
            served_downgrade_message(&sdr_desktop, &ServedStreamPipeline::Grading, hardware)
                .expect("the Deck is told");
        assert_eq!(message.served, ServedStreamPipeline::Grading);
        assert_eq!(message.backend, "hardware");
        assert_eq!(message.reason.as_deref(), Some("sdr_source"));
        assert_eq!(message.detail.as_deref(), Some(SDR_DESKTOP_DETAIL));

        let wayland_gap = Config {
            served_downgrade: Some(crate::cli::ServedDowngrade {
                reason: "compositor_lacks_hdr_screencast".to_owned(),
                detail: None,
            }),
            ..Config::default()
        };
        let message = served_downgrade_message(&wayland_gap, &ServedStreamPipeline::Auto, None)
            .expect("the Deck is told");
        assert_eq!(message.backend, "unknown");
        assert_eq!(
            message.reason.as_deref(),
            Some("compositor_lacks_hdr_screencast")
        );
        assert_eq!(message.detail, None);
    }

    #[test]
    fn every_cursor_authority_mismatch_is_explained() {
        use crate::session::wayland::StreamCursorMode;
        let reason = |requested, active, stream, wide| {
            cursor_authority_reason(requested, active, stream, wide)
                .as_str()
                .to_owned()
        };
        assert!(reason(
            CursorMode::Host,
            CursorMode::Local,
            Some(StreamCursorMode::Metadata),
            false
        )
        .contains("reports its cursor separately"));
        assert!(reason(
            CursorMode::Local,
            CursorMode::Host,
            Some(StreamCursorMode::Embedded),
            false
        )
        .contains("draws its cursor into the video"));
        assert!(reason(
            CursorMode::Host,
            CursorMode::Local,
            Some(StreamCursorMode::Hidden),
            true
        )
        .contains("leaves its cursor to the Deck"));
        // An Xorg desktop's ten-bit (XShm) capture: the macval-4 refusal
        // that came with an empty reason.
        assert!(reason(CursorMode::Host, CursorMode::Local, None, true).contains("ten-bit capture"));
        assert!(!reason(CursorMode::Host, CursorMode::Local, None, false).is_empty());
        assert!(!reason(CursorMode::Local, CursorMode::Host, None, false).is_empty());
        for (mode, stream) in [
            (CursorMode::Local, Some(StreamCursorMode::Hidden)),
            (CursorMode::Local, Some(StreamCursorMode::Metadata)),
            (CursorMode::Host, Some(StreamCursorMode::Embedded)),
            (CursorMode::Host, None),
            (CursorMode::Local, None),
        ] {
            assert!(
                reason(mode, mode, stream, true).is_empty(),
                "{mode:?} {stream:?}"
            );
        }
    }
    use crate::media::capenc::{test_support::fake_idr, ResolvedMediaPlan};
    use arcen_protocol::messages::{
        ClientQosSampleMsg, ClientTelemetrySnapshotMsg, SampleWindowSecs,
    };
    use arcen_protocol::FrameType;
    use std::cell::Cell;
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::sync::Mutex as StdMutex;
    use std::task::{Context, Poll};

    #[test]
    fn auth_time_grading_request_resolves_before_multi_monitor_quality_admission() {
        let config = Config {
            bit_depth: BitDepth::Ten,
            color_range: ColorRange::Full,
            color_matrix: ColorMatrix::Bt709,
            color_policy: crate::cli::ColorPolicy::DefaultOff,
            ..Config::default()
        };
        assert_eq!(config.chroma, "yuv420");

        let mut response = AuthResponse::pam("artist", "credential");
        response.initial_video = Some(arcen_protocol::messages::InitialVideoRequestMsg {
            quality: QualitySettings {
                max_fps: 30,
                codec: "h265".to_string(),
                chroma: "yuv444".to_string(),
                video_selection: arcen_protocol::messages::VideoSelectionIntent::ColorFidelity,
                bit_depth: "10".to_string(),
                color_range: "full".to_string(),
                color_matrix: "bt709".to_string(),
                encode_intent: "quality".to_string(),
                ..QualitySettings::default()
            },
            capabilities: arcen_protocol::messages::ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                yuv444: true,
                main10: true,
                full_range: true,
                ..arcen_protocol::messages::ClientVideoCapabilitiesMsg::default()
            },
            pipeline: Some(arcen_protocol::messages::StreamPipeline::Grading),
        });

        let resolved =
            config_with_initial_video_request(&config, &response).expect("grading request");
        assert_eq!(resolved.codec, "h265");
        assert_eq!(resolved.chroma, "yuv444");
        assert_eq!(resolved.bit_depth, BitDepth::Ten);
        assert_eq!(resolved.color_range, ColorRange::Full);
        assert_eq!(resolved.requested_encode_intent(), EncodeIntent::Quality);
    }

    #[test]
    fn linux_operational_bounds_follow_served_pipeline_truth() {
        let grading_shape = (3840, 2160, 30, ChromaSubsampling::Yuv444, BitDepth::Ten);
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

        let exact_shape = (1920, 1080, 60, ChromaSubsampling::Yuv420, BitDepth::Eight);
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
            "Exact/custom Linux sessions keep the legacy bounds"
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

    #[tokio::test]
    async fn completed_join_handle_is_not_polled_twice_during_teardown() {
        let mut completed = tokio::spawn(async { 7_u8 });
        assert_eq!((&mut completed).await.unwrap(), 7);
        abort_and_reap_if_pending(&mut completed).await;

        let mut pending = tokio::spawn(std::future::pending::<()>());
        abort_and_reap_if_pending(&mut pending).await;
        assert!(pending.is_finished());
    }

    /// A rejection reason is shown to the operator verbatim by the Deck, so it
    /// has to actually arrive and actually help.
    ///
    /// The empty case is the one worth pinning. `TabletModeReason::try_from`
    /// refuses anything over `MAX_TABLET_MODE_REASON_BYTES`, and the call site
    /// ends in `unwrap_or_default()` — so a reason edited past the limit does
    /// not fail loudly, it silently becomes the empty string and the operator
    /// is told nothing at all.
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

    #[test]
    fn an_absent_tablet_is_named_when_the_backend_exists() {
        // A Deck whose helper captured nothing sends no device and
        // `usb_hard_v1: false`; the host has the backend.
        let hello = ClientHelloMsg {
            tablet_mode_requested: TabletModeMsg::UsbTabletBridge,
            usb_hard_v1: false,
            usb_hard_device: None,
            ..ClientHelloMsg::default()
        };
        let absent = "the Deck did not capture a USB device";
        #[cfg(feature = "native-tablet")]
        assert_eq!(
            crate::usb_bridge::authorize_device(hello.usb_hard_device.as_ref()).err(),
            Some(absent.to_owned())
        );
        let reason = usb_hard_device_reason(&hello, Some(absent), false, true, true)
            .expect("the device refusal is the reason");
        assert!(
            reason.as_str().contains("did not capture"),
            "{}",
            reason.as_str()
        );
        assert!(reason.as_str().ends_with("Use Tablet support instead."));
        assert_reason_reaches_the_operator(reason.as_str());

        // Without the backend (no Native tablet build, not enabled, no
        // vhci-hcd), a
        // seatless session, an accepted bridge or another request keep the
        // generic reason.
        assert!(usb_hard_device_reason(&hello, Some(absent), false, true, false).is_none());
        assert!(usb_hard_device_reason(&hello, Some(absent), false, false, true).is_none());
        assert!(usb_hard_device_reason(&hello, Some(absent), true, true, true).is_none());
        assert!(usb_hard_device_reason(&hello, None, false, true, true).is_none());
        let light = ClientHelloMsg {
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            ..hello
        };
        assert!(usb_hard_device_reason(&light, Some(absent), false, true, true).is_none());
    }

    #[test]
    fn a_host_without_native_tablet_enabled_tells_the_deck_how_to_enable_it() {
        let not_enabled = arcen_session::pier_config::NativeTabletPolicy::resolve(None)
            .disabled_reason()
            .expect("off by default");
        let reason = usb_hard_host_reason(
            TabletModeMsg::UsbTabletBridge,
            false,
            true,
            Some(not_enabled),
        )
        .expect("the administrator's switch is the reason");
        assert!(
            reason.as_str().contains("usb.native_tablet"),
            "{}",
            reason.as_str()
        );
        assert!(reason.as_str().ends_with("Use Tablet support instead."));
        assert_reason_reaches_the_operator(reason.as_str());
        // An accepted bridge, another request, a refused session or an
        // available backend keep their own reasons.
        assert!(usb_hard_host_reason(
            TabletModeMsg::UsbTabletBridge,
            true,
            true,
            Some(not_enabled)
        )
        .is_none());
        assert!(usb_hard_host_reason(
            TabletModeMsg::LocalTermination,
            false,
            true,
            Some(not_enabled)
        )
        .is_none());
        assert!(usb_hard_host_reason(
            TabletModeMsg::UsbTabletBridge,
            false,
            false,
            Some(not_enabled)
        )
        .is_none());
        assert!(usb_hard_host_reason(TabletModeMsg::UsbTabletBridge, false, true, None).is_none());
        // A reason past the wire bound leaves the generic sentence.
        assert!(usb_hard_host_reason(
            TabletModeMsg::UsbTabletBridge,
            false,
            true,
            Some(&"x".repeat(300))
        )
        .is_none());
    }

    /// The Deck (`tablet_mode_result_is_consistent`) accepts an unaccepted
    /// Native tablet request only as mouse compatibility with a reason and
    /// `reconnect_required`; otherwise it shows "inconsistent tablet mode
    /// result" and hides the reason. Every way Native tablet ends on the host
    /// (refused at attach, refused after its nodes were checked, stopped with
    /// the bulk lane) is built by `usb_bridge_ended`.
    #[test]
    fn every_ended_native_tablet_result_meets_the_decks_contract() {
        let available = TabletModeCapabilitiesMsg {
            local_termination: InputCapabilityAvailability::Available,
            usb_tablet_bridge: InputCapabilityAvailability::Available,
            disabled_mouse_compat: InputCapabilityAvailability::Available,
        };
        let accepted =
            resolve_linux_tablet_mode_result(TabletModeMsg::UsbTabletBridge, available, available);
        assert!(accepted.accepted && !accepted.reconnect_required);
        for reason in [
            arcen_usb_bridge::HardUsbSessionDenial::X11IsolationNotInForce.reason(),
            arcen_usb_bridge::HardUsbSessionDenial::X11DeviceNotVerified.reason(),
            "Hard USB stopped: the bulk stream is unavailable; mouse compatibility remains active",
            "",
        ] {
            let ended = usb_bridge_ended(&accepted, reason);
            assert_eq!(ended.requested, TabletModeMsg::UsbTabletBridge);
            assert_eq!(ended.active, TabletModeMsg::DisabledMouseCompat);
            assert!(!ended.accepted);
            assert!(ended.reconnect_required, "{reason}");
            assert!(!ended.reason.as_str().is_empty());
            if !reason.is_empty() {
                assert_eq!(ended.reason.as_str(), reason);
            }
        }
    }

    #[test]
    fn linux_tablet_mode_resolution_keeps_native_bridge_explicit() {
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
        let local = resolve_linux_tablet_mode_result(TabletModeMsg::LocalTermination, client, host);
        assert!(local.accepted);
        assert_eq!(local.active, TabletModeMsg::LocalTermination);

        let bridge = resolve_linux_tablet_mode_result(TabletModeMsg::UsbTabletBridge, client, host);
        assert!(!bridge.accepted);
        assert_eq!(bridge.active, TabletModeMsg::DisabledMouseCompat);
        assert_reason_reaches_the_operator(bridge.reason.as_str());
        assert!(bridge.reconnect_required);

        let disabled =
            resolve_linux_tablet_mode_result(TabletModeMsg::DisabledMouseCompat, client, host);
        assert!(disabled.accepted);
        assert_eq!(disabled.active, TabletModeMsg::DisabledMouseCompat);

        let unavailable_client = TabletModeCapabilitiesMsg {
            local_termination: InputCapabilityAvailability::Unavailable,
            ..client
        };
        let rejected_local = resolve_linux_tablet_mode_result(
            TabletModeMsg::LocalTermination,
            unavailable_client,
            host,
        );
        assert!(!rejected_local.accepted);
        assert_eq!(rejected_local.active, TabletModeMsg::DisabledMouseCompat);
        assert!(rejected_local.reason.as_str().contains("client did not"));
    }

    /// A right password against another user's waiting desktop is not an
    /// authentication failure: the Deck is told the desktop is waiting for
    /// its owner, without naming the owner.
    #[test]
    fn a_refused_takeover_says_why_without_blaming_the_sign_in() {
        assert_eq!(
            takeover_result(Some(resume::TakeoverOutcome::HandedOver)),
            Ok(())
        );
        let refused = takeover_result(Some(resume::TakeoverOutcome::Refused)).unwrap_err();
        assert_eq!(refused, DetachedTakeoverRefusal::AnotherUsersDesktop);
        assert_eq!(
            takeover_result(None),
            Err(DetachedTakeoverRefusal::OwnerDidNotAnswer)
        );
        let Message::Close(Some(frame)) = close_with_reason(refused.deck_reason()) else {
            panic!("a close frame");
        };
        assert_eq!(
            frame.reason.as_ref(),
            "Another user's remote desktop is waiting for its owner to reconnect; try again later."
        );
        assert!(!frame.reason.contains("authentication"));
    }

    /// A newcomer refused for a busy desktop is closed with the shared words
    /// a Deck reads as a busy host, whole (not cut to the close limit).
    #[test]
    fn a_joined_console_s_desk_is_told_from_the_hello_on_and_a_required_loss_ends_it() {
        use crate::session::launcher::ConsoleDeskNow;
        use arcen_session::console_session::desk_privacy::{DeskPrivacyRefusal, DeskPrivacyStatus};
        let (desk, _) = tokio::sync::watch::channel(ConsoleDeskNow {
            status: Some(DeskPrivacyStatus::Blanked),
            lost: None,
        });
        // Subscribed before the hello: the hello says the desk now, and a
        // change made after it (before the stream's loop) still wakes it.
        let mut updates = desk.subscribe();
        let mut told = desk_for_hello(Some(&mut updates));
        assert_eq!(told, Some(DeskPrivacyStatus::Blanked));
        assert!(!updates.has_changed().unwrap());
        desk.send_modify(|now| now.status = Some(DeskPrivacyStatus::ScreensVisible));
        assert!(updates.has_changed().unwrap());
        assert_eq!(
            desk_change(*updates.borrow_and_update(), &mut told),
            DeskChange::Tell(DeskPrivacyStatus::ScreensVisible)
        );
        // The same status again is not told twice.
        assert_eq!(
            desk_change(*updates.borrow(), &mut told),
            DeskChange::Unchanged
        );
        // A required desk lost ends the attachment with the shared reason.
        desk.send_modify(|now| now.lost = Some(DeskPrivacyRefusal::DisplaysNotDark));
        assert_eq!(
            desk_change(*updates.borrow_and_update(), &mut told),
            DeskChange::End(DeskPrivacyRefusal::DisplaysNotDark)
        );
        // A loss already waiting when the stream subscribes still wakes it.
        let mut late = desk.subscribe();
        let _ = desk_for_hello(Some(&mut late));
        assert!(late.has_changed().unwrap());
        assert_eq!(desk_for_hello(None), None);
    }

    #[test]
    fn a_busy_desktop_closes_with_the_shared_busy_reason() {
        for (sent, refusal) in [
            (SESSION_BUSY_REASON, DesktopBusyRefusal::AnotherDeckAttached),
            (
                PERSISTENT_SESSION_BUSY_REASON,
                DesktopBusyRefusal::PersistentSessionOwned,
            ),
        ] {
            let Message::Close(Some(frame)) = close_with_reason(sent) else {
                panic!("a close frame");
            };
            assert_eq!(frame.reason.as_ref(), refusal.deck_reason());
            assert_eq!(
                DesktopBusyRefusal::from_reason(frame.reason.as_ref()),
                Some(refusal)
            );
        }
    }

    /// Re-review finding #2/#1: reloaded QoS targets must publish whenever
    /// the profile/QoS state itself was committed (`SighupOutcome::
    /// state_committed`), independent of TLS or any other combined SIGHUP
    /// maintenance outcome — including a managed-log reopen or archive
    /// cleanup failure reported in the very same `handle_sighup` call.
    /// Active and future sessions must never miss a corrected threshold
    /// just because an unrelated step failed in the same signal.
    #[test]
    fn qos_targets_publish_is_gated_on_state_committed_alone() {
        let options = crate::logging::LoggingOptions::from_args(&[]).expect("logging options");
        let log_controller = crate::logging::init(&options).expect("log controller");
        let qos_targets = RwLock::new(QosTargets::default());
        let (emitter, _recorded) = LifecycleEmitter::recording();

        assert!(
            publish_qos_targets_if_logging_reloaded(
                &crate::logging::SighupOutcome::for_test(true, Vec::new()),
                &emitter,
                &log_controller,
                &qos_targets,
            ),
            "a committed state must publish qos_targets even if this SIGHUP had no other errors"
        );
        assert!(
            publish_qos_targets_if_logging_reloaded(
                &crate::logging::SighupOutcome::for_test(
                    true,
                    vec!["reopen managed log: ENOTDIR".to_string()],
                ),
                &emitter,
                &log_controller,
                &qos_targets,
            ),
            "a committed state must publish qos_targets even if an unrelated reopen/cleanup/TLS \
             step in the same SIGHUP failed"
        );
        assert!(
            !publish_qos_targets_if_logging_reloaded(
                &crate::logging::SighupOutcome::for_test(
                    false,
                    vec!["reload observability profile: parse error".to_string()],
                ),
                &emitter,
                &log_controller,
                &qos_targets,
            ),
            "an uncommitted state must never publish a stale/partial qos_targets value"
        );
    }

    /// Re-review finding #6: an IPv6 peer's zone/scope id must survive
    /// extraction from the real connection `SocketAddr`, since it is the
    /// only signal that can disambiguate a link-local peer's owning
    /// interface later at the network-probe call sites. An IPv4 peer, or
    /// an IPv6 peer with an unspecified (`0`) scope id, must normalize to
    /// `None` rather than a misleading `Some(0)`.
    #[test]
    fn peer_scope_id_extracts_ipv6_zone_and_normalizes_ipv4_and_unspecified_to_none() {
        let v6_scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            9000,
            0,
            7,
        ));
        assert_eq!(peer_scope_id(v6_scoped), Some(7));

        let v6_unscoped = SocketAddr::V6(std::net::SocketAddrV6::new(
            "2001:db8::1".parse().unwrap(),
            9000,
            0,
            0,
        ));
        assert_eq!(
            peer_scope_id(v6_unscoped),
            None,
            "an unspecified (0) scope id must normalize to None, not Some(0)"
        );

        let v4: SocketAddr = "203.0.113.9:9000".parse().unwrap();
        assert_eq!(peer_scope_id(v4), None);
    }

    /// Re-review finding #5: the Level2 (Info) 10s aggregation window must
    /// sum each tick's own delta sample, never a raw cumulative
    /// `HostCounters` total — otherwise the reported `input_events` would
    /// grow unbounded with session lifetime instead of reflecting only the
    /// last five 2s ticks.
    #[test]
    fn health_window_sums_deltas_not_cumulative_totals() {
        let mut window_frames_sent = 0;
        let mut window_frames_dropped = 0;
        let mut window_input_events = 0;
        let mut window_worst_overall = None;

        // Three ticks, each carrying only its own delta (as
        // `SessionHealth::observe` computes via `saturating_sub`), never the
        // ever-growing cumulative counter a regression might pass instead.
        for delta in [100_u64, 40, 60] {
            let sample = QosSample {
                input_events: Some(delta),
                ..QosSample::default()
            };
            accumulate_health_window(
                &mut window_frames_sent,
                &mut window_frames_dropped,
                &mut window_input_events,
                &mut window_worst_overall,
                &sample,
                None,
            );
        }
        assert_eq!(
            window_input_events, 200,
            "the window must sum the three per-tick deltas (100+40+60), not a cumulative total \
             (which would read >= the largest single cumulative counter value observed, e.g. \
             far above 200 for a long-running session)"
        );
    }

    /// Re-review finding #4: health-state transitions must carry the same
    /// explicit top-level session identity (`user`/`peer_addr`) as the 60s
    /// `HEALTH_SNAPSHOT`, routed through `emit_lifecycle_event_with_context`
    /// rather than the identity-less `emit_lifecycle_event` default.
    #[test]
    fn health_transition_uses_top_level_identity_not_the_identity_less_default() {
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let (emitter, runtime) = crate::eventlog::test_support::emitter_with_writer(
            SharedBufferWriter(Arc::clone(&buffer)),
        );
        let context = emitter.session_context(
            test_session_log_id(),
            Some("alice".to_string()),
            Some("203.0.113.5:5900".to_string()),
            Some(arcen_telemetry::HealthState::Degraded),
        );

        crate::emit_lifecycle_event_with_context(
            &emitter,
            LifecycleEventKind::HealthDegraded,
            context,
            {
                let mut fields = StructuredFields::default();
                let _ = fields.insert("dominant_cause", FieldValue::String("fps".to_string()));
                let _ = fields.insert("value", FieldValue::Integer(42));
                fields
            },
        );
        runtime
            .handle()
            .flush(Duration::from_secs(1))
            .expect("flush canonical sink");

        let text = String::from_utf8(buffer.lock().expect("buffer lock").clone())
            .expect("utf8 canonical output");
        let line = text.lines().next().expect("one canonical JSON line");
        let value: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
        assert_eq!(value["user"], serde_json::json!("alice"));
        assert_eq!(value["peer_addr"], serde_json::json!("203.0.113.5:5900"));
        assert!(
            !value["fields"]
                .as_object()
                .map(|fields| fields.contains_key("sid")
                    || fields.contains_key("user")
                    || fields.contains_key("peer_addr"))
                .unwrap_or(false),
            "identity must stay top-level, never nested inside the event's own field set"
        );
    }

    /// Finding #2 (this round): the Level2 (Info) 10s QoS window summary
    /// must carry the same explicit top-level `sid`/`user`/`host`/
    /// `peer_addr` identity context as `HEALTH_DEGRADED`/`HEALTH_SNAPSHOT`
    /// — via `LifecycleEmitter::emit_summary`'s ad-hoc `CanonicalRecord`
    /// path, never a `tracing` diagnostic macro whose fields carry no
    /// top-level identity promotion.
    #[test]
    fn qos_summary_uses_top_level_identity_via_canonical_record() {
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let (emitter, runtime) = crate::eventlog::test_support::emitter_with_writer(
            SharedBufferWriter(Arc::clone(&buffer)),
        );
        let context = emitter.session_context(
            test_session_log_id(),
            Some("alice".to_string()),
            Some("203.0.113.5:5900".to_string()),
            Some(arcen_telemetry::HealthState::Ok),
        );

        emitter.emit_summary(
            context,
            TelemetryTarget::new(arcen_telemetry::names::target::HEALTH)
                .expect("HEALTH is a canonical arcen:: target"),
            "session health 10s summary",
            OperationalProfile::Info,
            arcen_observability::session_health::window_summary_fields(
                5,
                500,
                12,
                80,
                Some(arcen_telemetry::HealthState::Ok),
            ),
        );
        runtime
            .handle()
            .flush(Duration::from_secs(1))
            .expect("flush canonical sink");

        let text = String::from_utf8(buffer.lock().expect("buffer lock").clone())
            .expect("utf8 canonical output");
        let line = text.lines().next().expect("one canonical JSON line");
        let value: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
        assert_eq!(value["user"], serde_json::json!("alice"));
        assert_eq!(value["peer_addr"], serde_json::json!("203.0.113.5:5900"));
        assert_eq!(value["profile_level"], serde_json::json!(2));
        assert_eq!(value["severity"], serde_json::json!("info"));
        assert_eq!(value["fields"]["frames_sent"], serde_json::json!(500));
        assert_eq!(value["fields"]["input_events"], serde_json::json!(80));
        assert!(
            !value["fields"]
                .as_object()
                .map(|fields| fields.contains_key("sid")
                    || fields.contains_key("user")
                    || fields.contains_key("peer_addr"))
                .unwrap_or(false),
            "identity must stay top-level, never nested inside the summary's own field set"
        );
    }

    /// Fix (this round): `emit_summary` must route through
    /// `ObservabilityHandle::emit_ad_hoc`, which assigns the *same*
    /// process-wide canonical `sequence` counter used by
    /// `emit_lifecycle`/`emit_context` — a 10s QoS summary interleaved
    /// with `ServiceStart`/`ServiceStop` lifecycle events must produce
    /// three unique, strictly increasing `sequence` values in one
    /// canonical stream, never a separate self-consistent-but-disjoint
    /// counter.
    #[test]
    fn qos_summary_and_lifecycle_events_share_one_increasing_sequence() {
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let (emitter, runtime) = crate::eventlog::test_support::emitter_with_writer(
            SharedBufferWriter(Arc::clone(&buffer)),
        );

        crate::emit_lifecycle_event(
            &emitter,
            LifecycleEventKind::ServiceStart,
            eventlog::random_correlation_id(),
            {
                let mut fields = StructuredFields::default();
                let _ = fields.insert("component", FieldValue::String("arcen-pier".to_string()));
                fields
            },
        );

        let summary_context = emitter.session_context(
            test_session_log_id(),
            Some("alice".to_string()),
            Some("203.0.113.5:5900".to_string()),
            Some(arcen_telemetry::HealthState::Ok),
        );
        emitter.emit_summary(
            summary_context,
            TelemetryTarget::new(arcen_telemetry::names::target::HEALTH)
                .expect("HEALTH is a canonical arcen:: target"),
            "session health 10s summary",
            OperationalProfile::Info,
            arcen_observability::session_health::window_summary_fields(
                5,
                500,
                12,
                80,
                Some(arcen_telemetry::HealthState::Ok),
            ),
        );

        crate::emit_lifecycle_event(
            &emitter,
            LifecycleEventKind::ServiceStop,
            eventlog::random_correlation_id(),
            {
                let mut fields = StructuredFields::default();
                let _ = fields.insert("component", FieldValue::String("arcen-pier".to_string()));
                let _ = fields.insert(
                    "reason_class",
                    FieldValue::String("signal_shutdown".to_string()),
                );
                let _ = fields.insert("uptime_ms", FieldValue::Integer(0));
                fields
            },
        );

        runtime
            .handle()
            .flush(Duration::from_secs(1))
            .expect("flush canonical sink");

        let text = String::from_utf8(buffer.lock().expect("buffer lock").clone())
            .expect("utf8 canonical output");
        let sequences: Vec<u64> = text
            .lines()
            .map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
                value["sequence"]
                    .as_u64()
                    .expect("every canonical record carries a numeric sequence")
            })
            .collect();
        assert_eq!(
            sequences.len(),
            3,
            "ServiceStart, the QoS summary, and ServiceStop must each produce one record"
        );
        let mut sorted = sequences.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            sequences.len(),
            "every sequence value must be unique: {sequences:?}"
        );
        assert!(
            sequences.windows(2).all(|pair| pair[0] < pair[1]),
            "sequence values must be strictly increasing in emission order: {sequences:?}"
        );
    }

    fn microphone_frame(
        codec: AudioCodec,
        sequence: u32,
        timestamp_ms: u32,
        generation: u32,
    ) -> Vec<u8> {
        let header = arcen_protocol::encode_microphone_header(arcen_protocol::MicrophoneHeader {
            codec,
            sequence,
            timestamp_ms,
            generation,
        })
        .unwrap();
        let payload_len = match codec {
            AudioCodec::Pcm => arcen_protocol::MICROPHONE_PCM_BYTES,
            AudioCodec::Opus => 32,
        };
        let mut frame = header.to_vec();
        frame.resize(frame.len() + payload_len, 0x5a);
        frame
    }

    #[test]
    fn microphone_ingress_rejects_large_malformed_and_wrong_codec_frames() {
        let mut ingress = MicrophoneIngressValidator::new(AudioCodec::Pcm, 41);
        assert_eq!(
            ingress.validate(&vec![0; MAX_INBOUND_WS_MESSAGE]),
            Err(MicrophoneIngressRejection::Malformed)
        );
        assert_eq!(
            ingress.validate(&[FrameType::AudioUpstream as u8]),
            Err(MicrophoneIngressRejection::Malformed)
        );
        assert_eq!(
            ingress.validate(&microphone_frame(AudioCodec::Opus, 1, 20, 41)),
            Err(MicrophoneIngressRejection::Codec)
        );
        assert!(ingress
            .validate(&microphone_frame(AudioCodec::Pcm, 1, 20, 41))
            .is_ok());
    }

    #[test]
    fn microphone_generation_is_restart_unique_and_rejects_stale_replay() {
        let before_restart = microphone_generation_from_entropy([1, 2, 3, 4]).unwrap();
        let after_restart = microphone_generation_from_entropy([4, 3, 2, 1]).unwrap();
        assert_ne!(before_restart, after_restart);
        assert!(microphone_generation_from_entropy([0; 4]).is_none());

        let mut ingress = MicrophoneIngressValidator::new(AudioCodec::Pcm, after_restart);
        assert_eq!(
            ingress.validate(&microphone_frame(AudioCodec::Pcm, 1, 20, before_restart)),
            Err(MicrophoneIngressRejection::Sequence(
                MicrophoneFrameDecision::WrongGeneration
            ))
        );
        assert!(ingress
            .validate(&microphone_frame(AudioCodec::Pcm, 1, 20, after_restart))
            .is_ok());
        assert_eq!(
            ingress.validate(&microphone_frame(AudioCodec::Pcm, 1, 20, after_restart)),
            Err(MicrophoneIngressRejection::Sequence(
                MicrophoneFrameDecision::Duplicate
            ))
        );
    }

    #[test]
    fn server_shutdown_budget_covers_complete_microphone_cleanup() {
        assert!(SHUTDOWN_DISPLAY_DRAIN_TIMEOUT > crate::microphone_input::MICROPHONE_CLEANUP_BOUND);
    }

    #[test]
    fn microphone_telemetry_queue_accumulates_and_resets_drop_count() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let sink = LinuxTransportTelemetrySink {
            sender,
            dropped: Arc::clone(&dropped),
        };
        sink.try_snapshot(MicrophoneStats::default(), false, Duration::ZERO, "running");
        sink.try_snapshot(MicrophoneStats::default(), false, Duration::ZERO, "running");
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        let first = receiver.recv().unwrap();
        assert_eq!(first.stats.telemetry_drops, 0);
        sink.try_snapshot(MicrophoneStats::default(), true, Duration::ZERO, "test");
        let final_snapshot = receiver.recv().unwrap();
        assert_eq!(final_snapshot.stats.telemetry_drops, 1);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn rejected_discontinuity_does_not_move_microphone_ordering_anchor() {
        let mut ingress = MicrophoneIngressValidator::new(AudioCodec::Pcm, 41);
        assert!(ingress
            .validate(&microphone_frame(AudioCodec::Pcm, 1, 20, 41))
            .is_ok());
        assert_eq!(
            ingress.validate(&microphone_frame(AudioCodec::Pcm, 100, 2_000, 41)),
            Err(MicrophoneIngressRejection::Sequence(
                MicrophoneFrameDecision::Discontinuity
            ))
        );
        assert!(
            MicrophoneIngressRejection::Sequence(MicrophoneFrameDecision::Discontinuity)
                .terminates_stream()
        );
        assert_eq!(
            ingress.validate(&microphone_frame(AudioCodec::Pcm, 101, 2_020, 41)),
            Err(MicrophoneIngressRejection::Sequence(
                MicrophoneFrameDecision::Discontinuity
            ))
        );
        assert!(
            !MicrophoneIngressRejection::Sequence(MicrophoneFrameDecision::WrongGeneration)
                .terminates_stream()
        );
    }

    #[test]
    fn parse_display_update_accepts_only_its_own_type() {
        let update = parse_display_update(
            r#"{"type":"display_update","sequence":3,"width":1512,"height":944,"scale":1.0,"reason":"fullscreen"}"#,
        )
        .expect("well-formed display_update parses");
        assert_eq!(update.sequence, 3);
        assert_eq!(update.width, 1512);
        assert_eq!(update.height, 944);
        // Every other control type — even ones that parse structurally thanks
        // to serde defaults — must not be treated as a resize.
        assert!(parse_display_update(r#"{"type":"quality_settings"}"#).is_none());
        assert!(parse_display_update(r#"{"type":"health_ping"}"#).is_none());
        assert!(parse_display_update("not json").is_none());
    }

    #[tokio::test]
    async fn display_update_result_reports_actual_streaming_size() {
        let (sender, mut receiver) = ControlSender::channel(3);
        send_display_update_result(&sender, 9, false, 1512, 982, "invalid resolution");
        let message = receiver.recv().await.expect("ack queued");
        let WriterControl::Message(Message::Text(text)) = message else {
            panic!("ack must be a text frame");
        };
        let ack: DisplayUpdateResultMsg = serde_json::from_str(&text).unwrap();
        assert_eq!(ack.sequence, 9);
        assert!(!ack.accepted);
        assert_eq!((ack.width, ack.height), (1512, 982));
        assert_eq!(ack.message, "invalid resolution");
    }

    #[test]
    fn accepted_display_update_result_has_exact_v3_json() {
        assert_eq!(
            authoritative_display_update_result_json(9, 1512, 982).as_deref(),
            Some(
                r#"{"type":"display_update_result","sequence":9,"accepted":true,"width":1512,"height":982,"message":""}"#
            )
        );
    }

    #[test]
    fn a_resize_may_only_downgrade_wayland_speed_never_upgrade() {
        use arcen_media::video::PipelineId;
        let speed = ResolvedMediaPlan {
            fps: 60,
            ..resolved_media_plan()
        };
        let mut auto_at_bigger = speed;
        auto_at_bigger.width = 3840;
        auto_at_bigger.height = 2160;
        auto_at_bigger.fps = 30;
        // Speed resized to a size without evidence continues as Auto.
        assert!(resize_keeps_contract(
            speed,
            auto_at_bigger,
            Some(PipelineId::Speed),
            Some(PipelineId::Auto)
        ));
        // Any other contract change still ends the generation.
        let mut other = auto_at_bigger;
        other.backend = EncoderBackend::OpenH264;
        assert!(!resize_keeps_contract(
            speed,
            other,
            Some(PipelineId::Speed),
            Some(PipelineId::Auto)
        ));
        // Auto never becomes Speed on a resize, nor faster: the capture is
        // asked for Auto at no more than Auto's served rate (see
        // `apply_resized_epoch_evidence` and the test below), so the smaller
        // qualified size is served as Auto at 30 again.
        let mut auto_smaller = auto_at_bigger;
        auto_smaller.width = 1600;
        auto_smaller.height = 1000;
        assert!(resize_keeps_contract(
            auto_at_bigger,
            auto_smaller,
            Some(PipelineId::Auto),
            Some(PipelineId::Auto)
        ));
        // Served faster than before, Auto would change the contract: that is
        // why the request is capped rather than the comparison relaxed.
        assert!(!resize_keeps_contract(
            auto_at_bigger,
            ResolvedMediaPlan {
                fps: 60,
                ..auto_smaller
            },
            Some(PipelineId::Auto),
            Some(PipelineId::Auto)
        ));
        assert!(!resize_keeps_contract(
            auto_at_bigger,
            speed,
            Some(PipelineId::Auto),
            Some(PipelineId::Speed)
        ));
        // Xorg epochs state no admission: geometry only, as before.
        assert!(resize_keeps_contract(
            speed,
            ResolvedMediaPlan {
                width: 1280,
                ..speed
            },
            None,
            None
        ));
        assert!(!resize_keeps_contract(speed, auto_at_bigger, None, None));
    }

    /// What a Wayland capture serves for `config` at `width`x`height`: the
    /// shared selection and admission capenc runs (`WaylandPipeline::select`
    /// from the priority, `max_fps` from the requested rate, the host copy
    /// rate-qualified only by the `capture-rate` evidence the Pier passed).
    fn wayland_capture_serves(
        config: &capenc::CapencConfig,
        attached: ResolvedMediaPlan,
        width: u32,
        height: u32,
    ) -> (ResolvedMediaPlan, arcen_media::video::PipelineId) {
        use arcen_media::video::{
            admit_capture_source, pipeline_for_epoch, AdmissionRequest, CaptureBackend,
            CapturePixelFormat, CaptureSourceEvidence, CopyPath, CursorEvidence, EncoderCapability,
            GpuMatch, PipelineId, SourceColour, SourceFact, StreamingPreset,
        };
        let preset = match pipeline_for_epoch(
            config.video_selection,
            attached.video,
            config.motion_priority,
        ) {
            Some(PipelineId::Speed) => StreamingPreset::Speed,
            Some(PipelineId::Auto) => StreamingPreset::Auto,
            other => panic!("an SDR8 request selects Auto or Speed, not {other:?}"),
        };
        let qualified_rate = config
            .capture_rates_by_codec
            .iter()
            .find(|(codec, _, _)| codec == &config.codec)
            .map(|(_, rate, _)| *rate);
        let source = CaptureSourceEvidence {
            backend: CaptureBackend::PipeWire,
            format: CapturePixelFormat::Bgrx8,
            colour: SourceColour::UNKNOWN,
            sample_precision: SourceFact::Unknown,
            output_hdr_active: SourceFact::Unknown,
            copy_path: CopyPath::HostCopy,
            gpu: GpuMatch::Unknown,
            sustained_fps: qualified_rate.map_or(SourceFact::Unknown, SourceFact::Authoritative),
            cursor: CursorEvidence::Composited,
        };
        let admission = admit_capture_source(
            AdmissionRequest {
                preset,
                requested_codec: VideoCodec::H264,
                width,
                height,
                max_fps: config.fps,
                sdr_transfer: arcen_media::TransferCharacteristics::Bt709,
            },
            &source,
            &EncoderCapability {
                backend: EncoderBackend::NativeNvenc,
                limits: EncoderBackend::NativeNvenc.contract(),
            },
        );
        let served = admission.served().expect("a host copy serves SDR8");
        (
            ResolvedMediaPlan {
                width,
                height,
                fps: served.fps_ceiling,
                ..attached
            },
            served.pipeline,
        )
    }

    #[test]
    fn a_speed_attachment_served_as_auto_by_a_resize_can_resize_back_at_autos_rate() {
        use arcen_media::video::{CaptureRateEvidence, MotionPriority, PipelineId};
        let qualified = |config: &capenc::CapencConfig, width: u32, height: u32| {
            // The record holds 60 fps at A (1920x1080) and nothing at B.
            if (width, height) == (1920, 1080) {
                vec![(config.codec.clone(), 60, CaptureRateEvidence::Measured)]
            } else {
                Vec::new()
            }
        };
        // Speed at 60 at A, pinned as the session pins its active config.
        let start = capenc::test_support::wayland_config(60, true);
        let (mut current_plan, mut served) = {
            let mut first = start.clone();
            first.capture_rates_by_codec = qualified(&first, 1920, 1080);
            wayland_capture_serves(&first, resolved_media_plan(), 1920, 1080)
        };
        assert_eq!((served, current_plan.fps), (PipelineId::Speed, 60));
        let mut active = start.pinned_to_active_plan(
            &current_plan,
            EncoderRequest::NativeNvenc,
            EncodeIntent::Interactive,
            MotionPriority::Motion,
        );
        // A -> B -> A, each epoch built as the resize path builds it.
        let mut sizes = Vec::new();
        for (width, height) in [(2560, 1440), (1920, 1080), (2560, 1440), (1920, 1080)] {
            let mut resize_config = active.clone();
            resize_config.width = width;
            resize_config.height = height;
            let rates = qualified(&resize_config, width, height);
            resize_config.apply_resized_epoch_evidence(Some(served), current_plan.fps, rates);
            let (plan, served_after) =
                wayland_capture_serves(&resize_config, current_plan, width, height);
            assert!(
                resize_keeps_contract(current_plan, plan, Some(served), Some(served_after)),
                "{width}x{height}: {served:?} at {} -> {served_after:?} at {}",
                current_plan.fps,
                plan.fps
            );
            sizes.push((served_after, plan.fps));
            current_plan = plan;
            served = served_after;
            active = resize_config;
        }
        // Served as Auto at 30 from the first resize on, never upgraded,
        // never raised, every size accepted.
        assert_eq!(sizes, vec![(PipelineId::Auto, 30); 4]);
    }

    #[test]
    fn resize_contract_allows_only_geometry_to_change() {
        let current = resolved_media_plan();
        let mut resized = current;
        resized.width = 1280;
        resized.height = 720;
        assert!(resize_contract_matches(current, resized));
        assert_eq!(
            concrete_encoder_for(current),
            Some(EncoderRequest::NativeNvenc)
        );

        resized.backend = EncoderBackend::OpenH264;
        assert!(!resize_contract_matches(current, resized));
        assert_eq!(
            concrete_encoder_for(resized),
            Some(EncoderRequest::SoftwareH264)
        );
        resized.backend = EncoderBackend::MediaFoundationHardware;
        assert_eq!(concrete_encoder_for(resized), None);
    }

    #[tokio::test]
    async fn writer_barrier_follows_earlier_control() {
        let (sender, mut receiver) = ControlSender::channel(2);
        assert!(
            sender
                .send_required(Message::Text("before".into()), "test")
                .await
        );
        let barrier = tokio::spawn({
            let sender = sender.clone();
            async move { sender.barrier().await }
        });

        assert!(matches!(
            receiver.recv().await,
            Some(WriterControl::Message(Message::Text(text))) if text == "before"
        ));
        let Some(WriterControl::Barrier(complete)) = receiver.recv().await else {
            panic!("barrier must follow earlier control");
        };
        complete.send(()).expect("barrier waiter remains live");
        assert!(barrier.await.expect("barrier task completes"));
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
        assert_eq!(resumable_write_timeout(60), WS_SEND_TIMEOUT);
    }

    #[test]
    fn cleanup_time_consumes_loss_anchored_window_and_exact_deadline_drains() {
        let loss_observed_at = MonotonicMillis::new(10_000);
        let end = AttachmentEnd {
            reason: SessionEndReason::TransportError,
            transport_loss_observed_at: Some(loss_observed_at),
            reached_usable: true,
        };
        let mut reconnect = DirectReconnect::new(ReconnectPolicy::new(1).unwrap());
        let _ = reconnect.apply(
            ReconnectEvent::UnexpectedLoss,
            end.transport_loss_observed_at.unwrap(),
        );
        let (deadline, timer_generation) = match reconnect.state() {
            ReconnectState::Detached {
                deadline,
                timer_generation,
            } => (deadline, timer_generation),
            state => panic!("unexpected reconnect state: {state:?}"),
        };
        assert_eq!(deadline, MonotonicMillis::new(11_000));

        let actions = reconnect.apply(
            ReconnectEvent::DeadlineReached { timer_generation },
            deadline,
        );
        assert!(actions.restore_leases);
        assert!(actions.stop_media);
        assert!(actions.revoke_grant);
        assert!(!actions.hold_restore_leases);
    }

    #[test]
    fn the_pam_password_leaves_the_response_into_a_wiped_buffer_before_any_check() {
        let mut response = AuthResponse::pam("artist", "correct horse");
        let password = take_pam_credential(&mut response);
        assert!(response.credential.is_empty());
        assert_eq!(password.as_str(), "correct horse");
        assert!(auth::validate_pam_request(&response, &password).is_ok());
        assert!(auth::validate_pam_request(&response, "").is_err());
    }

    #[test]
    fn resume_route_never_falls_through_to_pam() {
        for mut response in [
            AuthResponse::resume("malformed", "malformed"),
            AuthResponse::resume("00".repeat(32), "tampered"),
        ] {
            response.credential = "must-not-reach-pam".to_string();
            assert_eq!(
                authentication_route(&response),
                AuthenticationRoute::ResumeRegistry
            );
            assert!(auth::validate_pam_response(&response).is_err());
        }
        assert_eq!(
            authentication_route(&AuthResponse::pam("artist", "password")),
            AuthenticationRoute::Pam
        );
    }

    #[test]
    fn resume_is_advertised_only_when_wired_and_enabled() {
        assert!(!build_auth_request(None, false, false, None).supports_resume());
        let initial = build_auth_request(None, true, false, None);
        assert!(initial.supports_resume());
        assert!(initial.multi_monitor_v1_offer().is_none());
        assert!(!serde_json::to_value(&initial)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("multi_monitor_v1"));
        let detached = build_auth_request(None, true, true, None);
        assert!(detached.supports_resume());
        assert!(detached.disclaimer.is_none());
    }

    #[test]
    fn build_auth_request_serializes_a_present_multi_monitor_offer() {
        use arcen_protocol::messages::{
            AuthMultiMonitorOfferMsg, MultiMonitorCarrierMsg, RotationMsg,
        };
        let offer = AuthMultiMonitorOfferMsg::new(
            2,
            vec![RotationMsg::Degrees0],
            vec![MultiMonitorCarrierMsg::PerMonitorReliableStream],
        )
        .expect("valid offer");
        let request = build_auth_request(None, false, false, Some(offer));
        assert!(request.multi_monitor_v1_offer().is_some());
        assert!(serde_json::to_value(&request)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("multi_monitor_v1"));
    }

    #[test]
    fn multi_monitor_gate_offers_nothing_before_heads_are_discovered() {
        // Multi-display is on by default, but a default config has no heads
        // until startup discovery finds them, so nothing is offered yet.
        let gate = multi_monitor_gate(&Config {
            desktop_mode: arcen_session::console_session::DesktopMode::Dedicated,
            ..Config::default()
        });
        assert!(gate.advertise_enabled);
        assert!(gate.inventory.is_none());
    }

    #[test]
    fn a_joined_console_offers_its_heads_and_plans_console_outputs() {
        // A Deck that matches its layout gets one stream per monitor on the
        // console's own outputs (ADR 0025 §6); a single-display Deck still
        // gets the whole screen.
        let config = Config {
            multi_monitor: crate::config::LinuxMultiMonitorConfig {
                advertise_enabled: true,
                heads: vec!["DFP-0".to_owned(), "DFP-1".to_owned()],
                ..crate::config::LinuxMultiMonitorConfig::default()
            },
            encoder: EncoderRequest::NativeNvenc,
            ..Config::default()
        };
        assert!(config.joins_console());
        let gate = multi_monitor_gate(&config);
        assert!(gate.console);
        let offer = multi_monitor::build_offer(&gate).expect("the console offers its heads");
        assert_eq!(offer.max_monitors(), 2);
        assert_eq!(
            config.output_index(),
            arcen_media::capenc_stream::WHOLE_SCREEN_OUTPUT_INDEX
        );
    }

    #[test]
    fn multi_monitor_gate_degrades_to_disabled_when_config_is_invalid() {
        // CLI/config-load-time validation already rejects unknown head
        // tokens (see `cli::validate_gpu_head`), so this exercises the
        // helper's own defensive fallback in case that earlier validation is
        // ever bypassed (e.g. a future hot-reload path).
        let config = Config {
            multi_monitor: crate::config::LinuxMultiMonitorConfig {
                advertise_enabled: true,
                heads: vec!["not-a-real-head".to_owned()],
                ..crate::config::LinuxMultiMonitorConfig::default()
            },
            ..Config::default()
        };
        let gate = multi_monitor_gate(&config);
        assert!(!gate.advertise_enabled);
        assert!(gate.inventory.is_none());
    }

    #[test]
    fn multi_monitor_offer_is_produced_through_the_server_wiring_once_fully_opted_in() {
        // Full operator opt-in now genuinely produces an offer: the
        // hardcoded carrier gate in `media::multi_capenc` is `true` now that
        // Carrier A is fully wired end to end, and an explicit encoder pin
        // (required by the fail-closed encoder-policy gate: `Auto`/`Mf`
        // withhold the offer) is the only remaining thing standing between
        // legacy behavior and an offer.
        let config = Config {
            multi_monitor: crate::config::LinuxMultiMonitorConfig {
                advertise_enabled: true,
                heads: vec!["DFP-0".to_owned(), "DFP-1".to_owned()],
                ..crate::config::LinuxMultiMonitorConfig::default()
            },
            encoder: EncoderRequest::NativeNvenc,
            desktop_mode: arcen_session::console_session::DesktopMode::Dedicated,
            ..Config::default()
        };
        let gate = multi_monitor_gate(&config);
        assert!(gate.advertise_enabled);
        assert!(multi_monitor::build_offer(&gate).is_some());
    }

    #[test]
    fn resumed_attachment_forces_fresh_idr_and_only_transport_loss_detaches() {
        assert!(attachment_requires_fresh_idr(true));
        assert!(!attachment_requires_fresh_idr(false));
        // A resume keeps a mid-session resize; a sign-in aligns.
        assert!(!aligns_outputs_at_attach(true));
        assert!(aligns_outputs_at_attach(false));
        assert!(resumable_transport_loss(SessionEndReason::TransportError));
        assert!(resumable_transport_loss(
            SessionEndReason::ReadLivenessTimeout
        ));
        assert!(resumable_transport_loss(SessionEndReason::WriterEnded));
        assert!(!resumable_transport_loss(SessionEndReason::ClientClosed));
        assert!(!resumable_transport_loss(SessionEndReason::MediaEnded));
        assert!(!resumable_transport_loss(SessionEndReason::HostShutdown));
        // #464: a transport that ends while the service stops is the stop.
        assert_eq!(
            during_service_stop(SessionEndReason::TransportError, true),
            SessionEndReason::HostShutdown
        );
        assert_eq!(
            during_service_stop(SessionEndReason::MediaEnded, true),
            SessionEndReason::HostShutdown
        );
        assert_eq!(
            during_service_stop(SessionEndReason::ClientClosed, true),
            SessionEndReason::ClientClosed
        );
        assert_eq!(
            during_service_stop(SessionEndReason::TransportError, false),
            SessionEndReason::TransportError
        );
        assert!(!resumable_transport_loss(during_service_stop(
            SessionEndReason::TransportError,
            true
        )));
    }

    #[test]
    fn concurrent_outputs_get_no_speed_evidence() {
        // Even with Speed requested: no output of a multi-monitor capture
        // may admit Speed on single-output (or inferred) rates.
        let speed = Config {
            requested_pipeline: Some(arcen_media::video::PipelineId::Speed),
            ..Config::default()
        };
        assert!(multi_output_speed_evidence(&speed).is_empty());
        assert!(multi_output_speed_evidence(&Config::default()).is_empty());
    }

    #[test]
    fn resolve_input_raster_prefers_a_committed_multi_monitor_plans_combined_virtual_size() {
        // Even when a stale display-guard raster or a narrower primary-only
        // media plan size is also available, the combined multi-monitor
        // virtual desktop always wins: the absolute pointer/pen device must
        // span every applied monitor, not just the primary one.
        assert_eq!(
            resolve_input_raster(Some((7680, 1080)), Some((1920, 1080)), (2560, 1440)),
            (7680, 1080)
        );
        assert_eq!(
            resolve_input_raster(Some((3200, 1080)), None, (1920, 1080)),
            (3200, 1080)
        );
    }

    #[test]
    fn resolve_input_raster_falls_back_to_the_display_guards_raster_without_a_multi_monitor_plan() {
        assert_eq!(
            resolve_input_raster(None, Some((1920, 1080)), (1280, 720)),
            (1920, 1080)
        );
    }

    #[test]
    fn resolve_input_raster_falls_back_to_the_media_plan_size_legacy_behavior_unaffected() {
        assert_eq!(resolve_input_raster(None, None, (1920, 1080)), (1920, 1080));
    }

    fn three_head_topology_plan() -> LinuxTopologyPlan {
        use crate::display::topology::LinuxMonitorPlan;
        use arcen_media::{Rotation, TopologyGeneration};
        let head = |session_monitor_id: u16, name: &str, x: i32, primary: bool| LinuxMonitorPlan {
            refresh_hz: 60,
            width_mm: 0,
            height_mm: 0,
            session_monitor_id: SessionMonitorId::new(session_monitor_id)
                .expect("nonzero session monitor id"),
            client_display_id: name.to_owned(),
            head: format!("DFP-{}", session_monitor_id - 1),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            logical_rect: arcen_media::LogicalRect::new(
                arcen_media::LogicalPoint::from_pixels(i64::from(x), 0).expect("logical origin"),
                arcen_media::LogicalSize::from_pixels(1920, 1080).expect("logical size"),
            )
            .expect("logical rect"),
            physical_size: arcen_media::PhysicalSize::new(1920, 1080).expect("physical size"),
            scale: arcen_media::Scale120::new(120).expect("unit scale"),
            rotation: Rotation::Degrees0,
            primary,
            quality_intent: arcen_protocol::messages::MonitorQualityIntentMsg::BandwidthOptimized,
            mode_token: "1920x1080".to_owned(),
        };
        LinuxTopologyPlan {
            backend: crate::display::topology::LinuxTopologyBackend::DedicatedXorg,
            generation: TopologyGeneration::new(1).expect("nonzero generation"),
            virtual_width: 5760,
            virtual_height: 1080,
            monitors: vec![
                head(1, "primary", 0, true),
                head(2, "second", 1920, false),
                head(3, "third", 3840, false),
            ],
        }
    }

    #[test]
    fn only_a_narrowed_wide_preset_sheds_its_full_colour_marks() {
        use arcen_protocol::messages::StreamPipeline;
        let ask = |pipeline: Option<StreamPipeline>| {
            let mut response = AuthResponse::pam("artist", "credential");
            response.initial_video = Some(arcen_protocol::messages::InitialVideoRequestMsg {
                quality: QualitySettings {
                    max_fps: 30,
                    codec: "h265".to_string(),
                    chroma: "yuv444".to_string(),
                    video_selection: arcen_protocol::messages::VideoSelectionIntent::ColorFidelity,
                    bit_depth: "10".to_string(),
                    color_range: "full".to_string(),
                    color_matrix: "bt709".to_string(),
                    encode_intent: "quality".to_string(),
                    ..QualitySettings::default()
                },
                capabilities: arcen_protocol::messages::ClientVideoCapabilitiesMsg {
                    h264: true,
                    h265: true,
                    yuv444: true,
                    main10: true,
                    full_range: true,
                    ..arcen_protocol::messages::ClientVideoCapabilitiesMsg::default()
                },
                pipeline,
            });
            response
        };
        let served = |chroma: &str| Config {
            chroma: chroma.to_owned(),
            ..Config::default()
        };
        assert!(wide_preset_served_narrower(
            &ask(Some(StreamPipeline::Grading)),
            &served("yuv420")
        ));
        // A colour-fidelity request without a pipeline name is Grading to the Pier.
        assert!(wide_preset_served_narrower(&ask(None), &served("yuv420")));
        assert!(!wide_preset_served_narrower(
            &ask(Some(StreamPipeline::Grading)),
            &served("yuv444")
        ));
        assert!(!wide_preset_served_narrower(
            &AuthResponse::pam("artist", "credential"),
            &served("yuv420")
        ));
    }

    #[test]
    fn a_wide_preset_served_as_auto_drops_its_full_colour_marks() {
        use arcen_protocol::messages::{MonitorQualityIntentMsg, MultiMonitorCarrierMsg};
        let mut plan = three_head_topology_plan();
        plan.backend = crate::display::topology::LinuxTopologyBackend::VirtualOutputs;
        plan.monitors[0].quality_intent = MonitorQualityIntentMsg::FullColorRequired;
        plan.monitors[1].quality_intent = MonitorQualityIntentMsg::FullColorRequired;
        let outcome = multi_monitor::MultiMonitorOutcome::Planned {
            plan,
            carrier: MultiMonitorCarrierMsg::MuxedReliableStream,
        };
        let sid = CorrelationId::from_uuid_v4_bytes([7; 16]);
        let multi_monitor::MultiMonitorOutcome::Planned { plan, carrier } =
            without_wide_full_color_requirement(outcome, &sid)
        else {
            panic!("the planned topology stays planned");
        };
        assert_eq!(carrier, MultiMonitorCarrierMsg::MuxedReliableStream);
        let intents = plan
            .monitors
            .iter()
            .map(|monitor| monitor.quality_intent)
            .collect::<Vec<_>>();
        assert_eq!(
            intents,
            [
                MonitorQualityIntentMsg::HostDefault,
                MonitorQualityIntentMsg::HostDefault,
                MonitorQualityIntentMsg::BandwidthOptimized,
            ]
        );
        assert_eq!(
            without_wide_full_color_requirement(
                multi_monitor::MultiMonitorOutcome::NotRequested,
                &sid
            ),
            multi_monitor::MultiMonitorOutcome::NotRequested
        );
    }

    #[test]
    fn host_pointer_positions_land_on_the_heads_stream_and_skip_rotated_heads() {
        let mut plan = three_head_topology_plan();
        plan.monitors[2].rotation = arcen_media::Rotation::Degrees90;
        let layout = x11_pointer_layout(&plan);
        let second = layout.locate(1920 + 100, 200).expect("located");
        assert!(second.on_stream);
        assert_eq!((second.monitor_id, second.x, second.y), (2, 100, 200));
        assert_eq!(second.generation, 1);
        let rotated = layout.locate(3840 + 10, 10).expect("located");
        assert!(!rotated.on_stream, "a rotated head leaves the Deck its own");
    }

    #[test]
    fn skip_metamode_resize_for_multi_monitor_is_true_for_a_committed_three_head_plan() {
        // The exact gate `run_ws` checks before ever constructing an
        // `NvControl`/calling `MetaModeGuard::apply_with_hold` — proving a
        // committed 3-head plan (the same plan a fresh attach *and* a
        // reconnect both carry, per `SessionRegistry::acquire` reusing the
        // original `Create`'s plan unchanged) always takes the skip path,
        // so the legacy single-viewport MetaMode resize — and therefore
        // `build_viewport_metamode` — is never reached for either attach or
        // reconnect.
        let plan = three_head_topology_plan();
        assert!(skip_metamode_resize_for_multi_monitor(Some(&plan)));
    }

    #[test]
    fn skip_metamode_resize_for_multi_monitor_is_false_without_a_committed_plan() {
        // Legacy single-monitor sessions (no committed multi-monitor plan
        // in the lease, or no lease at all) are unaffected: they still take
        // the resize branch exactly as before this fix.
        assert!(!skip_metamode_resize_for_multi_monitor(None));
    }

    #[test]
    fn an_admitted_topology_reattached_to_a_plan_less_desktop_is_refused() {
        // The exact pier-linux.example.internal combination behind the reported
        // "host reported v4 / Unavailable": a Match-My-Layout connect whose
        // topology *was* admitted, reattaching inside the reconnect window to
        // a desktop an earlier plan-less connect created. ADR-0009 makes
        // admission atomic, so this must refuse rather than silently serve
        // the single-primary subset.
        assert!(admitted_multi_monitor_topology_was_discarded(Some(2), None));
    }

    #[test]
    fn an_admitted_topology_that_was_committed_is_not_refused() {
        let plan = three_head_topology_plan();
        assert!(!admitted_multi_monitor_topology_was_discarded(
            Some(3),
            Some(&plan)
        ));
    }

    #[test]
    fn a_session_that_never_offered_multi_monitor_is_not_refused() {
        // Every legacy/single-primary connect: nothing was admitted, so there
        // is nothing to have been discarded and the legacy path is untouched.
        assert!(!admitted_multi_monitor_topology_was_discarded(None, None));
    }

    #[test]
    fn the_multi_monitor_reattach_refusal_survives_the_close_frame_budget() {
        // The refusal names the user's recovery step, so it is only useful if
        // it reaches the client whole: `close_with_reason` silently truncates
        // at 120 bytes.
        let Message::Close(Some(frame)) = close_with_reason(MULTI_MONITOR_REATTACH_REFUSAL) else {
            panic!("close_with_reason must produce a close frame with a reason");
        };
        assert_eq!(frame.reason.as_ref(), MULTI_MONITOR_REATTACH_REFUSAL);
    }

    #[test]
    fn pipeline_refusal_becomes_specific_close_reason() {
        let reason = arcen_media::video::software_fallback_decision(
            Some(arcen_media::video::PipelineId::Grading),
            arcen_protocol::messages::VideoSelectionIntent::ColorFidelity,
        )
        .reason();
        assert_eq!(
            capenc_start_close_reason(&capenc::CapencStartError::PipelineRefused(reason)),
            reason
        );
    }

    #[test]
    fn generic_capenc_start_errors_keep_generic_close_reason() {
        assert_eq!(
            capenc_start_close_reason(&capenc::CapencStartError::InvalidConfig(
                "internal parser detail".to_string()
            )),
            CAPTURE_ENCODER_INIT_FAILED
        );
    }

    #[test]
    fn multi_monitor_pipeline_refusal_preserves_specific_close_reason() {
        let reason = arcen_media::video::software_fallback_decision(
            Some(arcen_media::video::PipelineId::Hdr),
            arcen_protocol::messages::VideoSelectionIntent::ColorFidelity,
        )
        .reason();
        let error = multi_capenc::MultiCapencStartError::PipelineStartFailed {
            session_monitor_id: arcen_media::SessionMonitorId::new(2).expect("monitor"),
            head: "DFP-1".to_string(),
            output_index: 1,
            failure_index: 0,
            source: capenc::CapencStartError::PipelineRefused(reason),
            rollback_failures: Vec::new(),
        };
        assert_eq!(multi_capenc_start_close_reason(&error), reason);
    }

    #[test]
    fn multi_monitor_generic_start_errors_keep_generic_close_reason() {
        let error = multi_capenc::MultiCapencStartError::PipelineStartFailed {
            session_monitor_id: arcen_media::SessionMonitorId::new(2).expect("monitor"),
            head: "DFP-1".to_string(),
            output_index: 1,
            failure_index: 0,
            source: capenc::CapencStartError::InvalidConfig("internal".to_string()),
            rollback_failures: Vec::new(),
        };
        assert_eq!(
            multi_capenc_start_close_reason(&error),
            CAPTURE_ENCODER_INIT_FAILED
        );
    }

    #[test]
    fn multi_monitor_attachment_must_terminate_desktop_when_it_never_became_usable() {
        // The very first attachment against a freshly committed plan
        // (never yet proven usable) that failed to reach a usable state
        // (capenc/READY/mux/applied-capability/ServerHello never all
        // succeeded) must never be `disconnect`-preserved for reconnect:
        // the exact same broken plan would just be retried and fail
        // identically forever. A subsequent retry (fresh `Create`) starts
        // from a fresh, unproven plan/session — see
        // `multi_monitor_ever_usable_defaults_false_for_a_fresh_desktop` in
        // `session::lifecycle`.
        let plan = three_head_topology_plan();
        assert!(multi_monitor_attachment_must_terminate_desktop(
            false,
            false,
            Some(&plan)
        ));
        // A reconfigurable Wayland desktop is moved to the next sign-in's
        // outputs instead; it keeps its applications.
        let mut virtual_outputs = plan;
        virtual_outputs.backend = crate::display::topology::LinuxTopologyBackend::VirtualOutputs;
        assert!(!multi_monitor_attachment_must_terminate_desktop(
            false,
            false,
            Some(&virtual_outputs)
        ));
    }

    fn kept_after(
        end: AttachmentEnd,
        ever_usable: bool,
        plan: Option<&LinuxTopologyPlan>,
        pier_stopping: bool,
    ) -> bool {
        CreatedDesktopFate::after_attachment(end, ever_usable, plan, pier_stopping).keeps_desktop()
    }

    fn kept_after_hold(
        end: AttachmentEnd,
        ever_usable: bool,
        plan: Option<&LinuxTopologyPlan>,
        hold_end: ResumeHoldEnd,
    ) -> bool {
        let mut fate = CreatedDesktopFate::after_attachment(end, ever_usable, plan, false);
        fate.hold_ended(hold_end);
        fate.keeps_desktop()
    }

    fn held_loss(reached_usable: bool) -> AttachmentEnd {
        AttachmentEnd {
            reason: SessionEndReason::TransportError,
            transport_loss_observed_at: Some(MonotonicMillis::new(1_000)),
            reached_usable,
        }
    }

    #[test]
    fn a_resumable_attachment_ended_by_media_keeps_its_created_desktop() {
        let usable = |reason| AttachmentEnd {
            reason,
            transport_loss_observed_at: None,
            reached_usable: true,
        };
        // A resize or capture replacement that could not continue ended the
        // GNOME session with it (e2e8-wayland-windowed-resize); it is kept.
        assert!(kept_after(
            usable(SessionEndReason::MediaEnded),
            true,
            None,
            false
        ));
        // A freshly committed Xorg multi-monitor plan that never served is
        // still not kept: it would fail the same way on every sign-in.
        let plan = three_head_topology_plan();
        assert!(!kept_after(
            AttachmentEnd::terminal(SessionEndReason::MediaEnded),
            false,
            Some(&plan),
            false
        ));
    }

    #[test]
    fn a_resume_deck_that_quits_keeps_its_created_desktop() {
        let usable = |reason| AttachmentEnd {
            reason,
            transport_loss_observed_at: None,
            reached_usable: true,
        };
        // #594: a Deck app (resume opted in) that quit ended the GNOME
        // (Wayland) desktop it had signed in to, its applications with it.
        for reason in [
            SessionEndReason::ClientClosed,
            SessionEndReason::ProtocolError,
            SessionEndReason::InputLost,
            SessionEndReason::TransportError,
            SessionEndReason::HostShutdown,
        ] {
            assert!(kept_after(usable(reason), true, None, false), "{reason:?}");
        }
        // A Pier that stops ends its desktops, whatever ended the attachment.
        assert!(!kept_after(
            usable(SessionEndReason::ClientClosed),
            true,
            None,
            true
        ));
    }

    #[test]
    fn a_resume_hold_that_ends_unresumed_keeps_its_created_desktop() {
        // #594: the reconnect window running out ended the desktop the hold
        // had locked for its Deck.
        for hold_end in [
            ResumeHoldEnd::WindowExpired,
            ResumeHoldEnd::ResumeRefused,
            ResumeHoldEnd::OwnerFailed,
        ] {
            assert!(
                kept_after_hold(held_loss(true), true, None, hold_end),
                "{hold_end:?}"
            );
        }
        for hold_end in [
            ResumeHoldEnd::NativeSessionEnded,
            ResumeHoldEnd::PierStopping,
        ] {
            assert!(
                !kept_after_hold(held_loss(true), true, None, hold_end),
                "{hold_end:?}"
            );
        }
    }

    #[test]
    fn a_hold_that_runs_out_never_keeps_a_committed_plan_that_never_served() {
        // A transport loss before a fresh DedicatedXorg multi-monitor plan
        // ever served is held for the resume; when the hold ends unresumed
        // the desktop must still end, or every reconnect rejoins the broken
        // plan (`multi_monitor_attachment_must_terminate_desktop`).
        let plan = three_head_topology_plan();
        for hold_end in [
            ResumeHoldEnd::WindowExpired,
            ResumeHoldEnd::ResumeRefused,
            ResumeHoldEnd::OwnerFailed,
            ResumeHoldEnd::Console(
                arcen_session::console_session::detached_hold::HoldEnd::DeskTookOver,
            ),
        ] {
            assert!(
                !kept_after_hold(held_loss(false), false, Some(&plan), hold_end),
                "{hold_end:?}"
            );
        }
        // The same plan, once it has served, is kept like any other desktop.
        assert!(kept_after_hold(
            held_loss(false),
            true,
            Some(&plan),
            ResumeHoldEnd::WindowExpired
        ));
    }

    #[test]
    fn a_non_resumable_departure_locks_the_created_desktop_it_keeps() {
        use arcen_session::desktop_session::lock::{CreatedDetach, DetachLock, LockPolicy};
        let lock = |displaced, terminates| {
            DetachLock::on_detach(
                non_resumable_created_detach(displaced, terminates),
                LockPolicy::HonourUserSettings,
            )
        };
        // A clean leave, a Deck crash or a host failure keeps the desktop:
        // it is locked.
        assert_eq!(
            non_resumable_created_detach(false, false),
            CreatedDetach::KeptForSignIn
        );
        assert_eq!(lock(false, false), DetachLock::Lock);
        // A same-account newcomer that displaced it may still be refused
        // before its own unlock: locked too.
        assert_eq!(
            non_resumable_created_detach(true, false),
            CreatedDetach::HandedOver
        );
        assert_eq!(lock(true, false), DetachLock::Lock);
        // A never-usable multi-monitor desktop ends: nothing to lock.
        assert_eq!(
            non_resumable_created_detach(false, true),
            CreatedDetach::Ends
        );
        assert_ne!(lock(false, true), DetachLock::Lock);
    }

    #[test]
    fn multi_monitor_attachment_must_terminate_desktop_is_false_once_usable() {
        // Once the attachment genuinely reached a usable state, an
        // ordinary end (client closed, transport loss, media ended mid
        // session, etc.) is just a normal disconnect — the desktop and its
        // proven-working committed plan are preserved for reconnect exactly
        // as before this fix. `ever_usable` is irrelevant here — the
        // function must never terminate once `reached_usable` is true.
        let plan = three_head_topology_plan();
        assert!(!multi_monitor_attachment_must_terminate_desktop(
            true,
            false,
            Some(&plan)
        ));
        assert!(!multi_monitor_attachment_must_terminate_desktop(
            true,
            true,
            Some(&plan)
        ));
    }

    #[test]
    fn multi_monitor_attachment_must_terminate_desktop_preserves_a_desktop_already_proven_usable() {
        // A *later* reconnect's own early pre-usable failure, on a desktop
        // that already reached usable at least once earlier in its
        // lifetime (`ever_usable`), must not nuke a known-healthy desktop
        // over what is far more likely an ordinary transient hiccup on
        // this one reconnect attempt — it is preserved via the existing
        // `disconnect` (persist for reconnect) policy instead, exactly
        // like a legacy session.
        let plan = three_head_topology_plan();
        assert!(!multi_monitor_attachment_must_terminate_desktop(
            false,
            true,
            Some(&plan)
        ));
    }

    #[test]
    fn multi_monitor_attachment_must_terminate_desktop_is_false_for_legacy_single_monitor() {
        // Legacy single-monitor sessions have no committed, fixed,
        // verbatim-reused topology to poison — their media plan is always
        // recomputed fresh per attempt — so a pre-usable failure there
        // keeps the existing `disconnect` (persist for reconnect) behavior
        // completely unchanged, regardless of `reached_usable` or
        // `ever_usable`.
        assert!(!multi_monitor_attachment_must_terminate_desktop(
            false, false, None
        ));
        assert!(!multi_monitor_attachment_must_terminate_desktop(
            false, true, None
        ));
        assert!(!multi_monitor_attachment_must_terminate_desktop(
            true, false, None
        ));
        assert!(!multi_monitor_attachment_must_terminate_desktop(
            true, true, None
        ));
    }

    #[test]
    fn attachment_end_terminal_never_reports_usable() {
        // Every early return inside `run_attachment` is constructed via
        // `AttachmentEnd::terminal`, which must always report
        // `reached_usable: false` — the single final `AttachmentEnd { .. }`
        // literal built after the live session-serving select loop runs is
        // the only place that ever asserts `true` (see
        // `multi_monitor_attachment_must_terminate_desktop`'s reliance on
        // this distinction).
        for reason in [
            SessionEndReason::ClientClosed,
            SessionEndReason::ReadLivenessTimeout,
            SessionEndReason::TransportError,
            SessionEndReason::ProtocolError,
            SessionEndReason::MediaEnded,
            SessionEndReason::WriterEnded,
            SessionEndReason::HostShutdown,
            SessionEndReason::ResumeAuthorityFailure,
            SessionEndReason::InputLost,
        ] {
            assert!(!AttachmentEnd::terminal(reason).reached_usable);
        }
    }

    #[tokio::test]
    async fn only_a_lasting_input_loss_ends_the_attachment() {
        use crate::input::wayland::{InjectorLoss, InjectorStatus};
        let (sender, receiver) =
            tokio::sync::watch::channel(InjectorStatus::Connected { connection: 1 });
        let mut status = Some(receiver);
        let quick = Duration::from_millis(50);
        sender.send_replace(InjectorStatus::Reconnecting { attempt: 1 });
        assert!(
            tokio::time::timeout(quick, wait_for_input_loss(&mut status))
                .await
                .is_err(),
            "reconnecting is not a loss"
        );
        sender.send_replace(InjectorStatus::Lost(InjectorLoss::Closed));
        assert!(
            tokio::time::timeout(quick, wait_for_input_loss(&mut status))
                .await
                .is_err(),
            "the injector closing with its attachment is not a loss"
        );
        sender.send_replace(InjectorStatus::Lost(InjectorLoss::Superseded));
        assert_eq!(
            tokio::time::timeout(quick, wait_for_input_loss(&mut status))
                .await
                .unwrap(),
            InjectorLoss::Superseded
        );
        drop(sender);
        let (closed_sender, closed_receiver) =
            tokio::sync::watch::channel(InjectorStatus::Connected { connection: 1 });
        drop(closed_sender);
        let mut gone = Some(closed_receiver);
        assert!(tokio::time::timeout(quick, wait_for_input_loss(&mut gone))
            .await
            .is_err());
        assert!(gone.is_none(), "a finished injector is no longer watched");
        let mut uinput = None;
        assert!(
            tokio::time::timeout(quick, wait_for_input_loss(&mut uinput))
                .await
                .is_err()
        );
    }

    struct NonReadingSink;

    fn resolved_media_plan() -> ResolvedMediaPlan {
        ResolvedMediaPlan {
            backend: EncoderBackend::NativeNvenc,
            video: VideoConfiguration {
                codec: VideoCodec::H264,
                chroma: ChromaSubsampling::Yuv420,
                bit_depth: BitDepth::Eight,
                range: ColorRange::Limited,
                matrix: ColorMatrix::Bt709,
                primaries: arcen_media::ColorPrimaries::Bt709,
                transfer: arcen_media::TransferCharacteristics::Bt709,
            },
            width: 1920,
            height: 1080,
            fps: 60,
            codecs: arcen_media::CodecSet::from_slice(&[VideoCodec::H264, VideoCodec::H265]),
            chroma: arcen_media::ChromaSet::from_slice(&[
                ChromaSubsampling::Yuv420,
                ChromaSubsampling::Yuv444,
            ]),
            bit_depths: EncoderBackend::NativeNvenc.contract().bit_depths,
            ranges: EncoderBackend::NativeNvenc.contract().ranges,
            cursor_mode: CursorMode::Local,
            cursor_in_video: false,
        }
    }

    #[test]
    fn speed_quality_echo_uses_served_contract_not_raw_detail_token() {
        let plan = resolved_media_plan();
        let contract = served_pipeline_contract_for_quality(
            Some(arcen_media::video::PipelineId::Speed),
            plan,
            arcen_media::video::MotionPriority::Detail,
            Some(plan.backend.accelerator_class()),
            false,
        )
        .expect("Speed served contract");
        assert_eq!(contract.intent, EncodeIntent::Interactive);
        assert_eq!(
            contract.priority,
            arcen_media::video::MotionPriority::Motion
        );
        assert_eq!(contract.encoder_buffer_frames, 1.0);
    }

    #[test]
    fn linux_multi_monitor_mixed_nvenc_openh264_serves_software() {
        let primary = resolved_media_plan();
        let mut secondary = resolved_media_plan();
        secondary.backend = EncoderBackend::OpenH264;
        secondary.fps = 30;
        let mut cfg = Config {
            requested_pipeline: Some(arcen_media::video::PipelineId::Speed),
            ..Config::default()
        };
        cfg.codec_pinned = false;
        cfg.variant_pinned = false;

        let aggregate = aggregate_plan_acceleration([&primary, &secondary]);
        assert_eq!(
            aggregate,
            Some(arcen_media::video::AcceleratorClass::Software)
        );
        assert_eq!(
            served_stream_pipeline_for_backend(
                &cfg,
                &primary,
                arcen_media::video::MotionPriority::Motion,
                aggregate,
            ),
            arcen_protocol::messages::ServedStreamPipeline::Software,
            "any software monitor must badge the whole session as software fallback"
        );
    }

    #[test]
    fn linux_multi_monitor_all_nvenc_preserves_product_pipeline() {
        let primary = resolved_media_plan();
        let secondary = resolved_media_plan();
        let mut cfg = Config {
            requested_pipeline: Some(arcen_media::video::PipelineId::Speed),
            ..Config::default()
        };
        cfg.codec_pinned = false;
        cfg.variant_pinned = false;

        let aggregate = aggregate_plan_acceleration([&primary, &secondary]);
        assert_eq!(
            aggregate,
            Some(arcen_media::video::AcceleratorClass::Hardware)
        );
        assert_eq!(
            served_stream_pipeline_for_backend(
                &cfg,
                &primary,
                arcen_media::video::MotionPriority::Motion,
                aggregate,
            ),
            arcen_protocol::messages::ServedStreamPipeline::Speed
        );
    }

    #[test]
    fn an_admitted_capture_labels_the_served_pipeline_not_the_request() {
        // A Speed request the Wayland provider served as Auto: the request
        // path alone would label it Speed from the requested pipeline and
        // motion priority.
        let primary = resolved_media_plan();
        let cfg = Config {
            requested_pipeline: Some(arcen_media::video::PipelineId::Speed),
            codec_pinned: false,
            variant_pinned: false,
            ..Config::default()
        };
        let by_request = || {
            served_stream_pipeline_for_backend(
                &cfg,
                &primary,
                arcen_media::video::MotionPriority::Motion,
                Some(primary.backend.accelerator_class()),
            )
        };
        assert_eq!(
            by_request(),
            arcen_protocol::messages::ServedStreamPipeline::Speed
        );
        let (notice, _) = arcen_media::video::CaptureAdmissionNotice::parse(
            "[capenc] ADMISSION version=1 requested=speed requested_fps=60 \
             decision=downgrade reason=copy_path_not_rate_qualified served=auto codec=h264 \
             fps=30 transform=sdr8-rgb colour=assumed cursor_mode=host capture=pipewire \
             copy_path=host-copy cursor=composited measured_fps=unmeasured node=36 \
             format=bgrx8 width=1920 height=1080 memory=host-shared",
        )
        .unwrap();
        let epoch = notice.served().and_then(|served| served.epoch());
        assert_eq!(
            epoch.map(|epoch| epoch.priority),
            Some(arcen_media::video::MotionPriority::Detail)
        );
        assert_eq!(
            served_pipeline_from_admission(epoch, by_request),
            arcen_protocol::messages::ServedStreamPipeline::Auto
        );
        // Without an admission (Xorg) the request path is unchanged.
        assert_eq!(
            served_pipeline_from_admission(None, by_request),
            arcen_protocol::messages::ServedStreamPipeline::Speed
        );
    }

    #[test]
    fn linux_single_monitor_served_pipeline_is_unchanged() {
        let primary = resolved_media_plan();
        let mut cfg = Config {
            requested_pipeline: Some(arcen_media::video::PipelineId::Speed),
            ..Config::default()
        };
        cfg.codec_pinned = false;
        cfg.variant_pinned = false;

        let single = served_stream_pipeline_for_backend(
            &cfg,
            &primary,
            arcen_media::video::MotionPriority::Motion,
            Some(primary.backend.accelerator_class()),
        );
        let aggregate = served_stream_pipeline_for_backend(
            &cfg,
            &primary,
            arcen_media::video::MotionPriority::Motion,
            aggregate_plan_acceleration([&primary]),
        );
        assert_eq!(aggregate, single);
    }

    mod color_negotiation {
        use super::*;
        use crate::cli::ColorPolicy;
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
            let plan = resolved_media_plan();
            let video = VideoConfiguration {
                codec: VideoCodec::H265,
                chroma: ChromaSubsampling::Yuv420,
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
            // `resolved_media_plan`'s NVENC backend contract has no 12-bit
            // entry at all -- no NVIDIA GPU encodes 12-bit at any
            // subsampling.
            let plan = resolved_media_plan();
            let video = VideoConfiguration {
                codec: VideoCodec::H265,
                chroma: ChromaSubsampling::Yuv444,
                bit_depth: BitDepth::Twelve,
                range: ColorRange::Full,
                matrix: ColorMatrix::Bt709,
                primaries: arcen_media::ColorPrimaries::Bt709,
                transfer: arcen_media::TransferCharacteristics::Bt709,
            };
            assert!(!color_contract_is_servable(video, &plan));
        }

        #[test]
        fn identity_matrix_is_rejected_when_the_backend_cannot_encode_it() {
            let mut plan = resolved_media_plan();
            plan.backend = EncoderBackend::OpenH264; // identity_matrix: false
            plan.chroma = arcen_media::ChromaSet::from_slice(&[ChromaSubsampling::Yuv444]);
            let video = VideoConfiguration {
                codec: VideoCodec::H264,
                chroma: ChromaSubsampling::Yuv444,
                bit_depth: BitDepth::Eight,
                range: ColorRange::Limited,
                matrix: ColorMatrix::Identity,
                primaries: arcen_media::ColorPrimaries::Bt709,
                transfer: arcen_media::TransferCharacteristics::Bt709,
            };
            assert!(!color_contract_is_servable(video, &plan));
        }

        #[test]
        fn coherent_and_backend_supported_contract_is_servable() {
            let plan = resolved_media_plan();
            let video = VideoConfiguration {
                codec: VideoCodec::H265,
                chroma: ChromaSubsampling::Yuv444,
                bit_depth: BitDepth::Ten,
                range: ColorRange::Full,
                matrix: ColorMatrix::Bt709,
                primaries: arcen_media::ColorPrimaries::Bt709,
                transfer: arcen_media::TransferCharacteristics::Bt709,
            };
            assert!(color_contract_is_servable(video, &plan));
        }
    }

    #[tokio::test]
    async fn root_pump_ending_tears_down_the_mux_before_a_sibling_frame_can_leak() {
        // The exact scenario the primary/root pump's `on_ended` hook exists
        // for: a sibling monitor has a frame already buffered and ready to
        // go the whole time, right when the root monitor's own pipeline
        // ends (capenc's frame channel closes, ending this pump normally).
        let (root_idr, _root_idr_rx) = fake_idr();
        let root_queue = Arc::new(FrameQueue::new(root_idr));
        let (sibling_idr, _sibling_idr_rx) = fake_idr();
        let sibling_queue = Arc::new(FrameQueue::new(sibling_idr));
        sibling_queue.enqueue(vec![0xAB], true);

        let mux = Arc::new(
            MonitorMux::new(vec![
                (
                    SessionMonitorId::new(1).expect("nonzero"),
                    Arc::clone(&root_queue),
                ),
                (
                    SessionMonitorId::new(2).expect("nonzero"),
                    Arc::clone(&sibling_queue),
                ),
            ])
            .expect("two distinct monitor ids"),
        );

        let (frames_tx, frames_rx) = mpsc::channel::<crate::media::annexb::AccessUnit>(4);
        let pump = spawn_frame_pump(
            resolved_media_plan(),
            frames_rx,
            Arc::clone(&root_queue),
            None,
            1,
            1,
            1,
            Some(Arc::clone(&mux)),
        );

        // The root pipeline ends: capenc's stdout pipe closes, so
        // `frames_rx.recv()` returns `None` and the pump's loop exits
        // normally — exactly like a dying/crashed capenc child would.
        drop(frames_tx);
        assert_eq!(pump.await.unwrap(), SessionEndReason::MediaEnded);

        // By the time this pump's `JoinHandle` resolves, its `on_ended`
        // hook has already run (it is sequenced inside the same task,
        // before the return) — so the sibling's already-buffered frame
        // must already be gone, not merely "about to be gone" on some
        // other, independently scheduled task.
        assert_eq!(
            mux.dequeue().await,
            None,
            "a sibling's already-buffered frame must never leak after the root pump ends"
        );
    }

    #[tokio::test]
    async fn secondary_pump_ending_tears_down_the_mux_before_a_sibling_frame_can_leak() {
        // Mirrors `root_pump_ending_tears_down_the_mux_before_a_sibling_frame_
        // can_leak`, but for a *secondary* monitor (id 2 of 3) ending
        // instead of the primary/root (id 1): every applied monitor's own
        // pump now gets the exact same inline `on_ended` hook — there is no
        // longer a special "only the root gets the strong guarantee, every
        // other monitor gets a looser detached watcher" split.
        let (idr_1, _idr_1_rx) = fake_idr();
        let queue_1 = Arc::new(FrameQueue::new(idr_1));
        // Sibling 1 (the primary; never ends in this test) already has a
        // frame buffered and ready to go the entire time.
        queue_1.enqueue(vec![0xAB], true);

        let (idr_2, _idr_2_rx) = fake_idr();
        let queue_2 = Arc::new(FrameQueue::new(idr_2));

        let (idr_3, _idr_3_rx) = fake_idr();
        let queue_3 = Arc::new(FrameQueue::new(idr_3));
        // Sibling 3 (another secondary; never ends either) also has a
        // frame buffered and ready to go the entire time.
        queue_3.enqueue(vec![0xCD], true);

        let mux = Arc::new(
            MonitorMux::new(vec![
                (
                    SessionMonitorId::new(1).expect("nonzero"),
                    Arc::clone(&queue_1),
                ),
                (
                    SessionMonitorId::new(2).expect("nonzero"),
                    Arc::clone(&queue_2),
                ),
                (
                    SessionMonitorId::new(3).expect("nonzero"),
                    Arc::clone(&queue_3),
                ),
            ])
            .expect("three distinct monitor ids"),
        );

        let (frames_tx, frames_rx) = mpsc::channel::<crate::media::annexb::AccessUnit>(4);
        let secondary_pump = spawn_frame_pump(
            resolved_media_plan(),
            frames_rx,
            Arc::clone(&queue_2),
            None,
            2,
            1,
            1,
            Some(Arc::clone(&mux)),
        );

        // Monitor 2's pipeline ends (capenc's stdout pipe closes) while
        // both of its siblings already have buffered, ready-to-send
        // frames.
        drop(frames_tx);
        // Awaiting the `JoinHandle` this function returns directly (rather
        // than via any wrapper/watcher task) proves the spawned pump task
        // actually completes on its own — nothing is left running forever
        // waiting on it, and there is no separate task to leak.
        assert_eq!(secondary_pump.await.unwrap(), SessionEndReason::MediaEnded);

        // By the time that `.await` resolves, `on_ended` has already run
        // (sequenced inside the same task, before the return) — neither
        // sibling's already-buffered frame may leak out afterward.
        assert_eq!(
            mux.dequeue().await,
            None,
            "a sibling's already-buffered frame must never leak after a secondary pump ends"
        );
    }

    impl futures_util::Sink<Message> for NonReadingSink {
        type Error = Infallible;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            unreachable!("non-reading sink never becomes ready")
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

    struct RecordingSink(Arc<StdMutex<Vec<Message>>>);

    impl futures_util::Sink<Message> for RecordingSink {
        type Error = Infallible;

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

    #[tokio::test]
    async fn a_video_request_is_resolved_only_after_the_password() {
        use arcen_protocol::messages::{
            ClientVideoCapabilitiesMsg, InitialVideoRequestMsg, QualitySettings,
            VideoSelectionIntent,
        };
        use arcen_session::auth_throttle::{AttemptOutcome, THROTTLED_MESSAGE};

        // An account already backing off: its password is never checked.
        let account = "refusal-order-test";
        for _ in 0..8 {
            if let Ok(attempt) = AUTH_THROTTLE.begin(None, account) {
                attempt.finish(AttemptOutcome::Refused);
            }
        }
        let mut response = AuthResponse::pam(account, "password");
        response.initial_video = Some(InitialVideoRequestMsg {
            quality: QualitySettings {
                msg_type: "quality_settings".to_owned(),
                video_selection: VideoSelectionIntent::ColorFidelity,
                codec: "h265".to_owned(),
                chroma: "yuv444".to_owned(),
                bit_depth: "10".to_owned(),
                ..Default::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h265: true,
                main10: true,
                ..Default::default()
            },
            pipeline: None,
        });
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let mut sink = RecordingSink(Arc::clone(&sent));
        let (emitter, _recorded) = LifecycleEmitter::recording();
        let outcome = authenticate_pam_response(
            &mut sink,
            &Config::default(),
            Arc::new(Semaphore::new(1)),
            "203.0.113.7:40000",
            &emitter,
            response,
            CorrelationId::from_uuid_v4_bytes([7; 16]),
        )
        .await;
        assert!(outcome.is_err());
        let sent = sent.lock().unwrap();
        let [Message::Text(answer)] = sent.as_slice() else {
            panic!("one auth_result: {sent:?}");
        };
        let answer: AuthResult = serde_json::from_str(answer).unwrap();
        // The unservable request was not looked at: the Deck learns only
        // that the sign-in was refused.
        assert_eq!(answer.message, THROTTLED_MESSAGE);
        assert!(!answer.success);
        assert!(!answer.session_setup_failed);
    }

    #[tokio::test]
    async fn a_session_setup_refusal_names_its_reason_and_is_not_a_failed_sign_in() {
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let mut sink = RecordingSink(Arc::clone(&sent));
        assert!(
            send_session_setup_refusal(
                &mut sink,
                &SetupRefusal::video_request("initial video request selects yuv444"),
            )
            .await
        );
        let sent = sent.lock().unwrap();
        let [Message::Text(answer)] = sent.as_slice() else {
            panic!("one auth_result: {sent:?}");
        };
        let answer: AuthResult = serde_json::from_str(answer).unwrap();
        assert!(!answer.success);
        assert!(answer.session_setup_failed);
        assert_eq!(
            answer.message,
            "video_request_refused: initial video request selects yuv444"
        );
    }

    fn closed_clipboard_queue() -> Arc<ClipboardWriterQueue> {
        let queue = ClipboardWriterQueue::new();
        queue.close();
        queue
    }

    fn test_audio_control() -> AudioControl {
        let policy = AudioPolicy {
            opus_available: true,
            pcm_available: true,
        };
        let stream = policy.resolve(None, true, 128);
        AudioControl::new(true, false, true, None, stream)
    }

    fn registered_resume() -> (Arc<SessionRegistry>, ResumeBindings, ActiveHostSessionId) {
        let (session_registry, bindings, active_session_id, _commands) =
            registered_resume_with_owner();
        (session_registry, bindings, active_session_id)
    }

    fn registered_resume_with_owner() -> (
        Arc<SessionRegistry>,
        ResumeBindings,
        ActiveHostSessionId,
        mpsc::UnboundedReceiver<OwnerCommand>,
    ) {
        let session_registry = SessionRegistry::new(None).unwrap();
        let mut response = AuthResponse::resume("03".repeat(32), "placeholder");
        response.screen_width = 1_920;
        response.screen_height = 1_080;
        let (disclaimer_digest, disclaimer_version) = resume::no_disclaimer_binding().unwrap();
        let bindings = ResumeBindings {
            host_identity: HostIdentity::new("spki-sha256:test-host").unwrap(),
            active_session_id: ActiveHostSessionId::new("linux-logind:c7").unwrap(),
            native_principal: NativePrincipal::Linux {
                uid: 1_001,
                logind_session_id: LogindSessionId::new("c7").unwrap(),
            },
            holder_nonce: arcen_identity::DeckHolderNonce::new([3; 32]),
            disclaimer_digest,
            disclaimer_version,
            topology: TopologyBinding::from_response(&response).unwrap(),
        };
        let active_session_id = bindings.active_session_id.clone();
        let (owner, commands) = mpsc::unbounded_channel();
        session_registry
            .resume()
            .issue_initial(
                bindings.clone(),
                ReconnectPolicy::new(1).unwrap(),
                owner,
                &CorrelationId::from_uuid_v4_bytes([1; 16]),
            )
            .unwrap();
        (session_registry, bindings, active_session_id, commands)
    }

    #[tokio::test]
    async fn a_fresh_same_account_sign_in_takes_over_only_a_detached_session() {
        let (session_registry, bindings, active_session_id, mut commands) =
            registered_resume_with_owner();
        let account = |name: &str, uid: u32| crate::session::identity::UserIdentity {
            username: name.to_owned(),
            uid,
            gid: uid,
            supplementary_groups: Vec::new(),
            home: std::path::PathBuf::from("/home/alice"),
            shell: std::path::PathBuf::from("/bin/bash"),
        };
        // Attached: never asked; the liveness proof decides instead.
        assert!(session_registry
            .resume()
            .request_takeover("alice", 1_001)
            .is_none());

        session_registry
            .resume()
            .mark_detached(&active_session_id)
            .unwrap();
        // The detached owner (alice, uid 1001) answers with the shared policy
        // over canonical identities and hands over.
        let owner = tokio::spawn({
            let session_registry = Arc::clone(&session_registry);
            let active_session_id = active_session_id.clone();
            async move {
                while let Some(command) = commands.recv().await {
                    if let OwnerCommand::TakeOver {
                        claimant,
                        claimant_uid,
                        reply,
                    } = command
                    {
                        let outcome = match arcen_session::direct_reconnect::fresh_sign_in(
                            account_principal("alice", 1_001),
                            account_principal(&claimant, claimant_uid),
                            arcen_session::direct_reconnect::SessionAttachment::Detached,
                        ) {
                            arcen_session::direct_reconnect::FreshSignIn::TakeOverDetached => {
                                hand_over_displaced_session(
                                    session_registry.resume(),
                                    &active_session_id,
                                    None,
                                )
                                .await;
                                resume::TakeoverOutcome::HandedOver
                            }
                            _ => resume::TakeoverOutcome::Refused,
                        };
                        let _ = reply.send(outcome);
                    }
                }
            }
        });
        assert_eq!(
            take_over_detached_session(&session_registry, &account("mallory", 1_002)).await,
            Err(DetachedTakeoverRefusal::AnotherUsersDesktop),
            "another account is refused"
        );
        assert_eq!(
            take_over_detached_session(&session_registry, &account("alice", 2_001)).await,
            Err(DetachedTakeoverRefusal::AnotherUsersDesktop),
            "a name alone is not the account"
        );
        assert!(session_registry
            .resume()
            .resume_handshake_available()
            .unwrap());
        // However the Deck typed it (`Alice`, `alice@corp.example`,
        // `CORP\alice`), PAM and NSS resolve it to this account; only that
        // canonical identity reaches the takeover.
        assert_eq!(
            take_over_detached_session(&session_registry, &account("alice", 1_001)).await,
            Ok(())
        );
        assert!(!session_registry
            .resume()
            .resume_handshake_available()
            .unwrap());
        let rejection = session_registry
            .resume()
            .superseded_rejection(&bindings.holder_nonce)
            .expect("the old Deck's grant is refused with a reason");
        assert_eq!(rejection.message, resume::TAKEN_OVER_REASON);
        assert!(session_registry
            .resume()
            .superseded_rejection(&arcen_identity::DeckHolderNonce::new([9; 32]))
            .is_none());
        owner.abort();
    }

    #[tokio::test]
    async fn no_incumbent_is_judged_while_a_resume_is_validated() {
        let permits = Arc::new(Semaphore::new(1));
        let _held = Arc::clone(&permits).try_acquire_owned().unwrap();
        let record = arcen_transport::quic::IncumbentAttachment::new();
        let started = std::time::Instant::now();
        assert!(
            acquire_session_slot(&permits, &record, Some("1001#alice"), true)
                .await
                .is_none()
        );
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn the_incumbent_key_is_the_resolved_account() {
        let identity = crate::session::identity::UserIdentity {
            username: "alice".to_owned(),
            uid: 1_001,
            gid: 1_001,
            supplementary_groups: Vec::new(),
            home: std::path::PathBuf::from("/home/alice"),
            shell: std::path::PathBuf::from("/bin/bash"),
        };
        assert_eq!(account_key(&identity), "1001#alice");
    }

    #[tokio::test]
    async fn tls_configuration_is_complete_before_bind() {
        let order = Arc::new(StdMutex::new(Vec::new()));
        let loaded = Arc::clone(&order);
        let ready = Arc::clone(&order);
        let bound = Arc::clone(&order);
        let result = initialize_tls_before_bind(
            || {
                loaded.lock().unwrap().push("load");
                Ok("tls")
            },
            |value| {
                assert_eq!(*value, "tls");
                ready.lock().unwrap().push("ready");
            },
            || async move {
                bound.lock().unwrap().push("bind");
                Ok("listener")
            },
        )
        .await
        .expect("prepared");
        assert_eq!(result, ("tls", "listener"));
        assert_eq!(*order.lock().unwrap(), ["load", "ready", "bind"]);

        let bind_called = Cell::new(false);
        let failed = initialize_tls_before_bind(
            || Err::<(), _>(std::io::Error::other("TLS failed")),
            |_| {},
            || async {
                bind_called.set(true);
                Ok(())
            },
        )
        .await;
        assert!(failed.is_err());
        assert!(!bind_called.get());
    }

    #[test]
    fn non_reading_client_control_flood_stays_bounded() {
        let (sender, receiver) = ControlSender::channel(3);
        for sequence in 0..10_000u64 {
            let message =
                Message::Text(format!(r#"{{"type":"health_pong","sequence":{sequence}}}"#));
            sender.send_best_effort(message, "health_test");
        }

        assert_eq!(
            receiver.len(),
            3,
            "mailbox cannot exceed configured capacity"
        );
        assert_eq!(
            sender.dropped(),
            9_997,
            "all excess health controls are dropped"
        );
    }

    #[test]
    fn inbound_websocket_messages_are_bounded_for_preauth_clients() {
        let config = ws_config();
        assert_eq!(config.max_message_size, Some(MAX_INBOUND_WS_MESSAGE));
        assert_eq!(config.max_frame_size, Some(MAX_INBOUND_WS_MESSAGE));
        assert_eq!(
            arcen_session::session_admission::PREAUTH_CAPACITY * config.max_message_size.unwrap(),
            16 * (arcen_protocol::CHUNK_BYTES + arcen_protocol::CLIPBOARD_HEADER_SIZE)
        );
    }

    #[tokio::test]
    async fn critical_control_fails_with_bounded_timeout_for_non_reader() {
        let mut sink = NonReadingSink;
        let sent = send_critical_control_with_timeout(
            &mut sink,
            Message::Text("critical".into()),
            "critical_test",
            Duration::from_millis(5),
        )
        .await;
        assert!(!sent);
    }

    #[tokio::test]
    async fn refresh_successor_send_failure_returns_authority_failure_and_reopens_after_cleanup() {
        let (session_registry, bindings, active_session_id) = registered_resume();
        let (_control_tx, control_rx) = mpsc::channel(1);
        let reason = tokio::time::timeout(
            Duration::from_millis(100),
            lane_workers::control_lane_writer(
                NonReadingSink,
                control_rx,
                Some(ResumeRefreshContext {
                    session_registry: Arc::clone(&session_registry),
                    active_session_id: active_session_id.clone(),
                    window_secs: 0,
                }),
                Duration::from_millis(5),
                arcen_transport::quic::LaneSenderSlot::new(
                    arcen_protocol::lanes::LaneRole::InputCursor,
                ),
                arcen_transport::quic::LaneSenderSlot::new(
                    arcen_protocol::lanes::LaneRole::BulkAux,
                ),
            ),
        )
        .await
        .expect("refresh send failure must be bounded");
        assert_eq!(reason, SessionEndReason::ResumeAuthorityFailure);
        assert!(!session_registry
            .resume()
            .resume_handshake_available()
            .unwrap());

        session_registry
            .resume()
            .complete_drain(&active_session_id)
            .unwrap();
        let (owner, _commands) = mpsc::unbounded_channel();
        assert!(session_registry
            .resume()
            .issue_initial(
                bindings,
                ReconnectPolicy::new(1).unwrap(),
                owner,
                &CorrelationId::from_uuid_v4_bytes([2; 16]),
            )
            .is_ok());
    }

    #[tokio::test]
    async fn resumed_successor_send_failure_drains_without_redetaching() {
        let (session_registry, bindings, active_session_id) = registered_resume();
        let successor = session_registry
            .resume()
            .refresh_grant(&active_session_id)
            .unwrap();
        assert!(
            !send_successor_auth_result_or_drain(
                &mut NonReadingSink,
                "Resumed",
                &successor.grant,
                successor.window_secs,
                true,
                Duration::from_millis(5),
                session_registry.resume(),
                &active_session_id,
            )
            .await
        );
        assert!(!session_registry
            .resume()
            .resume_handshake_available()
            .unwrap());
        assert_eq!(
            session_registry
                .resume()
                .mark_detached(&active_session_id)
                .unwrap_err(),
            resume::ResumeRegistryError::SlotUnavailable
        );

        session_registry
            .resume()
            .complete_drain(&active_session_id)
            .unwrap();
        let (owner, _commands) = mpsc::unbounded_channel();
        assert!(session_registry
            .resume()
            .issue_initial(
                bindings,
                ReconnectPolicy::new(1).unwrap(),
                owner,
                &CorrelationId::from_uuid_v4_bytes([2; 16]),
            )
            .is_ok());
    }

    #[tokio::test]
    async fn a_displaced_resumable_attachment_hands_the_slot_and_resume_slot_over() {
        // Resume negotiated (the production Deck always opts in): the
        // attachment holds the session slot through its display resources
        // and an attached resume slot. Displacement must release both, so
        // the same-user newcomer is admitted and later fresh logins are
        // not told to resume a Deck that is gone.
        let (session_registry, bindings, active_session_id) = registered_resume();
        let permits = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&permits).try_acquire_owned().unwrap();
        let resources = HeldDisplayResources::new(None, Some(permit));
        assert!(Arc::clone(&permits).try_acquire_owned().is_err());

        hand_over_displaced_session(
            session_registry.resume(),
            &active_session_id,
            Some(resources),
        )
        .await;

        assert!(Arc::clone(&permits).try_acquire_owned().is_ok());
        assert!(!session_registry
            .resume()
            .resume_handshake_available()
            .unwrap());
        let (owner, _commands) = mpsc::unbounded_channel();
        assert!(session_registry
            .resume()
            .issue_initial(
                bindings,
                ReconnectPolicy::new(180).unwrap(),
                owner,
                &CorrelationId::from_uuid_v4_bytes([3; 16]),
            )
            .is_ok());
    }

    #[tokio::test]
    async fn a_desktop_kept_after_a_media_failure_gives_the_session_slot_back() {
        // A registry with the desktop: it takes what it is handed and gives
        // back what it holds, as `SessionRegistry` does for a live desktop.
        #[derive(Default)]
        struct Desktop(StdMutex<Option<HeldDisplayResources>>);
        impl TerminalDisplayHolder for Desktop {
            fn hold_display(
                &self,
                _generation: u64,
                _username: &str,
                resources: HeldDisplayResources,
            ) -> Result<(), LifecycleError> {
                *self.0.lock().unwrap() = Some(resources);
                Ok(())
            }
            fn take_held_display(
                &self,
                _generation: u64,
                _username: &str,
            ) -> Result<HeldDisplayResources, LifecycleError> {
                self.0
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or(LifecycleError::DisplayOwnership)
            }
        }
        let held = |permits: &Arc<Semaphore>| {
            HeldDisplayResources::new(None, Some(Arc::clone(permits).try_acquire_owned().unwrap()))
        };
        // Kept: the slot is free for the next sign-in at once, whether the
        // attachment still had its display or the registry held it.
        for registry_held in [false, true] {
            let permits = Arc::new(Semaphore::new(1));
            let desktop = Desktop::default();
            let unheld = if registry_held {
                desktop.hold_display(1, "artist", held(&permits)).unwrap();
                None
            } else {
                Some(held(&permits))
            };
            settle_terminal_display(&desktop, 1, "artist", unheld, true).await;
            assert!(desktop.0.lock().unwrap().is_none(), "{registry_held}");
            assert!(
                Arc::clone(&permits).try_acquire_owned().is_ok(),
                "{registry_held}"
            );
        }
        // Ended: the registry holds them until its teardown restores them.
        let permits = Arc::new(Semaphore::new(1));
        let desktop = Desktop::default();
        settle_terminal_display(&desktop, 1, "artist", Some(held(&permits)), false).await;
        assert!(desktop.0.lock().unwrap().is_some());
        assert!(Arc::clone(&permits).try_acquire_owned().is_err());
    }

    #[tokio::test]
    async fn failed_resume_retains_display_until_idempotent_final_restore() {
        let permits = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&permits).try_acquire_owned().unwrap();
        let resources = HeldDisplayResources::new(None, Some(permit));
        let mut retained = None;

        retain_display_for_final_cleanup(&mut retained, resources);
        assert!(Arc::clone(&permits).try_acquire_owned().is_err());
        retained.as_mut().unwrap().restore().await;
        let reacquired = Arc::clone(&permits).try_acquire_owned().unwrap();
        drop(reacquired);
        retained.as_mut().unwrap().restore().await;
        assert!(Arc::clone(&permits).try_acquire_owned().is_ok());
    }

    #[tokio::test]
    async fn slow_control_writer_times_out_while_shutdown_remains_bounded() {
        let (control_tx, control_rx) = ControlSender::channel(1);
        assert!(
            control_tx
                .send_required(Message::Text("health".into()), "test")
                .await
        );
        let reason = tokio::time::timeout(
            Duration::from_millis(50),
            lane_workers::control_lane_writer(
                NonReadingSink,
                control_rx,
                None,
                Duration::from_millis(5),
                arcen_transport::quic::LaneSenderSlot::new(
                    arcen_protocol::lanes::LaneRole::InputCursor,
                ),
                arcen_transport::quic::LaneSenderSlot::new(
                    arcen_protocol::lanes::LaneRole::BulkAux,
                ),
            ),
        )
        .await
        .expect("slow writer and close paths must both be bounded");
        assert_eq!(reason, SessionEndReason::WriterEnded);
    }

    #[tokio::test]
    async fn stalled_pre_auth_clients_do_not_consume_display_singleton() {
        let preauth = Arc::new(Semaphore::new(2));
        let display = Arc::new(Semaphore::new(1));
        let _attacker_one = preauth.clone().try_acquire_owned().unwrap();
        let _attacker_two = preauth.clone().try_acquire_owned().unwrap();
        assert!(
            preauth.clone().try_acquire_owned().is_err(),
            "pre-auth capacity must be bounded"
        );
        assert!(
            display.clone().try_acquire_owned().is_ok(),
            "pre-auth stalls must not consume the shared display permit"
        );
    }

    #[tokio::test]
    async fn shutdown_waits_for_deferred_display_restore_hold() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DeferredRestore {
            permit: Option<OwnedSemaphorePermit>,
            released: Arc<AtomicBool>,
        }

        impl Drop for DeferredRestore {
            fn drop(&mut self) {
                let permit = self.permit.take();
                let released = self.released.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(50));
                    released.store(true, Ordering::SeqCst);
                    drop(permit);
                });
            }
        }

        let session_slot = Arc::new(Semaphore::new(1));
        let released = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let mut connections = JoinSet::new();
        let task_slot = session_slot.clone();
        let task_released = released.clone();
        connections.spawn(async move {
            let permit = task_slot.acquire_owned().await.unwrap();
            let _restore = DeferredRestore {
                permit: Some(permit),
                released: task_released,
            };
            let _ = ready_tx.send(());
            std::future::pending::<()>().await;
        });
        ready_rx.await.unwrap();

        let started = Instant::now();
        drain_connections_and_display_with_timeout(
            &mut connections,
            session_slot,
            Duration::from_millis(100),
        )
        .await;
        assert!(released.load(Ordering::SeqCst));
        assert!(started.elapsed() >= Duration::from_millis(40));
    }

    #[tokio::test]
    async fn missing_client_read_fails_liveness_deadline() {
        let mut stream = futures_util::stream::pending::<
            Result<Message, tokio_tungstenite::tungstenite::Error>,
        >();
        assert!(next_with_liveness(&mut stream, Duration::from_millis(5))
            .await
            .is_err());
    }

    #[test]
    fn handshake_receive_error_session_end_reason_classifies_each_variant() {
        assert_eq!(
            HandshakeReceiveError::Timeout.session_end_reason(),
            SessionEndReason::ReadLivenessTimeout,
            "a transient read deadline must map to the same reason a mid-session \
             read-liveness timeout would, so it is eligible for reconnect"
        );
        assert_eq!(
            HandshakeReceiveError::Closed.session_end_reason(),
            SessionEndReason::TransportError,
            "a clean close before the handshake completes is an ordinary transport loss"
        );
        assert_eq!(
            HandshakeReceiveError::Transport(tokio_tungstenite::tungstenite::Error::AlreadyClosed)
                .session_end_reason(),
            SessionEndReason::TransportError,
            "a transport read error before the handshake completes is an ordinary transport loss"
        );
        assert_eq!(
            HandshakeReceiveError::Protocol("malformed".to_string()).session_end_reason(),
            SessionEndReason::ProtocolError,
            "a malformed/protocol-violating message is never treated as a transient condition"
        );
    }

    #[test]
    fn handshake_receive_attachment_end_never_populates_transport_loss_clock_without_a_refresh_context(
    ) {
        for error in [
            HandshakeReceiveError::Timeout,
            HandshakeReceiveError::Closed,
            HandshakeReceiveError::Transport(tokio_tungstenite::tungstenite::Error::AlreadyClosed),
            HandshakeReceiveError::Protocol("bad".to_string()),
        ] {
            let end = handshake_receive_attachment_end(&error, None);
            assert_eq!(end.reason, error.session_end_reason());
            assert!(
                !end.reached_usable,
                "a handshake failure is never a usable attachment"
            );
            assert!(
                end.transport_loss_observed_at.is_none(),
                "there is no clock to sample from without a resume refresh context"
            );
        }
    }

    #[tokio::test]
    async fn handshake_receive_attachment_end_populates_transport_loss_clock_only_for_resumable_reasons(
    ) {
        let (session_registry, _bindings, active_session_id) = registered_resume();
        let refresh = ResumeRefreshContext {
            session_registry: Arc::clone(&session_registry),
            active_session_id,
            window_secs: 30,
        };

        for error in [
            HandshakeReceiveError::Timeout,
            HandshakeReceiveError::Closed,
            HandshakeReceiveError::Transport(tokio_tungstenite::tungstenite::Error::AlreadyClosed),
        ] {
            let end = handshake_receive_attachment_end(&error, Some(&refresh));
            assert_eq!(end.reason, error.session_end_reason());
            assert!(
                resumable_transport_loss(end.reason),
                "{error} must remain eligible for the existing \
                 disconnect/reconnect-within-window policy"
            );
            assert!(
                end.transport_loss_observed_at.is_some(),
                "a resumable reason with a live refresh context must record the loss clock"
            );
        }

        let protocol_end = handshake_receive_attachment_end(
            &HandshakeReceiveError::Protocol("malformed".to_string()),
            Some(&refresh),
        );
        assert_eq!(protocol_end.reason, SessionEndReason::ProtocolError);
        assert!(
            !resumable_transport_loss(protocol_end.reason),
            "a malformed/protocol handshake failure must never be treated as a resumable \
             transport loss, even mid-resume with a live refresh context available"
        );
        assert!(
            protocol_end.transport_loss_observed_at.is_none(),
            "a malformed/protocol handshake failure must never record a transport loss clock"
        );
    }

    #[tokio::test]
    async fn receive_client_hello_times_out_on_read_deadline() {
        let mut stream = futures_util::stream::pending::<
            Result<Message, tokio_tungstenite::tungstenite::Error>,
        >();
        let error = receive_client_hello(&mut stream, Duration::from_millis(5))
            .await
            .expect_err("no client hello arrives before the deadline");
        assert!(matches!(error, HandshakeReceiveError::Timeout));
    }

    #[tokio::test]
    async fn receive_client_hello_classifies_clean_close_as_closed() {
        let mut stream =
            futures_util::stream::empty::<Result<Message, tokio_tungstenite::tungstenite::Error>>();
        let error = receive_client_hello(&mut stream, Duration::from_secs(5))
            .await
            .expect_err("an exhausted stream never yields a client hello");
        assert!(matches!(error, HandshakeReceiveError::Closed));
    }

    #[tokio::test]
    async fn receive_client_hello_classifies_transport_read_error() {
        let mut stream = Box::pin(futures_util::stream::once(async {
            Err(tokio_tungstenite::tungstenite::Error::AlreadyClosed)
        }));
        let error = receive_client_hello(&mut stream, Duration::from_secs(5))
            .await
            .expect_err("a transport error must not be treated as a valid client hello");
        assert!(matches!(error, HandshakeReceiveError::Transport(_)));
    }

    #[tokio::test]
    async fn receive_client_hello_rejects_malformed_json_as_protocol_error() {
        let mut stream = Box::pin(futures_util::stream::once(async {
            Ok(Message::Text("not json".to_string()))
        }));
        let error = receive_client_hello(&mut stream, Duration::from_secs(5))
            .await
            .expect_err("malformed JSON is not a valid client hello");
        assert!(matches!(error, HandshakeReceiveError::Protocol(_)));
    }

    #[tokio::test]
    async fn receive_client_hello_rejects_wrong_msg_type_as_protocol_error() {
        let wrong_type = ClientHelloMsg {
            msg_type: "quality_settings".to_string(),
            ..ClientHelloMsg::default()
        };
        let json = serde_json::to_string(&wrong_type).unwrap();
        let mut stream = Box::pin(futures_util::stream::once(async move {
            Ok(Message::Text(json))
        }));
        let error = receive_client_hello(&mut stream, Duration::from_secs(5))
            .await
            .expect_err("wrong msg_type must never be accepted as client_hello");
        assert!(matches!(error, HandshakeReceiveError::Protocol(_)));
    }

    #[tokio::test]
    async fn receive_client_hello_rejects_non_text_frame_as_protocol_error() {
        let mut stream = Box::pin(futures_util::stream::once(async {
            Ok(Message::Binary(vec![1, 2, 3]))
        }));
        let error = receive_client_hello(&mut stream, Duration::from_secs(5))
            .await
            .expect_err("client hello must be a text frame");
        assert!(matches!(error, HandshakeReceiveError::Protocol(_)));
    }

    #[tokio::test]
    async fn receive_client_hello_accepts_a_well_formed_hello() {
        let hello = ClientHelloMsg::default();
        let json = serde_json::to_string(&hello).unwrap();
        let mut stream = Box::pin(futures_util::stream::once(async move {
            Ok(Message::Text(json))
        }));
        let received = receive_client_hello(&mut stream, Duration::from_secs(5))
            .await
            .expect("a well-formed client_hello must be accepted");
        assert_eq!(received.msg_type, CLIENT_HELLO);
    }

    #[tokio::test]
    async fn receive_quality_settings_times_out_on_read_deadline() {
        let mut stream = futures_util::stream::pending::<
            Result<Message, tokio_tungstenite::tungstenite::Error>,
        >();
        let error = receive_quality_settings(&mut stream, Duration::from_millis(5))
            .await
            .expect_err("no quality settings arrive before the deadline");
        assert!(matches!(error, HandshakeReceiveError::Timeout));
    }

    #[tokio::test]
    async fn receive_quality_settings_classifies_clean_close_as_closed() {
        let mut stream =
            futures_util::stream::empty::<Result<Message, tokio_tungstenite::tungstenite::Error>>();
        let error = receive_quality_settings(&mut stream, Duration::from_secs(5))
            .await
            .expect_err("an exhausted stream never yields quality settings");
        assert!(matches!(error, HandshakeReceiveError::Closed));
    }

    #[tokio::test]
    async fn receive_quality_settings_classifies_transport_read_error() {
        let mut stream = Box::pin(futures_util::stream::once(async {
            Err(tokio_tungstenite::tungstenite::Error::AlreadyClosed)
        }));
        let error = receive_quality_settings(&mut stream, Duration::from_secs(5))
            .await
            .expect_err("a transport error must not be treated as valid quality settings");
        assert!(matches!(error, HandshakeReceiveError::Transport(_)));
    }

    #[tokio::test]
    async fn receive_quality_settings_rejects_malformed_json_as_protocol_error() {
        let mut stream = Box::pin(futures_util::stream::once(async {
            Ok(Message::Text("not json".to_string()))
        }));
        let error = receive_quality_settings(&mut stream, Duration::from_secs(5))
            .await
            .expect_err("malformed JSON is not valid quality settings");
        assert!(matches!(error, HandshakeReceiveError::Protocol(_)));
    }

    #[tokio::test]
    async fn receive_quality_settings_rejects_non_text_frame_as_protocol_error() {
        let mut stream = Box::pin(futures_util::stream::once(async {
            Ok(Message::Binary(vec![4, 5, 6]))
        }));
        let error = receive_quality_settings(&mut stream, Duration::from_secs(5))
            .await
            .expect_err("quality settings must be a text frame");
        assert!(matches!(error, HandshakeReceiveError::Protocol(_)));
    }

    #[tokio::test]
    async fn receive_quality_settings_accepts_well_formed_settings() {
        let quality = QualitySettings::default();
        let json = serde_json::to_string(&quality).unwrap();
        let mut stream = Box::pin(futures_util::stream::once(async move {
            Ok(Message::Text(json))
        }));
        let received = receive_quality_settings(&mut stream, Duration::from_secs(5))
            .await
            .expect("well-formed quality settings must be accepted");
        assert_eq!(received.msg_type, "quality_settings");
    }

    /// Composition test proving the actual acceptance criterion end to
    /// end: a resumed attachment whose ClientHello/quality_settings
    /// handshake times out or the socket drops cleanly must classify to a
    /// `resumable_transport_loss`-eligible `SessionEndReason` with a
    /// recorded transport-loss clock (so `run_resumable_session`'s
    /// existing reconnect-window logic preserves the desktop), while a
    /// malformed/protocol-violating message on the very same resumed
    /// attachment must still be fully terminal.
    #[tokio::test]
    async fn resumed_handshake_timeout_and_close_stay_within_the_existing_reconnect_window_policy()
    {
        let (session_registry, _bindings, active_session_id) = registered_resume();
        let refresh = ResumeRefreshContext {
            session_registry: Arc::clone(&session_registry),
            active_session_id,
            window_secs: 30,
        };

        let mut timeout_stream = futures_util::stream::pending::<
            Result<Message, tokio_tungstenite::tungstenite::Error>,
        >();
        let timeout_error = receive_client_hello(&mut timeout_stream, Duration::from_millis(5))
            .await
            .expect_err("resumed handshake timeout");
        let timeout_end = handshake_receive_attachment_end(&timeout_error, Some(&refresh));
        assert!(resumable_transport_loss(timeout_end.reason));
        assert!(timeout_end.transport_loss_observed_at.is_some());

        let mut closed_stream =
            futures_util::stream::empty::<Result<Message, tokio_tungstenite::tungstenite::Error>>();
        let closed_error = receive_quality_settings(&mut closed_stream, Duration::from_secs(5))
            .await
            .expect_err("resumed handshake socket drop");
        let closed_end = handshake_receive_attachment_end(&closed_error, Some(&refresh));
        assert!(resumable_transport_loss(closed_end.reason));
        assert!(closed_end.transport_loss_observed_at.is_some());

        let mut malformed_stream = Box::pin(futures_util::stream::once(async {
            Ok(Message::Text("not json".to_string()))
        }));
        let malformed_error = receive_client_hello(&mut malformed_stream, Duration::from_secs(5))
            .await
            .expect_err("malformed resumed client hello");
        let malformed_end = handshake_receive_attachment_end(&malformed_error, Some(&refresh));
        assert!(
            !resumable_transport_loss(malformed_end.reason),
            "malformed handshake payloads stay terminal even mid-resume"
        );
        assert!(malformed_end.transport_loss_observed_at.is_none());
    }

    /// The initial/non-resumable attachment's multi-monitor fail-closed
    /// decision (`multi_monitor_attachment_must_terminate_desktop`) never
    /// consults `AttachmentEnd::reason` — only `reached_usable`,
    /// `ever_usable`, and the committed plan — so reclassifying handshake
    /// failures from `MediaEnded` to `ReadLivenessTimeout`/`TransportError`/
    /// `ProtocolError` cannot change that decision for an initial
    /// attachment. Every handshake failure still has `reached_usable:
    /// false`, so a fresh multi-monitor desktop's first attachment still
    /// fails closed regardless of which of the new reasons applies.
    #[test]
    fn initial_multi_monitor_fail_closed_decision_is_unaffected_by_handshake_reason_reclassification(
    ) {
        let plan = three_head_topology_plan();
        for error in [
            HandshakeReceiveError::Timeout,
            HandshakeReceiveError::Closed,
            HandshakeReceiveError::Transport(tokio_tungstenite::tungstenite::Error::AlreadyClosed),
            HandshakeReceiveError::Protocol("bad".to_string()),
        ] {
            let end = handshake_receive_attachment_end(&error, None);
            assert!(
                multi_monitor_attachment_must_terminate_desktop(
                    end.reached_usable,
                    false,
                    Some(&plan)
                ),
                "a fresh multi-monitor desktop's first attachment must still fail closed for {error}"
            );
        }
    }

    #[test]
    fn session_log_id_accepts_deck_uuid_and_falls_back_for_legacy_clients() {
        let value = "01234567-89ab-4def-8123-456789abcdef";
        let (accepted, replaced) = resolve_session_log_id(Some(value)).unwrap();
        assert_eq!(accepted.as_str(), value);
        assert!(!replaced);

        let (fallback, replaced) = resolve_session_log_id(None).unwrap();
        assert!(replaced);
        CorrelationId::parse_uuid(fallback.to_string()).unwrap();
    }

    #[test]
    fn a_canvas_capture_ignores_request_full_frame() {
        let (idr, mut idr_rx) = crate::media::capenc::test_support::fake_canvas_idr();
        let (control, _control_rx) = ControlSender::channel(1);
        let plan = resolved_media_plan();
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_IDR_GUARD);
        let mut input_sequence = InputSequenceTracker::default();
        let json = serde_json::to_string(&RequestFullFrameMsg::default()).unwrap();
        let session_health = Mutex::new(arcen_observability::session_health::SessionHealth::new(
            arcen_telemetry::QosTargets::default(),
        ));
        handle_control_json(
            &json,
            std::slice::from_ref(&idr),
            &control,
            &plan,
            &CorrelationId::from_uuid_v4_bytes([0; 16]),
            None,
            None,
            &mut full_frame_requests,
            &mut input_sequence,
            plan.cursor_mode,
            &session_health,
            Instant::now(),
        );
        assert!(
            idr_rx.try_recv().is_err(),
            "a canvas Deck's keyframe request must not restart the canvas"
        );
    }

    #[test]
    fn legacy_single_monitor_typed_request_full_frame_dispatches_existing_idr_path() {
        let (idr, mut idr_rx) = fake_idr();
        let (control, _control_rx) = ControlSender::channel(1);
        let plan = resolved_media_plan();
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_IDR_GUARD);
        let mut input_sequence = InputSequenceTracker::default();
        let json = serde_json::to_string(&RequestFullFrameMsg::default()).unwrap();
        let session_health = Mutex::new(arcen_observability::session_health::SessionHealth::new(
            arcen_telemetry::QosTargets::default(),
        ));

        let session_log_id = CorrelationId::from_uuid_v4_bytes([0; 16]);
        handle_control_json(
            &json,
            std::slice::from_ref(&idr),
            &control,
            &plan,
            &session_log_id,
            None,
            None,
            &mut full_frame_requests,
            &mut input_sequence,
            plan.cursor_mode,
            &session_health,
            Instant::now(),
        );

        assert!(matches!(idr_rx.try_recv(), Ok(())));

        handle_control_json(
            &json,
            std::slice::from_ref(&idr),
            &control,
            &plan,
            &session_log_id,
            None,
            None,
            &mut full_frame_requests,
            &mut input_sequence,
            plan.cursor_mode,
            &session_health,
            Instant::now(),
        );
        assert!(
            idr_rx.try_recv().is_err(),
            "the 500ms guard must coalesce repeated typed requests"
        );
        let due = Instant::now() + FULL_FRAME_IDR_GUARD;
        if full_frame_requests.poll(due).deliver_now {
            request_full_frame_idr(std::slice::from_ref(&idr));
        }
        assert!(matches!(idr_rx.try_recv(), Ok(())));
    }

    #[test]
    fn typed_request_full_frame_fans_out_to_every_applied_monitors_idr_exactly_once() {
        // A committed Carrier A multi-monitor session's dispatcher holds one
        // `IdrRequester` per applied monitor (primary + every secondary),
        // not just the primary's — a `request_full_frame` from the client
        // must reach every one of them exactly once so every monitor
        // recovers a fully decodable picture, not only the primary's.
        let (primary_idr, mut primary_rx) = fake_idr();
        let (secondary_a_idr, mut secondary_a_rx) = fake_idr();
        let (secondary_b_idr, mut secondary_b_rx) = fake_idr();
        let all_monitor_idrs = [primary_idr, secondary_a_idr, secondary_b_idr];
        let (control, _control_rx) = ControlSender::channel(1);
        let plan = resolved_media_plan();
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_IDR_GUARD);
        let mut input_sequence = InputSequenceTracker::default();
        let json = serde_json::to_string(&RequestFullFrameMsg::default()).unwrap();
        let session_health = Mutex::new(arcen_observability::session_health::SessionHealth::new(
            arcen_telemetry::QosTargets::default(),
        ));
        let session_log_id = CorrelationId::from_uuid_v4_bytes([0; 16]);

        handle_control_json(
            &json,
            &all_monitor_idrs,
            &control,
            &plan,
            &session_log_id,
            None,
            None,
            &mut full_frame_requests,
            &mut input_sequence,
            plan.cursor_mode,
            &session_health,
            Instant::now(),
        );

        for rx in [&mut primary_rx, &mut secondary_a_rx, &mut secondary_b_rx] {
            assert!(matches!(rx.try_recv(), Ok(())));
            assert!(
                rx.try_recv().is_err(),
                "each monitor's idr must be requested exactly once per request_full_frame"
            );
        }
    }

    #[test]
    fn typed_health_ping_dispatches_matching_pong() {
        let (idr, _idr_rx) = fake_idr();
        let (control, mut control_rx) = ControlSender::channel(1);
        let plan = resolved_media_plan();
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_IDR_GUARD);
        let mut input_sequence = InputSequenceTracker::default();
        let ping = HealthPingMsg {
            timestamp_ms: 1_700_000_000_000,
            sequence: 42,
            client_state: "streaming".to_string(),
            client_telemetry: Some(ClientTelemetrySnapshotMsg {
                qos: Some(ClientQosSampleMsg {
                    frames_presented: Some(120),
                    sample_window_secs: SampleWindowSecs::try_from(2).ok(),
                    ..ClientQosSampleMsg::default()
                }),
                network: None,
            }),
            ..HealthPingMsg::default()
        };
        let json = serde_json::to_string(&ping).unwrap();
        let session_log_id = CorrelationId::from_uuid_v4_bytes([0; 16]);
        let session_health = Mutex::new(arcen_observability::session_health::SessionHealth::new(
            arcen_telemetry::QosTargets::default(),
        ));

        handle_control_json(
            &json,
            std::slice::from_ref(&idr),
            &control,
            &plan,
            &session_log_id,
            None,
            None,
            &mut full_frame_requests,
            &mut input_sequence,
            plan.cursor_mode,
            &session_health,
            Instant::now(),
        );

        let WriterControl::Message(Message::Text(text)) = control_rx.try_recv().unwrap() else {
            panic!("health_ping must enqueue a text health_pong");
        };
        let pong: HealthPongMsg = serde_json::from_str(&text).unwrap();
        assert_eq!(pong.ping_timestamp_ms, ping.timestamp_ms);
        assert_eq!(pong.sequence, ping.sequence);
        assert_eq!(pong.server_state, "streaming");

        // The PR3 `client_telemetry` payload must reach `SessionHealth`
        // rather than being discarded alongside the pong reply.
        let recorded = lock_recover(&session_health).client().cloned();
        assert_eq!(recorded, ping.client_telemetry);
    }

    /// Re-review finding #1: client telemetry receipt must be recorded on
    /// the same monotonic (session-start-anchored elapsed) clock that
    /// `SessionHealth::observe`'s staleness check uses, never a wall-clock
    /// (`SystemTime`/epoch) reading — otherwise an NTP/DST/leap-second jump
    /// could make fresh telemetry look stale (or stale telemetry look
    /// fresh) purely from a clock-basis mismatch.
    #[test]
    fn health_ping_records_client_telemetry_on_the_session_monotonic_clock() {
        let (idr, _idr_rx) = fake_idr();
        let (control, _control_rx) = ControlSender::channel(1);
        let plan = resolved_media_plan();
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_IDR_GUARD);
        let mut input_sequence = InputSequenceTracker::default();
        let ping = HealthPingMsg {
            client_telemetry: Some(ClientTelemetrySnapshotMsg {
                qos: Some(ClientQosSampleMsg {
                    frames_presented: Some(120),
                    sample_window_secs: SampleWindowSecs::try_from(2).ok(),
                    ..ClientQosSampleMsg::default()
                }),
                network: None,
            }),
            ..HealthPingMsg::default()
        };
        let json = serde_json::to_string(&ping).unwrap();
        let session_log_id = CorrelationId::from_uuid_v4_bytes([0; 16]);
        let session_health = Mutex::new(arcen_observability::session_health::SessionHealth::new(
            arcen_telemetry::QosTargets::default(),
        ));
        let session_started_at = Instant::now();

        handle_control_json(
            &json,
            std::slice::from_ref(&idr),
            &control,
            &plan,
            &session_log_id,
            None,
            None,
            &mut full_frame_requests,
            &mut input_sequence,
            plan.cursor_mode,
            &session_health,
            session_started_at,
        );

        let received_ms = lock_recover(&session_health)
            .client_received_ms()
            .expect("client telemetry was recorded");
        // A wall-clock (`SystemTime`) reading would be on the order of
        // 1.7e12ms (current Unix epoch milliseconds); a monotonic
        // session-start-anchored elapsed reading taken microseconds after
        // `session_started_at` is on the order of single-digit
        // milliseconds. This bound distinguishes the two clock bases
        // without depending on wall-clock/test timing precision.
        assert!(
            received_ms < 60_000,
            "client_received_ms ({received_ms}) must be a small session-monotonic elapsed \
             value, not a ~1.7e12ms wall-clock epoch reading"
        );
    }

    #[test]
    fn one_sequence_tracker_orders_all_linux_input_types() {
        let mut tracker = InputSequenceTracker::default();
        let absolute = MouseMoveMsg {
            sequence: 20,
            ..MouseMoveMsg::default()
        };
        assert!(parse_sequenced_input::<MouseMoveMsg>(
            &serde_json::to_string(&absolute).unwrap(),
            &mut tracker
        )
        .is_ok());
        let relative = MouseMoveRelativeMsg {
            sequence: 21,
            ..MouseMoveRelativeMsg::default()
        };
        assert!(parse_sequenced_input::<MouseMoveRelativeMsg>(
            &serde_json::to_string(&relative).unwrap(),
            &mut tracker
        )
        .is_ok());
        let stale_key = KeyEventMsg {
            sequence: 20,
            ..KeyEventMsg::default()
        };
        assert!(parse_sequenced_input::<KeyEventMsg>(
            &serde_json::to_string(&stale_key).unwrap(),
            &mut tracker
        )
        .is_err());
        assert_eq!(tracker.last_nonzero(), 21);
        let button = MouseButtonMsg {
            sequence: 22,
            ..MouseButtonMsg::default()
        };
        assert!(parse_sequenced_input::<MouseButtonMsg>(
            &serde_json::to_string(&button).unwrap(),
            &mut tracker
        )
        .is_ok());
        let wheel = MouseScrollMsg {
            sequence: 23,
            ..MouseScrollMsg::default()
        };
        assert!(parse_sequenced_input::<MouseScrollMsg>(
            &serde_json::to_string(&wheel).unwrap(),
            &mut tracker
        )
        .is_ok());
        assert!(parse_sequenced_input::<MouseMoveMsg>(
            &serde_json::to_string(&MouseMoveMsg::default()).unwrap(),
            &mut tracker
        )
        .is_ok());
        assert_eq!(tracker.last_nonzero(), 23);
        let pen = PenEventMsg {
            sequence: 24,
            ..PenEventMsg::default()
        };
        assert!(
            parse_sequenced_pen_event(&serde_json::to_string(&pen).unwrap(), &mut tracker).is_ok()
        );
        assert_eq!(tracker.last_nonzero(), 24);
    }

    #[test]
    fn match_layout_requires_mutual_input_v4_region_capability() {
        let mut hello = ClientHelloMsg::default();
        hello.input_capabilities.region_input = InputCapabilityAvailability::Available;

        hello.input_protocol_version = REGION_INPUT_PROTOCOL_VERSION - 1;
        assert!(!match_layout_region_input_negotiated(true, &hello));

        hello.input_protocol_version = REGION_INPUT_PROTOCOL_VERSION;
        hello.input_capabilities.region_input = InputCapabilityAvailability::Unknown;
        assert!(!match_layout_region_input_negotiated(true, &hello));

        hello.input_capabilities.region_input = InputCapabilityAvailability::Available;
        assert!(match_layout_region_input_negotiated(true, &hello));
        assert!(!match_layout_region_input_negotiated(false, &hello));
    }

    #[test]
    fn committed_region_sessions_identify_every_legacy_pointer_and_pen_message() {
        for message_type in [
            "mouse_move",
            MOUSE_MOVE_RELATIVE,
            "mouse_button",
            MOUSE_SCROLL,
            PEN_EVENT,
        ] {
            assert!(is_legacy_region_input_message(message_type));
        }
        for message_type in [
            "key_event",
            KEY_RESET_MODIFIERS,
            REGION_POINTER_MOTION,
            REGION_PEN_EVENT,
        ] {
            assert!(!is_legacy_region_input_message(message_type));
        }
    }

    #[test]
    fn parse_sequenced_pen_event_rejects_out_of_range_before_advancing_tracker() {
        let mut tracker = InputSequenceTracker::default();
        // Out of range (pressure > 1.0) at a sequence number ahead of the
        // tracker: validation must reject this before it ever reaches
        // `InputSequenceTracker::accept`, so the tracker's position stays
        // unmoved and a later, in-range, lower-or-equal sequence can still
        // be accepted (the malformed sample never "burns" the sequence).
        let invalid = PenEventMsg {
            sequence: 100,
            pressure: 1.5,
            ..PenEventMsg::default()
        };
        assert!(
            parse_sequenced_pen_event(&serde_json::to_string(&invalid).unwrap(), &mut tracker)
                .is_err()
        );
        assert_eq!(
            tracker.last_nonzero(),
            0,
            "an out-of-range pen sample must not advance the shared sequence tracker"
        );

        let valid = PenEventMsg {
            sequence: 5,
            ..PenEventMsg::default()
        };
        assert!(
            parse_sequenced_pen_event(&serde_json::to_string(&valid).unwrap(), &mut tracker)
                .is_ok()
        );
        assert_eq!(tracker.last_nonzero(), 5);
    }

    #[test]
    fn parse_sequenced_pen_event_rejects_non_finite_fields() {
        let mut tracker = InputSequenceTracker::default();
        let invalid = PenEventMsg {
            sequence: 1,
            tilt_x_degrees: f32::NAN,
            ..PenEventMsg::default()
        };
        assert!(
            parse_sequenced_pen_event(&serde_json::to_string(&invalid).unwrap(), &mut tracker)
                .is_err()
        );
        assert_eq!(tracker.last_nonzero(), 0);
    }

    #[test]
    fn dispatch_pen_event_with_no_input_backend_is_a_no_op() {
        let (idr, _idr_rx) = fake_idr();
        let (control, _control_rx) = ControlSender::channel(1);
        let plan = resolved_media_plan();
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_IDR_GUARD);
        let mut input_sequence = InputSequenceTracker::default();
        let session_log_id = CorrelationId::from_uuid_v4_bytes([0; 16]);
        let session_health = Mutex::new(arcen_observability::session_health::SessionHealth::new(
            arcen_telemetry::QosTargets::default(),
        ));
        let pen = PenEventMsg {
            sequence: 1,
            ..PenEventMsg::default()
        };

        // No InputController is wired (`None`): dispatching a well-formed
        // pen_event must not panic and must leave mouse/keyboard dispatch
        // paths untouched, matching the "pen failure never disables
        // mouse/keyboard" requirement even in the degenerate no-backend case.
        handle_control_json(
            &serde_json::to_string(&pen).unwrap(),
            std::slice::from_ref(&idr),
            &control,
            &plan,
            &session_log_id,
            None,
            None,
            &mut full_frame_requests,
            &mut input_sequence,
            plan.cursor_mode,
            &session_health,
            Instant::now(),
        );
    }

    #[test]
    fn typed_health_ping_uses_shared_defaults_for_missing_optional_fields() {
        let (idr, _idr_rx) = fake_idr();
        let (control, mut control_rx) = ControlSender::channel(1);
        let plan = resolved_media_plan();
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_IDR_GUARD);
        let mut input_sequence = InputSequenceTracker::default();
        let session_log_id = CorrelationId::from_uuid_v4_bytes([0; 16]);
        let session_health = Mutex::new(arcen_observability::session_health::SessionHealth::new(
            arcen_telemetry::QosTargets::default(),
        ));

        handle_control_json(
            r#"{"type":"health_ping"}"#,
            std::slice::from_ref(&idr),
            &control,
            &plan,
            &session_log_id,
            None,
            None,
            &mut full_frame_requests,
            &mut input_sequence,
            plan.cursor_mode,
            &session_health,
            Instant::now(),
        );

        let WriterControl::Message(Message::Text(text)) = control_rx.try_recv().unwrap() else {
            panic!("minimal typed health_ping must enqueue a health_pong");
        };
        let pong: HealthPongMsg = serde_json::from_str(&text).unwrap();
        assert_eq!(pong.ping_timestamp_ms, 0);
        assert_eq!(pong.sequence, 0);
        // No `client_telemetry` on a minimal ping — an old/minimal client
        // must read as "unavailable", never a stand-in healthy zero.
        assert_eq!(lock_recover(&session_health).client(), None);
    }

    #[test]
    fn malformed_typed_health_ping_is_rejected() {
        let (idr, _idr_rx) = fake_idr();
        let (control, mut control_rx) = ControlSender::channel(1);
        let plan = resolved_media_plan();
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_IDR_GUARD);
        let mut input_sequence = InputSequenceTracker::default();
        let session_log_id = CorrelationId::from_uuid_v4_bytes([0; 16]);
        let session_health = Mutex::new(arcen_observability::session_health::SessionHealth::new(
            arcen_telemetry::QosTargets::default(),
        ));

        handle_control_json(
            r#"{"type":"health_ping","timestamp_ms":"not-a-number"}"#,
            std::slice::from_ref(&idr),
            &control,
            &plan,
            &session_log_id,
            None,
            None,
            &mut full_frame_requests,
            &mut input_sequence,
            plan.cursor_mode,
            &session_health,
            Instant::now(),
        );

        assert!(
            control_rx.try_recv().is_err(),
            "malformed shared typed payload must not produce a pong"
        );
    }

    #[test]
    fn no_auth_timezone_request_is_inert_even_when_feature_is_enabled() {
        let config = Config {
            timezone_redirection: true,
            zoneinfo_root: std::path::PathBuf::from("deliberately-missing-zoneinfo"),
            ..Config::default()
        };
        let response = AuthResponse::none().with_timezone("Europe/Oslo");
        assert_eq!(validated_requested_timezone(&config, &response), None);
    }

    #[test]
    fn client_hello_timezone_compares_against_authoritative_desktop() {
        let timezone = IanaTimeZone::parse("Europe/Oslo").unwrap();
        assert!(!timezone_echo_mismatch(
            Some(&timezone),
            Some("Europe/Oslo")
        ));
        assert!(timezone_echo_mismatch(
            Some(&timezone),
            Some("Europe/London")
        ));
        assert!(timezone_echo_mismatch(Some(&timezone), None));
        assert!(timezone_echo_mismatch(None, Some("Europe/Oslo")));
    }

    fn test_session_log_id() -> CorrelationId {
        CorrelationId::from_uuid_v4_bytes([7; 16])
    }

    /// A socket whose Deck says `incoming` and then nothing.
    struct ScriptedSocket(
        std::collections::VecDeque<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    );

    impl futures_util::Sink<Message> for ScriptedSocket {
        type Error = Infallible;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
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

    impl futures_util::Stream for ScriptedSocket {
        type Item = Result<Message, tokio_tungstenite::tungstenite::Error>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    fn lane_ended(exit: arcen_transport::quic::LaneExit) -> tokio_tungstenite::tungstenite::Error {
        crate::session::resume::lane_exit_error(&exit)
    }

    fn lane_failed(
        failure: arcen_transport::lanes::LaneFailure,
    ) -> arcen_transport::quic::LaneExit {
        arcen_transport::quic::LaneExit::Failed {
            failure,
            action: arcen_transport::lanes::LaneRecoveryAction::Superseded,
        }
    }

    /// The Deck's connection test, or a Deck that closed its sign-in, never
    /// signs in: that is not a failed authentication (#503). Something
    /// other than a sign-in, or a broken lane, still is.
    #[tokio::test]
    async fn a_client_that_leaves_before_signing_in_is_no_failed_sign_in() {
        use arcen_transport::lanes::LaneFailure;
        use arcen_transport::quic::LaneExit;
        for (incoming, kind, reason_class) in [
            (
                vec![Ok(Message::Close(None))],
                LifecycleEventKind::SessionPreauthEnd,
                "client_closed",
            ),
            (
                Vec::new(),
                LifecycleEventKind::SessionPreauthEnd,
                "client_closed",
            ),
            (
                vec![Ok(Message::Binary(vec![1]))],
                LifecycleEventKind::SessionAuthFail,
                "protocol_error",
            ),
            // The connection itself ended (here with no close reason to
            // read): a departure.
            (
                vec![Err(lane_ended(LaneExit::ConnectionLost { mismatch: None }))],
                LifecycleEventKind::SessionPreauthEnd,
                "client_closed",
            ),
            // A broken or oversized frame instead of a sign-in resets the
            // lane, not the connection: still a failed sign-in.
            (
                vec![Err(lane_ended(lane_failed(LaneFailure::MalformedFrame)))],
                LifecycleEventKind::SessionAuthFail,
                "protocol_error",
            ),
            (
                vec![Err(lane_ended(lane_failed(LaneFailure::Oversize)))],
                LifecycleEventKind::SessionAuthFail,
                "protocol_error",
            ),
            (
                vec![Err(lane_ended(lane_failed(LaneFailure::PeerReset)))],
                LifecycleEventKind::SessionAuthFail,
                "transport_error",
            ),
            (
                vec![Err(lane_ended(LaneExit::Cancelled(
                    arcen_protocol::lanes::LaneStreamCode::AttachmentEnded,
                )))],
                LifecycleEventKind::SessionAuthFail,
                "transport_error",
            ),
        ] {
            let (emitter, recorded) = LifecycleEmitter::recording();
            let mut socket = ScriptedSocket(incoming.into());
            let result = receive_auth_response(
                &mut socket,
                &Config::default(),
                false,
                false,
                &emitter,
                "198.51.100.7",
                None,
            )
            .await;
            assert!(result.is_err());
            let recorded = crate::eventlog::test_support::recorded_events(&recorded);
            assert_eq!(recorded.len(), 1, "{reason_class}");
            assert_eq!(recorded[0].kind(), kind);
            assert_eq!(
                recorded[0].fields().as_map().get("reason_class"),
                Some(&FieldValue::String(reason_class.to_owned()))
            );
        }
    }

    #[test]
    fn session_auth_ok_and_fail_emit_the_stable_lifecycle_kinds() {
        let (emitter, recorded) = LifecycleEmitter::recording();

        emit_session_auth_ok(
            &emitter,
            test_session_log_id(),
            "alice",
            Some("198.51.100.7"),
            Some(42),
        );
        emit_session_auth_fail(
            &emitter,
            test_session_log_id(),
            Some("198.51.100.7"),
            "pam_authenticate",
            "rejected",
        );

        let recorded = crate::eventlog::test_support::recorded_events(&recorded);
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].kind(), LifecycleEventKind::SessionAuthOk);
        assert_eq!(recorded[1].kind(), LifecycleEventKind::SessionAuthFail);
        // Never carries username/uid in nested fields: identity flows only
        // through the top-level LifecycleContext (asserted separately in
        // `session_auth_ok_carries_authenticated_user_and_peer_at_top_level`).
        assert!(!recorded[0].fields().as_map().contains_key("username"));
        assert!(!recorded[0].fields().as_map().contains_key("uid"));
        assert!(!recorded[1].fields().as_map().contains_key("username"));
    }

    #[test]
    fn session_auth_ok_carries_authenticated_user_and_peer_at_top_level() {
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let (emitter, runtime) = crate::eventlog::test_support::emitter_with_writer(
            SharedBufferWriter(Arc::clone(&buffer)),
        );

        emit_session_auth_ok(
            &emitter,
            test_session_log_id(),
            "alice",
            Some("198.51.100.7"),
            Some(42),
        );
        runtime
            .handle()
            .flush(std::time::Duration::from_secs(1))
            .expect("flush canonical sink");

        let text = String::from_utf8(buffer.lock().expect("buffer lock").clone())
            .expect("utf8 canonical output");
        let line = text.lines().next().expect("one canonical JSON line");
        let value: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
        assert_eq!(value["user"], serde_json::json!("alice"));
        assert_eq!(value["peer_addr"], serde_json::json!("198.51.100.7"));
        // Identity never leaks into nested structured fields either.
        assert!(value["fields"].get("username").is_none());

        // Native sink policy is unaffected: journald's closed field
        // allowlist never reads `user`/`peer_addr`/`host` from the same
        // canonical JSON value, so delivery there continues to omit
        // identity even though the canonical file now carries it.
        let journal_fields = crate::eventlog::build_journal_fields_from_canonical(&value)
            .expect("journal field mapping succeeds")
            .expect("event_id present");
        assert!(!journal_fields
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("user")
                || key.eq_ignore_ascii_case("peer_addr")
                || key.eq_ignore_ascii_case("host")));
    }

    #[test]
    fn session_auth_fail_never_carries_user_but_keeps_peer_addr() {
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let (emitter, runtime) = crate::eventlog::test_support::emitter_with_writer(
            SharedBufferWriter(Arc::clone(&buffer)),
        );

        emit_session_auth_fail(
            &emitter,
            test_session_log_id(),
            Some("198.51.100.7"),
            "pam_authenticate",
            "rejected",
        );
        runtime
            .handle()
            .flush(std::time::Duration::from_secs(1))
            .expect("flush canonical sink");

        let text = String::from_utf8(buffer.lock().expect("buffer lock").clone())
            .expect("utf8 canonical output");
        let line = text.lines().next().expect("one canonical JSON line");
        let value: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
        assert!(value["user"].is_null());
        assert_eq!(value["peer_addr"], serde_json::json!("198.51.100.7"));
    }

    /// Thread-safe in-memory canonical writer used only to assert on the
    /// exact JSON Lines bytes a real [`arcen_observability::ObservabilityRuntime`]
    /// produces (mirrors similar fixtures already used by `logging::tests`).
    #[derive(Clone)]
    struct SharedBufferWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for SharedBufferWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("buffer lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn session_stream_start_reflects_the_resolved_media_plan() {
        let (emitter, recorded) = LifecycleEmitter::recording();
        let plan = resolved_media_plan();

        emit_session_stream_start(
            &emitter,
            test_session_log_id(),
            &plan,
            Some(plan.backend.accelerator_class()),
            ServedStreamLabels {
                pipeline: Some(arcen_protocol::messages::ServedStreamPipeline::Auto),
                display_backend: "nvctrl",
                frame_rate: Some(arcen_media::video::SessionFrameRate {
                    fps: plan.fps,
                    display_refresh_hz: Some(plan.fps),
                    basis: arcen_media::video::FrameRateBasis::Display,
                }),
            },
            Some("alice"),
            Some("198.51.100.7"),
        );

        let recorded = crate::eventlog::test_support::recorded_events(&recorded);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].kind(), LifecycleEventKind::SessionStreamStart);
        let fields = recorded[0].fields().as_map();
        assert_eq!(
            fields.get("display_refresh_hz"),
            Some(&FieldValue::Integer(i64::from(plan.fps)))
        );
        assert_eq!(
            fields.get("fps_basis"),
            Some(&FieldValue::String("display".to_string()))
        );
        assert_eq!(
            fields.get("width"),
            Some(&FieldValue::Integer(i64::from(plan.width)))
        );
        assert_eq!(
            fields.get("codec"),
            Some(&FieldValue::String(plan.codec_token().to_string()))
        );
        assert_eq!(
            fields.get("pipeline"),
            Some(&FieldValue::String("auto".to_string()))
        );
    }

    /// The colour identity fields are *optional* in the lifecycle schema, so
    /// nothing but a test stops this host from silently going quiet about them
    /// again. Their absence is exactly what made a session unreadable: the
    /// depth that ran was recoverable only from the client's log.
    #[test]
    fn session_stream_start_states_the_colour_identity_it_configured() {
        let (emitter, recorded) = LifecycleEmitter::recording();
        let plan = resolved_media_plan();

        emit_session_stream_start(
            &emitter,
            test_session_log_id(),
            &plan,
            Some(plan.backend.accelerator_class()),
            ServedStreamLabels {
                pipeline: Some(arcen_protocol::messages::ServedStreamPipeline::Grading),
                display_backend: "nvctrl",
                frame_rate: None,
            },
            Some("alice"),
            Some("198.51.100.7"),
        );

        let recorded = crate::eventlog::test_support::recorded_events(&recorded);
        let fields = recorded[0].fields().as_map();
        for (key, expected) in [
            ("bit_depth", plan.bit_depth_token()),
            ("color_range", plan.range_token()),
            ("color_matrix", plan.matrix_token()),
            ("color_primaries", plan.primaries_token()),
            ("transfer", plan.transfer_token()),
        ] {
            assert_eq!(
                fields.get(key),
                Some(&FieldValue::String(expected.to_string())),
                "SESSION_STREAM_START must state {key}"
            );
        }
    }

    /// The event that answers "was this reduced?" — the question nothing could
    /// answer from a host log before, which is how an 8-bit session on a
    /// pipeline believed to be 10-bit went unnoticed.
    #[test]
    fn color_plan_resolved_states_requested_against_granted() {
        let plan = resolved_media_plan();
        // The fixture plan is h264/yuv420/8-bit; ask for more than that.
        let requested = QualitySettings {
            codec: "h265".to_string(),
            chroma: "yuv444".to_string(),
            bit_depth: "10".to_string(),
            ..QualitySettings::default()
        };

        let (emitter, recorded) = LifecycleEmitter::recording();
        emit_color_plan_resolved(
            &emitter,
            test_session_log_id(),
            &requested,
            &plan,
            Some("alice"),
            Some("198.51.100.7"),
        );

        let recorded = crate::eventlog::test_support::recorded_events(&recorded);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].kind(), LifecycleEventKind::ColorPlanResolved);
        let fields = recorded[0].fields().as_map();
        assert_eq!(
            fields.get("requested_bit_depth"),
            Some(&FieldValue::String("10".to_string()))
        );
        assert_eq!(
            fields.get("granted_bit_depth"),
            Some(&FieldValue::String(plan.bit_depth_token().to_string()))
        );
        assert_eq!(
            fields.get("degraded"),
            Some(&FieldValue::Boolean(true)),
            "a reduction must be reported, not applied silently"
        );
    }

    /// A grant must not look like a reduction either, or the flag is noise.
    /// Measured on the lab host: a session asked for PQ over BT.2020 and was
    /// served BT.709, and the first version of this event reported
    /// `degraded=false`. Transfer and primaries must count, or the event
    /// misses the silent reduction it exists to catch.
    #[test]
    fn a_transfer_downgrade_counts_as_degraded() {
        let plan = resolved_media_plan();
        let requested = QualitySettings {
            codec: plan.codec_token().to_string(),
            chroma: plan.chroma_token().to_string(),
            bit_depth: plan.bit_depth_token().to_string(),
            transfer: "pq".to_string(),
            color_primaries: "bt2020".to_string(),
            ..QualitySettings::default()
        };
        assert_ne!(
            plan.transfer_token(),
            "pq",
            "the fixture must not already serve PQ, or this proves nothing"
        );

        let (emitter, recorded) = LifecycleEmitter::recording();
        emit_color_plan_resolved(
            &emitter,
            test_session_log_id(),
            &requested,
            &plan,
            Some("alice"),
            Some("198.51.100.7"),
        );

        let recorded = crate::eventlog::test_support::recorded_events(&recorded);
        assert_eq!(
            recorded[0].fields().as_map().get("degraded"),
            Some(&FieldValue::Boolean(true)),
            "an HDR ask served as SDR is a reduction, not a grant"
        );
    }

    #[test]
    fn color_plan_resolved_reports_an_exact_grant_as_undegraded() {
        let plan = resolved_media_plan();
        let requested = QualitySettings {
            codec: plan.codec_token().to_string(),
            chroma: plan.chroma_token().to_string(),
            bit_depth: plan.bit_depth_token().to_string(),
            ..QualitySettings::default()
        };

        let (emitter, recorded) = LifecycleEmitter::recording();
        emit_color_plan_resolved(
            &emitter,
            test_session_log_id(),
            &requested,
            &plan,
            Some("alice"),
            Some("198.51.100.7"),
        );

        let recorded = crate::eventlog::test_support::recorded_events(&recorded);
        let fields = recorded[0].fields().as_map();
        assert_eq!(fields.get("degraded"), Some(&FieldValue::Boolean(false)));
    }

    #[test]
    fn the_end_of_a_resume_hold_is_a_critical_profile_event_with_its_reason() {
        let (emitter, recorded) = LifecycleEmitter::recording();

        emit_resume_hold_ended(
            &emitter,
            test_session_log_id(),
            ResumeHoldEnd::Console(
                arcen_session::console_session::detached_hold::HoldEnd::DeskTookOver,
            ),
            std::time::Instant::now(),
            "alice",
            "198.51.100.7",
        );

        let recorded = crate::eventlog::test_support::recorded_events(&recorded);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].kind(), LifecycleEventKind::ResumeHoldEnded);
        assert_eq!(
            recorded[0].definition().minimum_profile,
            arcen_telemetry::OperationalProfile::Critical
        );
        assert_eq!(
            recorded[0].fields().as_map().get("reason_class"),
            Some(&FieldValue::String("desk_took_over".to_string()))
        );
    }

    #[test]
    fn clean_client_close_emits_session_end_not_interrupted() {
        let (emitter, recorded) = LifecycleEmitter::recording();

        emit_session_end_or_interrupted(
            &emitter,
            test_session_log_id(),
            SessionEndReason::ClientClosed,
            Duration::from_millis(1200),
            10,
            0,
            Some("alice"),
            Some("198.51.100.7"),
            None,
            &arcen_telemetry::SessionSummary {
                monitors_requested: Some(2),
                monitors_served: Some(2),
                text_commits: Some(3),
                caps_lock_used: Some(false),
                ..arcen_telemetry::SessionSummary::default()
            }
            .with_deck(Some("arcen-deck-windows"), Some("0.22.3")),
        );

        let recorded = crate::eventlog::test_support::recorded_events(&recorded);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].kind(), LifecycleEventKind::SessionEnd);
        let fields = recorded[0].fields().as_map();
        assert_eq!(
            fields.get("reason_class"),
            Some(&FieldValue::String("client_closed".to_string()))
        );
        // The level-0 session summary (#467).
        assert_eq!(
            fields.get("deck"),
            Some(&FieldValue::String("windows/0.22.3".to_string()))
        );
        assert_eq!(fields.get("monitors_served"), Some(&FieldValue::Integer(2)));
        assert_eq!(fields.get("text_commits"), Some(&FieldValue::Integer(3)));
    }

    /// #464: a service stop with a Deck attached is an orderly end,
    /// `SESSION_END` with `host_shutdown`, as on the Windows Pier.
    #[test]
    fn a_service_stop_emits_session_end_with_host_shutdown() {
        let (emitter, recorded) = LifecycleEmitter::recording();
        emit_session_end_or_interrupted(
            &emitter,
            test_session_log_id(),
            during_service_stop(SessionEndReason::TransportError, true),
            Duration::from_millis(1200),
            10,
            0,
            Some("alice"),
            Some("198.51.100.7"),
            None,
            &arcen_telemetry::SessionSummary::default(),
        );
        let recorded = crate::eventlog::test_support::recorded_events(&recorded);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].kind(), LifecycleEventKind::SessionEnd);
        assert_eq!(
            recorded[0].fields().as_map().get("reason_class"),
            Some(&FieldValue::String("host_shutdown".to_string()))
        );
    }

    #[test]
    fn transport_and_media_failures_emit_session_interrupted_with_a_stage() {
        let (emitter, recorded) = LifecycleEmitter::recording();

        for reason in [
            SessionEndReason::ReadLivenessTimeout,
            SessionEndReason::TransportError,
            SessionEndReason::MediaEnded,
            SessionEndReason::WriterEnded,
        ] {
            emit_session_end_or_interrupted(
                &emitter,
                test_session_log_id(),
                reason,
                Duration::from_millis(500),
                1,
                1,
                Some("alice"),
                Some("198.51.100.7"),
                None,
                &arcen_telemetry::SessionSummary::default(),
            );
        }

        let recorded = crate::eventlog::test_support::recorded_events(&recorded);
        assert_eq!(recorded.len(), 4);
        for event in &recorded {
            assert_eq!(event.kind(), LifecycleEventKind::SessionInterrupted);
            assert!(event.fields().as_map().contains_key("stage"));
        }
    }

    /// Native lifecycle delivery must never change what the caller returns,
    /// even when every native sink is failing.
    #[test]
    fn failure_injected_emitter_never_changes_the_auth_outcome() {
        let (emitter, _runtime) = crate::eventlog::test_support::emitter_with_writer(
            crate::eventlog::test_support::AlwaysFailWriter,
        );

        emit_session_auth_ok(&emitter, test_session_log_id(), "alice", None, None);
        emit_session_auth_fail(
            &emitter,
            test_session_log_id(),
            None,
            "pam_authenticate",
            "timeout",
        );
        emit_session_stream_start(
            &emitter,
            test_session_log_id(),
            &resolved_media_plan(),
            Some(EncoderBackend::NativeNvenc.accelerator_class()),
            ServedStreamLabels {
                pipeline: None,
                display_backend: "nvctrl",
                frame_rate: None,
            },
            Some("alice"),
            Some("198.51.100.7"),
        );
        emit_session_end_or_interrupted(
            &emitter,
            test_session_log_id(),
            SessionEndReason::TransportError,
            Duration::from_secs(1),
            0,
            0,
            Some("alice"),
            Some("198.51.100.7"),
            None,
            &arcen_telemetry::SessionSummary::default(),
        );
        // No panics, no blocking, and nothing above returned early: the
        // caller-visible control flow is entirely unaffected by sink failure.
    }

    #[test]
    fn the_peer_deck_build_is_logged_from_its_hello() {
        let hello = ClientHelloMsg::default();
        assert_eq!(peer_deck_build(&hello), "not advertised");
        let identity = arcen_protocol::build_identity::from_environment(
            "arcen-deck-macos",
            "0.17.0",
            arcen_protocol::build_identity::BuildEnvironment {
                build_id: Some("20261019T2200Z-0.17.0-0a1b2c3d"),
                source_revision: Some("0a1b2c3d"),
                feature_profile: Some("quic-default"),
                signing_state: Some("developer-id"),
                debug: false,
            },
            None,
        );
        let hello = ClientHelloMsg::default().with_build_identity(identity);
        assert_eq!(
            peer_deck_build(&hello),
            "arcen-deck-macos 0.17.0 build 20261019T2200Z-0.17.0-0a1b2c3d rev 0a1b2c3d (release, quic-default, developer-id)"
        );
    }

    #[test]
    fn launcher_error_reason_classes_are_a_closed_safe_set() {
        // Every variant maps to a fixed lowercase snake_case token — never
        // the error's `Display` text (which may carry PAM/child detail).
        let samples = [
            LauncherError::BinaryUnavailable,
            LauncherError::Rejected,
            LauncherError::AuthUnavailable,
            LauncherError::Protocol,
            LauncherError::Timeout,
            LauncherError::PamInitialization,
            LauncherError::PamSession,
            LauncherError::LogindSession,
            LauncherError::RootRequired,
            LauncherError::XorgConfig,
            LauncherError::XorgStart,
            LauncherError::XorgVerify,
            LauncherError::XorgRelease,
            LauncherError::LogindActivation,
            LauncherError::SeatOccupied,
            LauncherError::LogindUnlock,
            LauncherError::SelinuxContext,
            LauncherError::LocalPlaybackRefused,
            LauncherError::PolkitUnprotected(
                arcen_session::polkit_remote::PolkitUnprotected::NoRules,
            ),
            LauncherError::PolkitUnprotected(
                arcen_session::polkit_remote::PolkitUnprotected::RuleMissing,
            ),
            LauncherError::PolkitUnprotected(
                arcen_session::polkit_remote::PolkitUnprotected::Granted,
            ),
            LauncherError::PolkitUnprotected(
                arcen_session::polkit_remote::PolkitUnprotected::Unverified,
            ),
            LauncherError::NativeSeatUnavailable(
                arcen_session::native_seat::NativeSeatUnavailable::VkmsInUse,
            ),
        ];
        for error in samples {
            let reason = launcher_error_reason_class(&error);
            assert!(reason
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_'));
        }
    }

    #[test]
    fn only_a_refused_credential_or_account_tells_the_deck_its_password_was_wrong() {
        for error in [
            LauncherError::Rejected,
            LauncherError::Console(
                arcen_session::console_session::ConsoleRefusal::AccountDenied.into(),
            ),
        ] {
            assert_eq!(launcher_failure_reason(Some(&error)), AUTH_FAILED_REASON);
            assert_eq!(
                throttle_outcome::<()>(&Ok(Err(error))),
                AttemptOutcome::Refused
            );
        }
        // A sign-in service that hung (the launcher's own deadline, or the
        // Pier's), or that could not check, says so and is not counted
        // (#562).
        for error in [
            LauncherError::AuthUnavailable,
            LauncherError::Timeout,
            LauncherError::Protocol,
            LauncherError::PamInitialization,
            LauncherError::BinaryUnavailable,
            LauncherError::Io(std::io::Error::other("launcher exited")),
        ] {
            assert_eq!(
                launcher_failure_reason(Some(&error)),
                SIGN_IN_SERVICE_UNAVAILABLE,
                "{error}"
            );
            assert_eq!(
                throttle_outcome::<()>(&Ok(Err(error))),
                AttemptOutcome::Undecided
            );
        }
        assert_eq!(launcher_failure_reason(None), SIGN_IN_SERVICE_UNAVAILABLE);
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
    fn disclaimer_gate_blocks_pam_and_launcher_entry_on_negative_acknowledgments() {
        let disclaimer = prepared_disclaimer();
        let mut response = AuthResponse::pam("user", "password");
        assert_eq!(
            validate_disclaimer_acknowledgment(Some(disclaimer.clone()), &response).unwrap_err(),
            "acknowledgment_missing"
        );
        response.disclaimer_acceptance_sha256 = Some("0".repeat(64));
        assert_eq!(
            validate_disclaimer_acknowledgment(Some(disclaimer.clone()), &response).unwrap_err(),
            "acknowledgment_mismatch"
        );
        response.disclaimer_acceptance_sha256 = Some("A".repeat(64));
        assert_eq!(
            validate_disclaimer_acknowledgment(Some(disclaimer), &response).unwrap_err(),
            "acknowledgment_invalid"
        );
    }

    #[test]
    fn disclaimer_gate_accepts_only_the_exact_digest() {
        let disclaimer = prepared_disclaimer();
        let mut response = AuthResponse::pam("user", "password");
        response.disclaimer_acceptance_sha256 = Some(disclaimer.digest().to_lower_hex());
        assert!(
            validate_disclaimer_acknowledgment(Some(disclaimer), &response)
                .unwrap()
                .is_some()
        );
        assert!(
            validate_disclaimer_acknowledgment(None, &AuthResponse::pam("user", "password"))
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn linux_audio_encoder_preserves_legacy_pcm_and_emits_bounded_v1_opus() {
        let policy = AudioPolicy {
            opus_available: true,
            pcm_available: true,
        };
        let pcm: Vec<u8> = (0..3_840).map(|index| (index % 251) as u8).collect();
        let queue = AudioQueue::new();
        let mut encoder =
            AudioFrameEncoder::new(policy.resolve(None, true, 128)).expect("legacy encoder");
        assert_eq!(
            encoder.encode(&pcm, 0x1122_3344, &queue),
            crate::session::audio::EncodeOutcome::Packet
        );
        let legacy = queue.dequeue().await.expect("legacy packet");
        assert_eq!(legacy.codec, AudioCodec::Pcm);
        assert_eq!(legacy.payload, pcm);

        let peer = policy.capabilities();
        encoder
            .reconfigure(policy.resolve(Some(&peer), true, 128))
            .expect("Opus configure");
        assert_eq!(
            encoder.encode(&pcm, 0x1122_3344, &queue),
            crate::session::audio::EncodeOutcome::Packet
        );
        let opus = queue.dequeue().await.expect("Opus packet");
        assert_eq!(opus.codec, AudioCodec::Opus);
        assert!((1..=arcen_media::audio::MAX_OPUS_PACKET_BYTES).contains(&opus.payload.len()));

        let mut decoder = arcen_media::audio::OpusDecoder::new().expect("decoder");
        let mut decoded = [0i16; 1_920];
        decoder
            .decode(&opus.payload, &mut decoded)
            .expect("decode host packet");

        encoder
            .reconfigure(policy.resolve(Some(&peer), true, 64))
            .expect("bitrate update");
        assert_eq!(
            encoder.encode(&pcm, 2, &queue),
            crate::session::audio::EncodeOutcome::Packet
        );
        encoder
            .reconfigure(policy.resolve(Some(&peer), false, 64))
            .expect("disable");
        assert_eq!(
            encoder.encode(&pcm, 3, &queue),
            crate::session::audio::EncodeOutcome::Skipped
        );
    }

    #[tokio::test]
    async fn linux_audio_waits_for_v1_result_mailbox_before_activation() {
        let peer = AudioPolicy {
            opus_available: true,
            pcm_available: true,
        }
        .capabilities();
        let disabled = AudioPolicy {
            opus_available: true,
            pcm_available: true,
        }
        .resolve(Some(&peer), false, 0);
        let audio = AudioControl::new(true, true, true, Some(peer), disabled);
        let (control, mut receiver) = ControlSender::channel(1);
        assert!(control.send_best_effort(Message::Text("occupied".into()), "test"));

        let stream = audio.resolve_with_codec_preflight(true, 128);
        let send = send_audio_result_required(&control, stream);
        tokio::pin!(send);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut send)
            .await
            .is_err());
        assert!(!audio.stream().is_enabled());

        assert!(receiver.try_recv().is_ok());
        if send.await {
            audio.set_stream(stream);
        }
        assert_eq!(audio.stream().codec, Some(AudioCodec::Opus));
        let result = receiver.try_recv().expect("queued audio result");
        assert!(matches!(result, WriterControl::Message(Message::Text(_))));
    }

    #[test]
    fn linux_audio_reports_capture_unavailable_without_disabling_other_media() {
        let peer = AudioPolicy {
            opus_available: true,
            pcm_available: true,
        }
        .capabilities();
        let initial = AudioPolicy {
            opus_available: true,
            pcm_available: true,
        }
        .resolve(Some(&peer), false, 0);
        let audio = AudioControl::new(true, true, false, Some(peer), initial);
        let stream = audio.resolve(true, 128);
        assert!(!stream.is_enabled());
        assert_eq!(
            stream.reason,
            arcen_protocol::messages::AudioStreamReason::CaptureUnavailable
        );
        audio.record_sent(42);
        audio.record_encode_failure();
        assert_eq!(audio.wire_frames_sent(), 1);
        assert_eq!(audio.wire_bytes_sent(), 42);
        assert_eq!(audio.encode_failures(), 1);
    }

    #[test]
    fn health_state_rank_orders_by_severity() {
        assert!(
            health_state_rank(arcen_telemetry::HealthState::Ok)
                < health_state_rank(arcen_telemetry::HealthState::Degraded)
        );
        assert!(
            health_state_rank(arcen_telemetry::HealthState::Degraded)
                < health_state_rank(arcen_telemetry::HealthState::Critical)
        );
    }

    #[test]
    fn effective_profile_fields_report_level_name_and_source() {
        let fields = effective_profile_fields(
            OperationalProfile::Debug,
            "cli_override",
            StructuredFields::default(),
        );
        assert_eq!(
            fields.as_map().get("profile_level"),
            Some(&FieldValue::Integer(3))
        );
        assert_eq!(
            fields.as_map().get("profile_name"),
            Some(&FieldValue::String("debug".to_string()))
        );
        assert_eq!(
            fields.as_map().get("profile_source"),
            Some(&FieldValue::String("cli_override".to_string()))
        );
        // At start the record also carries the effective operator settings.
        let config = Config::default();
        let settings = arcen_session::operator_policy::effective_settings_fields(
            &config.multi_monitor_policy,
            &config.log_policy,
        );
        let fields =
            effective_profile_fields(OperationalProfile::Critical, "config_level", settings);
        assert_eq!(
            fields.as_map().get("multi_monitor"),
            Some(&FieldValue::String(config.multi_monitor_policy.summary()))
        );
        arcen_telemetry::ValidatedLifecycleEvent::new(
            LifecycleEventKind::EffectiveProfile,
            eventlog::random_correlation_id(),
            fields,
        )
        .expect("the settings are declared fields");
        // Production default (Level0/Critical) must round-trip too — this is
        // the packaged default, never baked-in Debug/pier-linux.example.internal.
        let production = effective_profile_fields(
            OperationalProfile::Critical,
            "production_default",
            StructuredFields::default(),
        );
        assert_eq!(
            production.as_map().get("profile_level"),
            Some(&FieldValue::Integer(0))
        );
    }

    #[test]
    fn service_health_snapshot_reports_worst_committed_state_since_last_tick_and_resets() {
        let (emitter, recorded) = LifecycleEmitter::recording();
        let service_health = arcen_observability::ServiceHealth::new();

        // Nothing observed yet: never a stand-in healthy value.
        emit_service_health_snapshot(&emitter, &service_health);
        assert_eq!(
            recorded
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .fields()
                .as_map()
                .get("overall_state"),
            Some(&FieldValue::String("unavailable".to_string()))
        );

        service_health.record(Some(arcen_telemetry::HealthState::Ok));
        service_health.record(Some(arcen_telemetry::HealthState::Critical));
        emit_service_health_snapshot(&emitter, &service_health);
        let events = recorded.lock().unwrap();
        assert_eq!(
            events
                .last()
                .unwrap()
                .fields()
                .as_map()
                .get("overall_state"),
            Some(&FieldValue::String("critical".to_string())),
            "the worst of the two sessions observed in the window must win"
        );
        assert_eq!(
            service_health.take(),
            None,
            "read-and-reset must not leave a stale severity for the next 60s window"
        );
    }

    /// A journald/syslog fake whose journal and syslog sends both always
    /// fail, mirroring `eventlog::tests::FakeDatagramApi` but scoped to this
    /// module since that fixture is private to `eventlog`.
    struct AlwaysFailJournalApi;

    impl crate::eventlog::JournalSyslogApi for AlwaysFailJournalApi {
        fn send_journal(&self, _bytes: &[u8]) -> Result<(), crate::eventlog::SocketSendError> {
            Err(crate::eventlog::SocketSendError::Unavailable)
        }

        fn send_syslog(&self, _bytes: &[u8]) -> Result<(), crate::eventlog::SocketSendError> {
            Err(crate::eventlog::SocketSendError::Unavailable)
        }
    }

    /// Re-review finding #3: sink loss must be drained and reported at the
    /// **service** heartbeat (`emit_service_loss_notices`, wired into
    /// `serve`'s own independent timer), not only from a per-session health
    /// tick — this is the exact call a short-lived session (which may end
    /// before its own first snapshot) can never provide on its own.
    #[test]
    fn service_loss_notices_drains_and_reports_without_a_session() {
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let runtime = arcen_observability::ObservabilityBuilder::new(
            arcen_telemetry::TelemetryRole::Host,
            arcen_telemetry::TelemetryComponent::new("pier").expect("valid component"),
            arcen_telemetry::TelemetryPlatform::Linux,
            arcen_telemetry::OperationalProfile::Debug,
        )
        .canonical_writer("test", SharedBufferWriter(Arc::clone(&buffer)))
        .arcen_log(None::<String>)
        .register_sink(
            "journald",
            crate::eventlog::CanonicalJournalSink::new(AlwaysFailJournalApi),
        )
        .build()
        .expect("test observability runtime");
        let runtime = Arc::new(runtime);
        let emitter = LifecycleEmitter::new(runtime.handle(), Some("test-host".to_string()));

        // Drive one lifecycle event through the bridge with no session in
        // scope at all: both journal and syslog fail, so the shared runtime
        // counts one `delivery_failure` loss for the "journald" sink.
        crate::emit_lifecycle_event(
            &emitter,
            LifecycleEventKind::ServiceStart,
            eventlog::random_correlation_id(),
            {
                let mut fields = StructuredFields::default();
                let _ = fields.insert("component", FieldValue::String("arcen-pier".to_string()));
                fields
            },
        );
        runtime
            .handle()
            .flush(Duration::from_secs(1))
            .expect("flush sinks");

        buffer.lock().expect("buffer lock").clear();
        emit_service_loss_notices(&emitter);
        runtime
            .handle()
            .flush(Duration::from_secs(1))
            .expect("flush sinks");
        let text = String::from_utf8(buffer.lock().expect("buffer lock").clone())
            .expect("utf8 canonical output");
        let line = text
            .lines()
            .next()
            .expect("the service heartbeat must drain and report the delta with no session");
        let value: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
        assert_eq!(
            value["fields"]["sink"],
            serde_json::json!("journald:delivery_failure")
        );
        assert_eq!(value["fields"]["dropped_count"], serde_json::json!(1));

        // A second service-heartbeat drain with nothing new must be silent.
        buffer.lock().expect("buffer lock").clear();
        emit_service_loss_notices(&emitter);
        runtime
            .handle()
            .flush(Duration::from_secs(1))
            .expect("flush sinks");
        assert!(
            buffer.lock().expect("buffer lock").is_empty(),
            "draining twice in a row without new loss must not re-emit a stale delta"
        );
    }

    /// A second Deck refused while another holds the session slot is in a
    /// `logging.level` 0 log (#536): who was refused, and why.
    #[test]
    fn a_busy_refusal_is_recorded_at_the_critical_profile() {
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let runtime = arcen_observability::ObservabilityBuilder::new(
            arcen_telemetry::TelemetryRole::Host,
            arcen_telemetry::TelemetryComponent::new("pier").expect("valid component"),
            arcen_telemetry::TelemetryPlatform::Linux,
            arcen_telemetry::OperationalProfile::Critical,
        )
        .canonical_writer("test", SharedBufferWriter(Arc::clone(&buffer)))
        .arcen_log(None::<String>)
        .build()
        .expect("test observability runtime");
        let runtime = Arc::new(runtime);
        let emitter = LifecycleEmitter::new(runtime.handle(), Some("test-host".to_string()));
        let identity = crate::session::identity::UserIdentity {
            username: "alice".to_string(),
            uid: 1002,
            gid: 1002,
            supplementary_groups: Vec::new(),
            home: std::path::PathBuf::from("/home/alice"),
            shell: std::path::PathBuf::from("/bin/bash"),
        };
        record_session_busy(
            &emitter,
            &eventlog::random_correlation_id(),
            "203.0.113.7",
            Some((&identity, true)),
        );
        runtime
            .handle()
            .flush(Duration::from_secs(1))
            .expect("flush sinks");
        let text = String::from_utf8(buffer.lock().expect("buffer lock").clone())
            .expect("utf8 canonical output");
        let events: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid JSON line"))
            .collect();
        let event = |name: &str| {
            events
                .iter()
                .find(|event| event.to_string().contains(name))
                .unwrap_or_else(|| panic!("{name} at level 0: {text}"))
                .clone()
        };
        let handover = event("SESSION_HANDOVER");
        assert!(handover.to_string().contains("remote_busy"), "{handover}");
        assert!(handover.to_string().contains("arcen"), "{handover}");
        let failed = event("SESSION_AUTH_FAIL");
        assert!(failed.to_string().contains("session_busy"), "{failed}");
        assert!(failed.to_string().contains("\"desktop\""), "{failed}");
    }

    /// With nothing authenticated (`auth_mode` none) a busy refusal is no
    /// failed sign-in: its error line is kept, `SESSION_AUTH_FAIL` is not.
    #[test]
    fn a_busy_refusal_without_authentication_is_no_failed_sign_in() {
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let runtime = arcen_observability::ObservabilityBuilder::new(
            arcen_telemetry::TelemetryRole::Host,
            arcen_telemetry::TelemetryComponent::new("pier").expect("valid component"),
            arcen_telemetry::TelemetryPlatform::Linux,
            arcen_telemetry::OperationalProfile::Critical,
        )
        .canonical_writer("test", SharedBufferWriter(Arc::clone(&buffer)))
        .arcen_log(None::<String>)
        .build()
        .expect("test observability runtime");
        let runtime = Arc::new(runtime);
        let emitter = LifecycleEmitter::new(runtime.handle(), Some("test-host".to_string()));
        let dispatch = runtime.dispatch();
        tracing::dispatcher::with_default(&dispatch, || {
            record_session_busy(
                &emitter,
                &eventlog::random_correlation_id(),
                "203.0.113.7",
                None,
            );
        });
        runtime
            .handle()
            .flush(Duration::from_secs(1))
            .expect("flush sinks");
        let text = String::from_utf8(buffer.lock().expect("buffer lock").clone())
            .expect("utf8 canonical output");
        assert!(!text.contains("SESSION_AUTH_FAIL"), "{text}");
        assert!(!text.contains("SESSION_HANDOVER"), "{text}");
        assert!(
            text.contains("session_busy"),
            "the error line is kept: {text}"
        );
    }

    /// Finding #3 (this round): `unreported_loss_error`'s pure
    /// zero/nonzero decision — the last step of the orderly shutdown
    /// drain — must return `Ok` for a fully-reported drain and an
    /// explicit, count-carrying `Err` (never a silent discard) for any
    /// residual.
    #[test]
    fn unreported_loss_error_is_ok_when_empty_and_an_explicit_err_otherwise() {
        assert_eq!(unreported_loss_error(0), Ok(()));
        let error = unreported_loss_error(3).expect_err("a nonzero residual must be an error");
        assert!(
            error.contains('3'),
            "the error must name the exact unreported residual count: {error}"
        );
    }

    /// Finding #3 (this round): a sink-loss delta that occurred after the
    /// **last** periodic service heartbeat (so no `emit_service_loss_notices`
    /// call has drained it yet) must still be drained, emitted, and flushed
    /// by the orderly shutdown sequence itself — a service that stops
    /// between two heartbeats must never silently lose that delta just
    /// because the process is exiting.
    #[test]
    fn shutdown_drain_reports_loss_that_occurred_after_the_last_heartbeat() {
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let runtime = arcen_observability::ObservabilityBuilder::new(
            arcen_telemetry::TelemetryRole::Host,
            arcen_telemetry::TelemetryComponent::new("pier").expect("valid component"),
            arcen_telemetry::TelemetryPlatform::Linux,
            arcen_telemetry::OperationalProfile::Debug,
        )
        .canonical_writer("test", SharedBufferWriter(Arc::clone(&buffer)))
        .arcen_log(None::<String>)
        .register_sink(
            "journald",
            crate::eventlog::CanonicalJournalSink::new(AlwaysFailJournalApi),
        )
        .build()
        .expect("test observability runtime");
        let runtime = Arc::new(runtime);
        let emitter = LifecycleEmitter::new(runtime.handle(), Some("test-host".to_string()));

        // One lifecycle event whose journald delivery fails — a loss delta
        // now exists that no heartbeat has drained yet (this test never
        // calls `emit_service_loss_notices` before the shutdown drain).
        crate::emit_lifecycle_event(
            &emitter,
            LifecycleEventKind::ServiceStart,
            eventlog::random_correlation_id(),
            {
                let mut fields = StructuredFields::default();
                let _ = fields.insert("component", FieldValue::String("arcen-pier".to_string()));
                fields
            },
        );
        runtime
            .handle()
            .flush(Duration::from_secs(1))
            .expect("flush sinks");
        buffer.lock().expect("buffer lock").clear();

        let outcome =
            drain_final_loss_before_stop(&emitter, &runtime.handle(), Duration::from_secs(1));
        assert_eq!(
            outcome,
            Ok(()),
            "a fully-reported drain must not surface as an error"
        );

        let text = String::from_utf8(buffer.lock().expect("buffer lock").clone())
            .expect("utf8 canonical output");
        let line = text
            .lines()
            .next()
            .expect("the shutdown drain itself must emit the never-yet-heartbeat-drained delta");
        let value: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
        assert_eq!(
            value["fields"]["sink"],
            serde_json::json!("journald:delivery_failure")
        );
        assert_eq!(value["fields"]["dropped_count"], serde_json::json!(1));
    }

    /// Finding #3 (this round): a bounded-flush failure during the
    /// shutdown drain (the process's very last chance to deliver
    /// `SERVICE_STOP` and any pending loss notices) must surface as an
    /// explicit error, never be silently swallowed as a clean shutdown.
    #[test]
    fn shutdown_drain_reports_a_flush_failure_instead_of_swallowing_it() {
        let (emitter, runtime) = crate::eventlog::test_support::emitter_with_writer(
            crate::eventlog::test_support::AlwaysFailWriter,
        );
        let outcome =
            drain_final_loss_before_stop(&emitter, &runtime.handle(), Duration::from_secs(1));
        assert!(
            outcome.is_err(),
            "a canonical-writer flush failure must be reported, not swallowed"
        );
        assert!(
            outcome
                .unwrap_err()
                .contains("flush before shutdown loss drain"),
            "the error must name which bounded step failed"
        );
    }

    /// Fix (this round): every bounded phase of the shutdown drain must
    /// run unconditionally — a flush failure on one unhealthy sink must
    /// never skip emitting/delivering the loss notice it just produced to
    /// a separate, healthy, non-origin sink. Two canonical writers are
    /// registered: `"broken"`, whose every flush fails (producing exactly
    /// one `FlushFailure` delta the moment the drain's own first flush
    /// runs), and `"healthy"`, a normal in-memory buffer that must still
    /// receive the resulting origin-excluding `TELEMETRY_DROPPED` notice.
    #[test]
    fn shutdown_drain_delivers_a_flush_failure_notice_to_the_healthy_sink_despite_the_broken_one() {
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let runtime = arcen_observability::ObservabilityBuilder::new(
            arcen_telemetry::TelemetryRole::Host,
            arcen_telemetry::TelemetryComponent::new("pier").expect("valid component"),
            arcen_telemetry::TelemetryPlatform::Linux,
            arcen_telemetry::OperationalProfile::Debug,
        )
        .canonical_writer("broken", crate::eventlog::test_support::AlwaysFailWriter)
        .canonical_writer("healthy", SharedBufferWriter(Arc::clone(&buffer)))
        .arcen_log(None::<String>)
        .build()
        .expect("test observability runtime");
        let runtime = Arc::new(runtime);
        let emitter = LifecycleEmitter::new(runtime.handle(), Some("test-host".to_string()));

        // No lifecycle event is emitted first: the only loss this test
        // exercises is the `FlushFailure` the drain's own first bounded
        // flush produces against the "broken" sink.
        let outcome =
            drain_final_loss_before_stop(&emitter, &runtime.handle(), Duration::from_secs(1));
        assert!(
            outcome.is_err(),
            "the broken sink's repeated flush failures must still be reported, not swallowed"
        );

        let text = String::from_utf8(buffer.lock().expect("buffer lock").clone())
            .expect("utf8 canonical output");
        let line = text.lines().next().expect(
            "the healthy sink must receive the origin-excluding TELEMETRY_DROPPED notice for \
             the broken sink's flush failure even though the drain overall still reports an \
             error",
        );
        let value: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
        assert_eq!(
            value["fields"]["sink"],
            serde_json::json!("broken:flush_failure")
        );
        assert_eq!(value["fields"]["dropped_count"], serde_json::json!(1));
    }

    /// Re-review finding #7 (shutdown race): `abort()` alone only requests
    /// cancellation and does not guarantee a spawned task has actually
    /// stopped before the caller continues. Awaiting the handle afterward
    /// (the pattern now used at the real `health.abort(); let _ =
    /// health.await;` call site before SESSION_END) must guarantee no
    /// further task activity is observable once the await returns.
    #[tokio::test]
    async fn abort_then_await_guarantees_no_activity_after_return() {
        let ticks = Arc::new(AtomicU64::new(0));
        let task_ticks = Arc::clone(&ticks);
        let handle = tokio::spawn(async move {
            loop {
                task_ticks.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
            }
        });

        // Let the task run for a bit so it is almost certainly mid-loop
        // when `abort` is requested below.
        tokio::time::sleep(Duration::from_millis(5)).await;
        handle.abort();
        let _ = handle.await;
        let ticks_at_join = ticks.load(Ordering::SeqCst);

        // If `abort()` alone (without awaiting) were relied on, a
        // still-scheduled poll could still run after this point; give any
        // such lingering activity ample time to occur.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            ticks_at_join,
            "no further task activity may occur once abort+await has returned, matching the \
             SESSION_END-adjacent `health.abort(); let _ = health.await;` shutdown ordering"
        );
    }
}

#[cfg(test)]
mod software_resize_tests {
    use super::*;
    use crate::session::wayland::{ReadyOutput, ReadyStream, WaylandAgentReady};

    fn ready(width: u32, height: u32, output_socket: bool) -> WaylandAgentReady {
        let runtime_dir = std::path::PathBuf::from("/run/user/1001/arcen-wayland-c9");
        WaylandAgentReady {
            compositor: "gnome-shell".into(),
            input_socket: runtime_dir.join("arcen-input.sock"),
            runtime_dir: runtime_dir.clone(),
            wayland_display: "wayland-0".into(),
            outputs: vec![ReadyOutput {
                connector: "Meta-0".into(),
                width,
                height,
                refresh_hz: 60,
            }],
            streams: vec![ReadyStream {
                connector: "Meta-0".into(),
                node_id: 41,
                width,
                height,
                x: 0,
                y: 0,
            }],
            input_device_types: 7,
            generation: 1,
            compositor_render_node: None,
            compositor_gpu_pci: None,
            compositor_gpu_vendor: None,
            output_mode: arcen_session::wayland_outputs::VirtualOutputMode::RemoteMonitors,
            output_socket: output_socket.then(|| runtime_dir.join("arcen-output.sock")),
            x11: None,
            cursor_mode: crate::session::wayland::StreamCursorMode::Embedded,
            clipboard: None,
            composition: None,
        }
    }

    #[test]
    fn the_nvenc_probe_of_a_wayland_desktop_opens_the_gpu_its_capture_hand_off_names() {
        let identity = crate::session::identity::UserIdentity {
            username: "artist".into(),
            uid: 1001,
            gid: 100,
            supplementary_groups: vec![100],
            home: "/home/artist".into(),
            shell: "/bin/bash".into(),
        };
        let execution = crate::session::identity::UserExecution::new(
            identity.clone(),
            crate::session::identity::SessionEnvironment::build_wayland(
                &identity,
                "gnome",
                None,
                Vec::<(String, String)>::new(),
            ),
        );
        let sid =
            CorrelationId::parse_uuid("0f3c3b0e-8a1d-4c55-9e1f-2b7a7d1c5e01".to_string()).unwrap();
        let probe = |wayland: Option<&WaylandAgentReady>| {
            nvenc_probe_config(
                &Config::default(),
                "arcen-pier".into(),
                &execution,
                wayland,
                &sid,
            )
        };
        // The compositor (and so the encoder) is the second NVIDIA card,
        // not CUDA's first device.
        let mut on_second_gpu = ready(1920, 1080, false);
        on_second_gpu.compositor_gpu_pci = Some("0000:02:00.0".into());
        on_second_gpu.compositor_gpu_vendor =
            Some(arcen_media::video::capture_handoff::NVIDIA_PCI_VENDOR);
        let measured = probe(Some(&on_second_gpu)).expect("the hand-off names the encoder GPU");
        assert_eq!(
            capenc::named_capture_gpu(&measured).as_deref(),
            Some("pci=0000:02:00.0")
        );
        // A hand-off that names no encoder GPU leaves capture to CUDA's
        // choice: nothing is measured, and nothing changes.
        assert!(probe(Some(&ready(1920, 1080, false))).is_none());
        // An Xorg desktop is measured with the session's own environment.
        assert!(probe(None).is_some());
    }

    #[test]
    fn a_software_resize_is_fitted_to_openh264_on_wayland_and_xorg() {
        // Hardware: served as asked.
        assert_eq!(
            resize_target(2560, 1440, false, true, false),
            Some((2560, 1440))
        );
        // Software on Wayland: served as asked up to OpenH264's own
        // 3840x2160, beyond it fitted, aspect kept, width % 4.
        assert_eq!(
            resize_target(2560, 1440, true, true, false),
            Some((2560, 1440))
        );
        assert_eq!(
            resize_target(5120, 2880, true, true, false),
            Some((3840, 2160))
        );
        // The shared resolver keeps the aspect, so this one lands just under.
        assert_eq!(
            resize_target(5760, 3600, true, true, false),
            Some((3452, 2158))
        );
        assert_eq!(
            resize_target(1800, 1130, true, true, false),
            Some((1800, 1130))
        );
        let (width, height) = resize_target(6048, 3780, true, true, false).unwrap();
        assert!(width <= 3840 && height <= 2160 && width % 4 == 0 && height % 2 == 0);
        // Software on Xorg: the same OpenH264 fit, no ceiling of its own.
        assert_eq!(
            resize_target(2560, 1440, true, false, false),
            Some((2560, 1440))
        );
        assert_eq!(
            resize_target(5120, 2880, true, false, false),
            Some((3840, 2160))
        );
        // Malformed geometry is refused either way.
        assert_eq!(resize_target(1922, 1080, true, true, false), None);
        // A ten-bit Xorg session: within the pixel budget unchanged, larger
        // fitted with its aspect kept (the depth-30 XShm path).
        assert_eq!(
            resize_target(3600, 2262, false, false, true),
            Some((3600, 2262))
        );
        assert_eq!(
            resize_target(5120, 2880, false, false, true),
            Some((3840, 2160))
        );
        assert_eq!(
            resize_target(5120, 2880, false, false, false),
            Some((5120, 2880))
        );
        assert_eq!(resize_target(1920, 1081, false, true, false), None);
    }

    #[test]
    fn a_reattach_refits_an_oversize_output_only_on_a_software_host() {
        use arcen_session::desktop_provider::DesktopProvider;
        let software = Config {
            desktop_provider: DesktopProvider::Wayland,
            encoder: EncoderRequest::SoftwareH264,
            ..Config::default()
        };
        assert_eq!(
            wayland_software_refit(&software, &ready(7680, 4320, true)),
            Some((3840, 2160))
        );
        // Already within the limits, or a fixed (startup-monitor) output.
        assert_eq!(
            wayland_software_refit(&software, &ready(2560, 1600, true)),
            None
        );
        assert_eq!(
            wayland_software_refit(&software, &ready(7680, 4320, false)),
            None
        );
        // A native host keeps its output.
        let native = Config {
            desktop_provider: DesktopProvider::Wayland,
            ..Config::default()
        };
        assert_eq!(
            wayland_software_refit(&native, &ready(7680, 4320, true)),
            None
        );
    }
}
