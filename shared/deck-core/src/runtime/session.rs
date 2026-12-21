// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#![allow(
    missing_debug_implementations,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::disallowed_methods,
    clippy::expect_used,
    clippy::large_enum_variant,
    clippy::large_futures,
    clippy::manual_let_else,
    clippy::match_same_arms,
    clippy::match_wildcard_for_single_variants,
    clippy::missing_errors_doc,
    clippy::missing_fields_in_debug,
    clippy::needless_pass_by_value,
    clippy::redundant_else,
    clippy::result_large_err,
    clippy::struct_excessive_bools,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::trivially_copy_pass_by_ref,
    clippy::type_complexity,
    clippy::unnecessary_wraps,
    clippy::unwrap_used,
    clippy::assigning_clones,
    clippy::needless_continue,
    clippy::collapsible_if,
    clippy::if_not_else,
    unused_assignments,
    reason = "the session engine moved verbatim from the macOS Deck (ADR 0024 step 4); \
              these lints are tightened in follow-ups, never by changing behaviour in the move"
)]

use arcen_session::network_reachability::{
    ReachabilityFailure, classify_reachability_error, should_preflight_local_network,
};
use arcen_telemetry::{
    CorrelationId, FieldValue, HealthCause, HealthState, HealthTracker, LifecycleEventKind,
    StructuredFields,
};
use arcen_transport::BoundedTransportPolicy;
use arcen_transport::quic::{
    DIRECT_QUIC_ALPN_PROTOCOL, DirectQuicDialParams, LaneRuntimeConfig, QuicTransportError,
    SessionLaneSetupError, SessionLaneSocket, connect_session_lanes, lane_transport_config_arc,
};
use futures_util::{Sink, SinkExt, Stream, StreamExt, stream::FuturesUnordered};
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(feature = "experimental-raw-hid")]
use std::collections::HashMap;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Error as WebSocketError, Message};
use tracing::Instrument;
use url::Url;
use zeroize::{Zeroize, Zeroizing};

use crate::client_telemetry::ClientTelemetry;
use crate::decode::DecodeCapabilities;
use crate::reconnect::ResumeAttempt;
use crate::runtime::clipboard_session::{ClipboardSession, ReceivedHostItem, deck_negotiation};
use crate::runtime::connector::{DirectTransportKind, resolve_transport};
use crate::runtime::frame_queue::{
    IncomingMediaLimits, IncomingMediaReceiver, IncomingMediaSender, VideoRouteAdmission,
    incoming_media_inbox,
};
pub use crate::runtime::session_events::{PeerEventSender, SessionEvents};
use crate::runtime::tls::{
    CertInfo, TOFU_CAPTURE_REJECT_ERROR, TOFU_PIN_MISMATCH_ERROR, TlsTrustConfig, TlsTrustError,
    is_tofu_capture_reject_message, is_tofu_pin_mismatch_message,
};
use arcen_protocol::auth::hash_password;
use arcen_protocol::fsm::{ClientEvent, ClientFsm};
use arcen_protocol::messages::{
    AUTH_REQUEST, AUTH_RESULT, AudioBitrateTierMsg, AuthRequest, AuthResponse, AuthResult,
    CLIPBOARD_DATA, CLIPBOARD_PROTOCOL_VERSION, ClientHelloMsg, ClientMonitor,
    ClientNetworkSnapshotMsg, ClientVideoCapabilitiesMsg, ClipboardDataMsg, ClipboardPolicyMsg,
    CursorMode, HEALTH_PONG, HealthPingMsg, HealthPongMsg, INPUT_PROTOCOL_VERSION,
    InitialVideoRequestMsg, InputCapabilitiesMsg, InputCapabilityAvailability,
    MICROPHONE_STREAM_RESULT, MICROPHONE_STREAM_STOP, MicrophoneStreamConfigMsg,
    MicrophoneStreamReason, MicrophoneStreamResultMsg, MicrophoneStreamStopMsg,
    NetworkInterfaceKind, NetworkScopeMsg, QualitySettings, ResumeErrorCode, SERVER_HELLO,
    ServerHelloMsg, TabletModeCapabilitiesMsg, TabletModeMsg, VideoSelectionIntent, msg_type,
    supports_region_input_v1,
};
use arcen_protocol::served_layout::{LayoutRequest, served_layout};
use arcen_protocol::wire::{
    FrameType, MicrophoneHeader, decode_clipboard_chunk, encode_microphone_header,
};

mod account_switch;

const MAX_INCOMING_CONTROL_SIZE: usize = 1024 * 1024;
const MAX_RESUME_GRANT_BYTES: usize = 8_192;
const MAX_DISCLAIMER_CONTENT_BYTES: usize = 16 * 1024;
const AUTH_INTERACTION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
// Stay clear of hosts that reject requests received just inside their 500 ms guard.
const FULL_FRAME_RETRY_INTERVAL: Duration = Duration::from_millis(750);
// Streaming keepalive: send a WebSocket Ping every N seconds so a dead write
// path surfaces quickly, and declare a stall if nothing arrives for STALL_TIMEOUT.
// 6 s is short enough to trigger reconnect before the user sees a frozen frame
// and manually disconnects; Pings every 2 s keep the RTT window small.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
const STALL_TIMEOUT: Duration = Duration::from_secs(6);
const OUTBOUND_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const CLIENT_QOS_INTERVAL: Duration = Duration::from_secs(5);
const CLIENT_PROOF_INTERVALS: u64 = 12;

type DirectQuicSocket = crate::runtime::lanes::DeckLaneSocket;

pub(super) enum DirectSessionSocket {
    Quic(DirectQuicSocket),
}

impl DirectSessionSocket {
    fn quic_feedback(&self) -> Option<arcen_transport::quic::FeedbackSnapshot> {
        match self {
            Self::Quic(socket) => Some(arcen_transport::quic::FeedbackSnapshot::from_connection(
                socket.lanes().connection(),
            )),
        }
    }

    fn record_local_stall(&self) {
        match self {
            Self::Quic(socket) => socket.record_local_stall(),
        }
    }

    /// The SHA-256 of the certificate the peer presented, lowercase hex.
    pub(super) fn peer_certificate_sha256(&self) -> Option<String> {
        match self {
            Self::Quic(socket) => socket.peer_certificate_sha256(),
        }
    }

    /// The connection's lanes (ADR 0014); `None` on a transport without them.
    fn lanes(&self) -> Option<arcen_transport::quic::LaneConnection> {
        match self {
            Self::Quic(socket) => Some(socket.lanes().clone()),
        }
    }
}

impl crate::runtime::lanes::SecretSink for DirectSessionSocket {
    async fn send_secret(&mut self, text: Zeroizing<String>) -> Result<(), WebSocketError> {
        let Self::Quic(socket) = self;
        socket.send_secret(text).await
    }
}

impl Sink<Message> for DirectSessionSocket {
    type Error = WebSocketError;

    fn poll_ready(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        match self.get_mut() {
            Self::Quic(socket) => Pin::new(socket).poll_ready(context),
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        match self.get_mut() {
            Self::Quic(socket) => Pin::new(socket).start_send(item),
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        match self.get_mut() {
            Self::Quic(socket) => Pin::new(socket).poll_flush(context),
        }
    }

    fn poll_close(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        match self.get_mut() {
            Self::Quic(socket) => Pin::new(socket).poll_close(context),
        }
    }
}

impl Stream for DirectSessionSocket {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.get_mut() {
            Self::Quic(socket) => Pin::new(socket).poll_next(context),
        }
    }
}

#[cfg(feature = "experimental-raw-hid")]
struct PermissionEventDeduper {
    granted: AtomicBool,
    denied: AtomicBool,
}

#[cfg(feature = "experimental-raw-hid")]
impl PermissionEventDeduper {
    const fn new() -> Self {
        Self {
            granted: AtomicBool::new(false),
            denied: AtomicBool::new(false),
        }
    }

    fn claim(&self, kind: LifecycleEventKind) -> bool {
        let flag = match kind {
            LifecycleEventKind::PermissionGranted => &self.granted,
            LifecycleEventKind::PermissionDenied => &self.denied,
            _ => return true,
        };
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[cfg(feature = "experimental-raw-hid")]
static PROCESS_PERMISSION_EVENTS: PermissionEventDeduper = PermissionEventDeduper::new();

/// Stand-in for the raw-HID event receiver used when the crate is built
/// without the `experimental-raw-hid` feature. `recv()` never resolves, so
/// this branch of the main `tokio::select!` loop is structurally present
/// (the macro has no per-branch `#[cfg]` support) but never actually fires,
/// and no raw-HID vendor code is compiled into default builds at all.
#[cfg(not(feature = "experimental-raw-hid"))]
struct DisabledHidEventReceiver;

#[cfg(not(feature = "experimental-raw-hid"))]
impl DisabledHidEventReceiver {
    async fn recv(&mut self) -> Option<std::convert::Infallible> {
        std::future::pending().await
    }
}

/// A device being captured for a Pier that takes devices after the hello:
/// the tick, why, and the platform's capture.
type PendingUsbCapture = (
    crate::hid_devices::ForwardTick,
    String,
    crate::runtime::usb::BoxFuture<
        'static,
        Result<Box<dyn crate::runtime::usb::UsbTabletResponder>, String>,
    >,
);

/// The capture of [`PendingUsbCapture`] once it finished (pending forever
/// while there is none).
async fn next_usb_capture(
    capture: &mut Option<PendingUsbCapture>,
) -> (
    crate::hid_devices::ForwardTick,
    String,
    Result<Box<dyn crate::runtime::usb::UsbTabletResponder>, String>,
) {
    match capture.as_mut() {
        Some((_, _, future)) => {
            let result = future.as_mut().await;
            let (tick, reason, _) = capture.take().expect("polled above");
            (tick, reason, result)
        }
        None => std::future::pending().await,
    }
}

/// Starts capturing the next queued device when none is being captured.
#[cfg_attr(not(feature = "native-tablet"), allow(unused_variables))]
fn start_next_usb_capture(
    services: &Arc<dyn crate::services::DeckServices>,
    queue: &mut crate::runtime::usb::UsbCaptures,
    capture: &mut Option<PendingUsbCapture>,
) {
    #[cfg(feature = "native-tablet")]
    if capture.is_none() {
        if let Some((tick, reason)) = queue.start_next() {
            if let crate::hid_devices::ForwardTick::Device {
                vendor_id,
                product_id,
                serial,
                ..
            } = &tick
            {
                let future = crate::runtime::usb::held_or_captured_device(
                    services.as_ref(),
                    *vendor_id,
                    *product_id,
                    serial.clone(),
                );
                *capture = Some((tick, reason, future));
            }
        }
    }
}

/// Sends a per-device record on the bulk lane, in order with the URB
/// frames.
fn usb_record(record: &impl serde::Serialize) -> Option<Message> {
    serde_json::to_string(record).ok().map(Message::Text)
}

fn abort_on_microphone_cleanup_timeout() -> ! {
    tracing::error!(
        target: crate::log_target::TRANSPORT,
        "microphone cleanup exceeded the session close deadline; terminating fail closed",
    );
    std::process::abort();
}

struct CaptureCancelState {
    session_closed: Arc<AtomicBool>,
    generation: Option<Arc<AtomicBool>>,
}

type CaptureCancelSlot = Arc<Mutex<CaptureCancelState>>;

struct SessionCancellation {
    closed: Arc<AtomicBool>,
    bulk_disabled: AtomicBool,
    close_signal: watch::Sender<bool>,
    capture: CaptureCancelSlot,
    microphone_lifecycle: Arc<AtomicBool>,
    deadline: Mutex<Option<tokio::time::Instant>>,
}

impl SessionCancellation {
    fn new() -> (Arc<Self>, watch::Receiver<bool>) {
        let (close_signal, receiver) = watch::channel(false);
        let closed = Arc::new(AtomicBool::new(false));
        (
            Arc::new(Self {
                closed: Arc::clone(&closed),
                bulk_disabled: AtomicBool::new(false),
                close_signal,
                capture: Arc::new(Mutex::new(CaptureCancelState {
                    session_closed: closed,
                    generation: None,
                })),
                microphone_lifecycle: Arc::new(AtomicBool::new(false)),
                deadline: Mutex::new(None),
            }),
            receiver,
        )
    }

    fn close(&self) {
        let _ = self.close_deadline();
        let capture = self
            .capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.closed.store(true, Ordering::Release);
        if let Some(cancel) = capture.generation.as_ref() {
            cancel.store(true, Ordering::Release);
        }
        drop(capture);
        self.close_signal.send_replace(true);
    }

    fn close_deadline(&self) -> tokio::time::Instant {
        let mut deadline = self
            .deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *deadline.get_or_insert_with(|| tokio::time::Instant::now() + CLOSE_TIMEOUT)
    }

    fn cleanup_deadline(&self) -> tokio::time::Instant {
        if self.is_closed() {
            self.close_deadline()
        } else {
            tokio::time::Instant::now() + CLOSE_TIMEOUT
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    async fn cancelled(&self, receiver: &mut watch::Receiver<bool>) {
        if self.is_closed() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow_and_update() {
                return;
            }
        }
    }
}

async fn cancellable_setup<T>(
    future: impl std::future::Future<Output = Result<T, ConnectSmokeError>>,
    cancellation: &SessionCancellation,
    close_receiver: &mut watch::Receiver<bool>,
) -> Result<T, ConnectSmokeError> {
    tokio::select! {
        biased;
        () = cancellation.cancelled(close_receiver) => Err(ConnectSmokeError::SessionClosed),
        result = future => result,
    }
}

/// What the client asks the host to stream. The default stays the
/// conservative WebSocket MVP profile (H.264 / 4:2:0 / 8-bit / limited range
/// / BT.709 / 15 fps) that the CPU-upload viewer path is known to sustain at
/// 4K; the CLI can request the native 4:4:4 path (h265 / yuv444) for
/// latency/quality testing.
///
/// `codec`/`chroma`/`bit_depth`/`color_range`/`color_matrix`/`encode_intent`
/// are wire tokens (`arcen_media::VideoCodec::token`/
/// `ChromaSubsampling::token`/`BitDepth::token`/`ColorRange::token`/
/// `ColorMatrix::token`/`EncodeIntent::token`), not typed
/// values: this profile is exactly the payload `rust_viewer_quality_settings`
/// forwards into `QualitySettings`, and keeping it as the wire's own strings
/// avoids a parallel typed copy of the same axes. `video_selection`
/// states whether the codec is exact or host-ranked; colour axes remain
/// explicit either way. The Deck's GUI path
/// populates every field here from
/// `ArcenApp::connect_options_with_stream_sizing_policy`, which resolves
/// `ColorFidelitySettings` (see `effective_color_fidelity_variant` in
/// `ui::app`) for the five colour axes, `PerformanceMode` for `max_fps`, and
/// `ClientSettings::encode_intent` for `encode_intent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamProfile {
    pub codec: String,
    pub chroma: String,
    /// Whether the codec is a diagnostic pin, a host-ranked ordinary-session
    /// preference, or a colour-fidelity target.
    pub video_selection: VideoSelectionIntent,
    pub max_fps: u32,
    /// Requested coded component depth, as a `BitDepth` wire token
    /// (`8`/`10`/`12`).
    pub bit_depth: String,
    /// Requested coded sample range (`limited`/`full`).
    pub color_range: String,
    /// Requested matrix coefficients (`bt709`/`identity`/`bt601`/`bt2020ncl`).
    pub color_matrix: String,
    /// Requested transfer characteristics (`bt709`/`srgb`/`pq`/`hlg`).
    ///
    /// **The axis that asks for HDR.** `pq` is what makes a host apply an HDR
    /// EDID, enable Advanced Color and take a wide capture; depth alone does
    /// not, because 10-bit BT.709 is an ordinary SDR request.
    pub transfer: String,
    /// Requested colour primaries (`bt709`/`bt2020`/`display_p3`).
    pub color_primaries: String,
    /// What the host's encoder should optimise for (`interactive`/`quality`).
    ///
    /// Not a colour axis: it never changes which pixels are requested, only
    /// how much the encoder is allowed to spend reaching them, so it takes
    /// no part in the negotiated-truth comparison the five axes above feed.
    pub encode_intent: String,
    /// What the host should preserve when the link is tight (`detail` or
    /// `motion`).
    pub motion_priority: String,
    /// Named product pipeline. `None` is Custom/developer exact axes.
    pub pipeline: Option<arcen_protocol::messages::StreamPipeline>,
}

impl Default for StreamProfile {
    fn default() -> Self {
        Self {
            codec: "h264".to_string(),
            chroma: "yuv420".to_string(),
            video_selection: VideoSelectionIntent::Exact,
            // Thirty, because that is what `PerformanceMode::Standard` asks
            // for and no preset this client offers is lower. A default of
            // fifteen silently halved every path that did not set the field
            // explicitly — including `--connect`, the headless form README
            // documents — and it looked exactly like a host that could not
            // keep up: the Pier was asked for 15 fps, served 15 fps, and
            // ScreenCaptureKit paced at 67 ms because that is 1/15 s.
            max_fps: 30,
            bit_depth: "8".to_string(),
            color_range: "limited".to_string(),
            color_matrix: "bt709".to_string(),
            transfer: "bt709".to_string(),
            color_primaries: "bt709".to_string(),
            encode_intent: "interactive".to_string(),
            motion_priority: "detail".to_string(),
            pipeline: None,
        }
    }
}

#[derive(Clone)]
pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    pub use_tls: bool,
    pub username: String,
    pub password: String,
    pub timeout: Duration,
    pub tls: TlsTrustConfig,
    pub profile: StreamProfile,
    /// Client display layout reported to the host on the auth response so it can
    /// size the session's X server to the client's real displays. Empty ⇒ the
    /// host uses its configured default size.
    pub monitors: Vec<ClientMonitor>,
    /// How the client wants displays handled ("`match_layout`" | "`single_primary`"
    /// | "windowed" | "pick").
    pub displays_mode: String,
    /// Validated local multi-monitor-v1 requested topology, present only when
    /// `displays_mode` is `match_layout` with more than one active local
    /// display. `send_auth` requires a host `AuthRequest.multi_monitor_v1`
    /// offer before attaching it; a legacy host (no offer) makes `send_auth`
    /// fail the connection with an explicit unsupported-host error rather
    /// than silently sending only the primary display.
    pub multi_monitor_topology:
        Option<crate::runtime::multi_monitor::RequestedMultiMonitorSelection>,
    /// IANA time-zone identifier captured once for this connection attempt.
    pub timezone: Option<String>,
    /// Cursor authority requested for the lifetime of this connection.
    pub cursor_preference: CursorMode,
    /// Explicit user instruction to replace a persistent remote desktop
    /// whose committed multi-monitor topology cannot serve this request.
    ///
    /// Set only after the user has chosen "start fresh" in response to the
    /// host reporting the conflict. Replacing the desktop closes the user's
    /// running remote applications, so it is never inferred.
    pub replace_incompatible_desktop: bool,
    /// Local persistent clipboard opt-in. Capability advertisement is false when off.
    pub clipboard_enabled: bool,
    /// Explicit per-launch microphone consent. Capture is never started when false.
    pub microphone_enabled: bool,
    /// Local persisted opt-in for typed tablet/pen input (`AppKit`
    /// `NSEventTypeTabletPoint`/`NSEventTypeTabletProximity` local
    /// termination). Advertised pen capability in `ClientHello` is always
    /// `Unavailable` when this is false, regardless of actual tablet
    /// presence, so the host never expects — and the typed path never
    /// activates — pen input the user has turned off.
    pub tablet_input_enabled: bool,
    /// Per-connection tablet mode request.
    pub tablet_mode_requested: TabletModeMsg,
    /// The device ticked in Settings › USB forwarding: what this
    /// connection captures for the host, once the Pier's hello shows it
    /// takes it ([`crate::hid_devices::forward_plan`]).
    pub usb_forward: crate::hid_devices::ForwardChoice,
    /// Caller-owned lock-free client experience counters.
    pub telemetry: Arc<ClientTelemetry>,
    /// The user's **Exact still image** switch (lossless refinement, ADR
    /// 0016). Off: the Deck does not ask for it and the host sends nothing.
    pub exact_still_image: bool,
    /// The user's **Keep the host's desk private** switch: sent as
    /// `AuthResponse.desk_privacy_request` (`private` or `visible`).
    pub keep_desk_private: bool,
    /// The canvas this connection asks for (ADR 0028): built from the
    /// sink's canvas executor and the user's switch
    /// ([`crate::canvas::CanvasRequest::for_sink`]), so a Deck without an
    /// executor never sends `canvas_v1`.
    pub canvas: crate::canvas::CanvasRequest,
    /// The refresh each Deck display shows frames at, and the display the
    /// session window is on, read on the UI thread when the connection is
    /// planned ([`crate::connect_plan::deck_display_refresh`]). `monitors`
    /// and `multi_monitor_topology` carry the virtual display mode to create
    /// (at most 60 Hz); this carries the displays' own rates, which hosts
    /// follow. `None` states nothing (hosts follow the mode's refresh).
    pub display_refresh: Option<arcen_protocol::messages::DeckDisplayRefreshMsg>,
    /// The platform's services (ADR 0024): decode capabilities, microphone,
    /// network facts, build identity, pen capture, Native tablet.
    pub services: Arc<dyn crate::DeckServices>,
    /// Whether this connection answers a host's offer to sign another
    /// account out (`account_switch_v1`): only the Decks' windows, which ask
    /// the user, and a test tool told what to answer. Every other
    /// connection keeps the refusal it always had.
    pub account_switch: crate::account_switch::AccountSwitchMode,
    /// Where to dial when it is not `host`: the address of the broker that
    /// listed this machine (ADR 0034). `host` is then the TLS server name the
    /// broker routes on and the machine's certificate is checked under.
    pub broker_route: Option<crate::broker::BrokerRoute>,
}

impl fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectOptions")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("use_tls", &self.use_tls)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("timeout", &self.timeout)
            .field("tls", &self.tls)
            .field("profile", &self.profile)
            .field("monitors", &self.monitors)
            .field("displays_mode", &self.displays_mode)
            .field("multi_monitor_topology", &self.multi_monitor_topology)
            .field("timezone", &self.timezone)
            .field("cursor_preference", &self.cursor_preference)
            .field("clipboard_enabled", &self.clipboard_enabled)
            .field("microphone_enabled", &self.microphone_enabled)
            .field("tablet_input_enabled", &self.tablet_input_enabled)
            .field("tablet_mode_requested", &self.tablet_mode_requested)
            .field("usb_forward", &self.usb_forward)
            .field("display_refresh", &self.display_refresh)
            .field("canvas", &self.canvas)
            .field("account_switch", &self.account_switch)
            .field("broker_route", &self.broker_route)
            .field("telemetry", &"<atomic counters>")
            .finish()
    }
}

impl Drop for ConnectOptions {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

impl ConnectOptions {
    /// The devices this connection forwards, as the session engine reads
    /// them: a shell's [`crate::hid_devices::ForwardSession::start`] takes
    /// this, so it never waits for a device the engine will not ask for.
    #[must_use]
    pub fn forwarded_choice(&self) -> crate::hid_devices::ForwardChoice {
        forwarded_choice(self)
    }

    #[must_use]
    pub fn credential_free_clone(&self) -> Self {
        Self {
            host: self.host.clone(),
            port: self.port,
            use_tls: self.use_tls,
            username: String::new(),
            password: String::new(),
            timeout: self.timeout,
            tls: self.tls.clone(),
            profile: self.profile.clone(),
            monitors: self.monitors.clone(),
            displays_mode: self.displays_mode.clone(),
            multi_monitor_topology: self.multi_monitor_topology.clone(),
            replace_incompatible_desktop: self.replace_incompatible_desktop,
            timezone: self.timezone.clone(),
            cursor_preference: self.cursor_preference,
            clipboard_enabled: self.clipboard_enabled,
            microphone_enabled: self.microphone_enabled,
            tablet_input_enabled: self.tablet_input_enabled,
            tablet_mode_requested: self.tablet_mode_requested,
            usb_forward: self.usb_forward.clone(),
            telemetry: Arc::clone(&self.telemetry),
            exact_still_image: self.exact_still_image,
            keep_desk_private: self.keep_desk_private,
            canvas: self.canvas.clone(),
            display_refresh: self.display_refresh.clone(),
            services: Arc::clone(&self.services),
            account_switch: self.account_switch,
            broker_route: self.broker_route.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConnectSmokeResult {
    pub uri: String,
    pub server_hello: Option<ServerHelloMsg>,
    pub fsm_state: &'static str,
}

#[derive(Debug)]
pub enum SessionEvent {
    CertificateUntrusted(CertInfo),
    /// A host this Deck pinned presented this certificate instead: the
    /// session never started and no credentials were sent.
    CertificateChanged(CertInfo),
    AuthRequired(AuthRequest),
    /// A change of account: the host's offer, then its progress
    /// ([`crate::account_switch::AccountSwitchPrompt`]).
    AccountSwitch(crate::account_switch::AccountSwitchNews),
    Authenticated(SessionAuthentication),
    /// The layout the host serves compared with the one this Deck asked
    /// for in this attachment (`arcen_protocol::served_layout`). Sent just
    /// before [`Self::ServerHello`].
    ServedLayout(arcen_protocol::served_layout::ServedLayoutReport),
    ServerHello(ServerHelloMsg),
    Json(Value),
    /// A host cursor image record (`FrameType::CursorUpdate`) from the
    /// input/cursor lane, in lane order.
    CursorUpdate(Vec<u8>),
    /// A host pointer position record (`FrameType::CursorPosition`) from
    /// the input/cursor lane, in lane order.
    CursorPosition(Vec<u8>),
    /// The input/cursor lane was reopened: the host's cursor images start
    /// again from an empty cache.
    CursorLaneReset,
    MicrophoneActive(bool),
    MediaReady,
    /// A connection that asked for the canvas (ADR 0028): every
    /// [`crate::canvas::ACK_INTERVAL`], so the media worker acknowledges and
    /// asks for resets without waiting for the next record.
    CanvasTick,
    PresentationRecoveryRequested,
    ConnectionStatusHint(Option<String>),
    /// This Deck did not send a device the session ticked (the host's own
    /// answers arrive as [`Self::Json`] `usb_device_result`).
    UsbDevice(crate::session_devices::UsbDeviceNews),
    Ended(SessionEnd),
}

struct UpstreamMicrophone {
    capture: Box<dyn crate::microphone::MicrophoneStream>,
    receiver: crate::runtime::MicrophoneQueue,
    cancel: Arc<AtomicBool>,
    cancel_slot: CaptureCancelSlot,
    lifecycle: Arc<AtomicBool>,
    encoder: Option<arcen_media::audio::OpusEncoder>,
    codec: arcen_protocol::AudioCodec,
    generation: u32,
    opus: [u8; arcen_media::audio::MAX_OPUS_PACKET_BYTES],
    pcm: [u8; arcen_protocol::MICROPHONE_PCM_BYTES],
    session_log_id: CorrelationId,
    stats: arcen_media::audio::MicrophoneStatsTracker,
    started_at: std::time::Instant,
    armed: bool,
}

enum MicrophoneStartFailure {
    Channel(MicrophoneStreamReason, &'static str),
    Protocol(&'static str),
}

impl UpstreamMicrophone {
    fn start(
        config: MicrophoneStreamConfigMsg,
        services: &dyn crate::DeckServices,
        cancel: Arc<AtomicBool>,
        cancel_slot: CaptureCancelSlot,
        lifecycle: Arc<AtomicBool>,
        session_log_id: CorrelationId,
    ) -> Result<Self, MicrophoneStartFailure> {
        if !config.is_valid_v1() {
            return Err(MicrophoneStartFailure::Protocol(
                "host selected an invalid microphone configuration",
            ));
        }
        let encoder = match config.codec {
            arcen_protocol::AudioCodec::Opus => {
                let bitrate = match config.bitrate {
                    AudioBitrateTierMsg::Kbps32 => arcen_media::audio::AudioBitrateTier::Kbps32,
                    AudioBitrateTierMsg::Kbps64 => arcen_media::audio::AudioBitrateTier::Kbps64,
                    AudioBitrateTierMsg::Kbps128 => arcen_media::audio::AudioBitrateTier::Kbps128,
                    AudioBitrateTierMsg::Kbps256 => arcen_media::audio::AudioBitrateTier::Kbps256,
                    AudioBitrateTierMsg::Kbps510 => arcen_media::audio::AudioBitrateTier::Kbps510,
                    AudioBitrateTierMsg::Off => {
                        return Err(MicrophoneStartFailure::Protocol(
                            "host disabled microphone bitrate",
                        ));
                    }
                };
                Some(
                    arcen_media::audio::OpusEncoder::new_for_spec(
                        arcen_media::audio::AudioFrameSpec::MICROPHONE_V1,
                        bitrate,
                    )
                    .map_err(|_| {
                        MicrophoneStartFailure::Channel(
                            MicrophoneStreamReason::CaptureFailure,
                            "initialize microphone Opus encoder",
                        )
                    })?,
                )
            }
            arcen_protocol::AudioCodec::Pcm => None,
        };
        let session_closed = Arc::clone(
            &cancel_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .session_closed,
        );
        let receiver = crate::runtime::MicrophoneQueue::new();
        let capture = services
            .start_microphone(
                Arc::new(receiver.clone()),
                crate::microphone::MicrophoneCancel {
                    stop: Arc::clone(&cancel),
                    session_closed,
                },
            )
            .map_err(|error| {
                let reason = if error == crate::microphone::MicrophoneCaptureError::PermissionDenied
                {
                    MicrophoneStreamReason::PermissionDenied
                } else {
                    MicrophoneStreamReason::CaptureFailure
                };
                MicrophoneStartFailure::Channel(reason, "start AVAudioEngine")
            })?;
        Ok(Self {
            capture,
            receiver,
            cancel,
            cancel_slot,
            lifecycle,
            encoder,
            codec: config.codec,
            generation: config.generation,
            opus: [0; arcen_media::audio::MAX_OPUS_PACKET_BYTES],
            pcm: [0; arcen_protocol::MICROPHONE_PCM_BYTES],
            session_log_id,
            stats: arcen_media::audio::MicrophoneStatsTracker::default(),
            started_at: std::time::Instant::now(),
            armed: true,
        })
    }

    fn encode(
        &mut self,
        captured: &crate::microphone::CapturedMicrophoneFrame,
    ) -> Result<Zeroizing<Vec<u8>>, &'static str> {
        let result = (|| {
            let payload = match self.codec {
                arcen_protocol::AudioCodec::Opus => {
                    let length = self
                        .encoder
                        .as_mut()
                        .ok_or("microphone encoder missing")?
                        .encode(&captured.samples, &mut self.opus)
                        .map_err(|_| "microphone Opus encode failed")?;
                    &self.opus[..length]
                }
                arcen_protocol::AudioCodec::Pcm => {
                    for (target, sample) in self.pcm.chunks_exact_mut(2).zip(&captured.samples) {
                        target.copy_from_slice(&sample.to_le_bytes());
                    }
                    &self.pcm[..]
                }
            };
            let header = encode_microphone_header(MicrophoneHeader {
                codec: self.codec,
                sequence: captured.sequence,
                timestamp_ms: captured.timestamp_ms,
                generation: self.generation,
            })
            .map_err(|_| "microphone header encode failed")?;
            let mut frame = Zeroizing::new(Vec::with_capacity(header.len() + payload.len()));
            frame.extend_from_slice(&header);
            frame.extend_from_slice(payload);
            Ok(frame)
        })();
        self.opus.zeroize();
        self.pcm.zeroize();
        if let Ok(frame) = &result {
            self.stats.record_encoded(frame.len());
        } else {
            self.stats.record_decoder_error();
        }
        result
    }

    fn collect_capture_stats(&mut self) {
        let (captured, dropped) = self.receiver.take_capture_counters();
        self.stats
            .record_captured_frames(captured, arcen_protocol::MICROPHONE_PCM_BYTES);
        self.stats.record_capture_queue_drop(dropped);
    }

    fn record_sent(&mut self, bytes: usize) {
        self.stats.record_sent(bytes);
    }

    fn record_transport_timeout(&mut self) {
        self.stats.record_transport_timeout();
    }

    fn log_stats(&mut self, final_snapshot: bool, stop_reason: &'static str) {
        self.collect_capture_stats();
        let stats = if final_snapshot {
            self.stats.total()
        } else {
            self.stats.take_interval()
        };
        tracing::info!(
            target: crate::log_target::AUDIO,
            event = if final_snapshot { "mic_deck_teardown_summary" } else { "mic_deck_stats" },
            sid = %self.session_log_id,
            codec = ?self.codec,
            generation = self.generation,
            sample_rate_hz = 48_000u32,
            channels = 1u8,
            frame_duration_ms = 20u16,
            final_snapshot,
            duration_ms = self.started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            stop_reason,
            captured_frames = stats.captured_frames,
            captured_bytes = stats.captured_bytes,
            encoded_frames = stats.encoded_frames,
            encoded_bytes = stats.encoded_bytes,
            sent_frames = stats.sent_frames,
            sent_bytes = stats.sent_bytes,
            capture_queue_drop_oldest = stats.capture_queue_drops,
            transport_backpressure_drops = stats.transport_backpressure_drops,
            transport_timeouts = stats.transport_timeouts,
            "Deck microphone statistics"
        );
    }

    fn stop(mut self, stop_reason: &'static str) {
        self.capture.stop();
        tracing::info!(
            target: crate::log_target::AUDIO,
            event = "mic_deck_capture_stopped",
            sid = %self.session_log_id,
            generation = self.generation,
            stop_reason,
            "Deck microphone capture stopped"
        );
        self.log_stats(true, stop_reason);
        self.lifecycle.store(false, Ordering::Release);
        self.armed = false;
    }
}

impl Drop for UpstreamMicrophone {
    fn drop(&mut self) {
        clear_capture_cancel(&self.cancel_slot, &self.cancel);
        self.lifecycle.store(false, Ordering::Release);
        self.opus.zeroize();
        self.pcm.zeroize();
        if self.armed {
            self.cancel.store(true, Ordering::Release);
            abort_on_microphone_cleanup_timeout();
        }
    }
}

struct PendingMicrophoneStart {
    cancel: Arc<AtomicBool>,
    cancel_slot: CaptureCancelSlot,
    lifecycle: Arc<AtomicBool>,
    codec: arcen_protocol::AudioCodec,
    generation: u32,
    session_log_id: CorrelationId,
    started_at: std::time::Instant,
    task: Option<tokio::task::JoinHandle<Result<UpstreamMicrophone, MicrophoneStartFailure>>>,
    armed: bool,
}

impl PendingMicrophoneStart {
    fn spawn(
        config: MicrophoneStreamConfigMsg,
        services: Arc<dyn crate::DeckServices>,
        cancel_slot: CaptureCancelSlot,
        lifecycle: Arc<AtomicBool>,
        session_log_id: CorrelationId,
    ) -> Option<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut state = cancel_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.session_closed.load(Ordering::Acquire) {
            cancel.store(true, Ordering::Release);
            return None;
        }
        state.generation = Some(Arc::clone(&cancel));
        lifecycle.store(true, Ordering::Release);
        drop(state);
        let task_cancel = Arc::clone(&cancel);
        let task_cancel_slot = Arc::clone(&cancel_slot);
        let task_lifecycle = Arc::clone(&lifecycle);
        let task_session_log_id = session_log_id.clone();
        let codec = config.codec;
        let generation = config.generation;
        tracing::info!(
            target: crate::log_target::AUDIO,
            event = "mic_deck_capture_start",
            sid = %session_log_id,
            codec = ?config.codec,
            generation,
            sample_rate_hz = 48_000u32,
            channels = 1u8,
            frame_duration_ms = 20u16,
            "Deck microphone capture starting"
        );
        // The Pier bans this call because a timeout there dropped the join
        // handle and left a native operation unsupervised. That cannot happen
        // here: the handle is kept on the struct and the worker watches
        // `cancel`, so nothing is abandoned.
        #[allow(clippy::disallowed_methods)]
        let task = tokio::task::spawn_blocking(move || {
            UpstreamMicrophone::start(
                config,
                services.as_ref(),
                task_cancel,
                task_cancel_slot,
                task_lifecycle,
                task_session_log_id,
            )
        });
        Some(Self {
            cancel,
            cancel_slot,
            lifecycle,
            codec,
            generation,
            session_log_id,
            started_at: std::time::Instant::now(),
            task: Some(task),
            armed: true,
        })
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    fn log_terminal_summary(&self, stop_reason: &'static str) {
        tracing::info!(
            target: crate::log_target::AUDIO,
            event = "mic_deck_capture_stopped",
            sid = %self.session_log_id,
            generation = self.generation,
            stop_reason,
            "Deck microphone capture startup stopped"
        );
        tracing::info!(
            target: crate::log_target::AUDIO,
            event = "mic_deck_teardown_summary",
            sid = %self.session_log_id,
            codec = ?self.codec,
            generation = self.generation,
            sample_rate_hz = 48_000u32,
            channels = 1u8,
            frame_duration_ms = 20u16,
            final_snapshot = true,
            duration_ms = self
                .started_at
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
            stop_reason,
            captured_frames = 0u64,
            captured_bytes = 0u64,
            encoded_frames = 0u64,
            encoded_bytes = 0u64,
            sent_frames = 0u64,
            sent_bytes = 0u64,
            capture_queue_drop_oldest = 0u64,
            transport_backpressure_drops = 0u64,
            transport_timeouts = 0u64,
            "Deck microphone startup statistics"
        );
    }

    async fn cancel_and_join(
        mut self,
        deadline: Option<tokio::time::Instant>,
        stop_reason: &'static str,
    ) {
        self.cancel();
        if let Some(mut task) = self.task.take() {
            let result = if let Some(deadline) = deadline {
                match tokio::time::timeout_at(deadline, &mut task).await {
                    Ok(result) => result,
                    Err(_) => abort_on_microphone_cleanup_timeout(),
                }
            } else {
                task.await
            };
            match result {
                Ok(Ok(runtime)) => {
                    stop_microphone_runtime(runtime, deadline, stop_reason).await;
                }
                Ok(Err(_)) | Err(_) => self.log_terminal_summary(stop_reason),
            }
        } else {
            self.log_terminal_summary(stop_reason);
        }
        self.armed = false;
        clear_capture_cancel(&self.cancel_slot, &self.cancel);
        self.lifecycle.store(false, Ordering::Release);
    }

    async fn join(&mut self) -> Result<UpstreamMicrophone, MicrophoneStartFailure> {
        let result = match self.task.as_mut() {
            Some(task) => task.await.unwrap_or(Err(MicrophoneStartFailure::Channel(
                MicrophoneStreamReason::CaptureFailure,
                "microphone startup task failed",
            ))),
            None => Err(MicrophoneStartFailure::Channel(
                MicrophoneStreamReason::CaptureFailure,
                "microphone startup task ownership was lost",
            )),
        };
        self.task.take();
        self.armed = false;
        if result.is_err() {
            clear_capture_cancel(&self.cancel_slot, &self.cancel);
            self.lifecycle.store(false, Ordering::Release);
        }
        result
    }
}

impl Drop for PendingMicrophoneStart {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.cancel.store(true, Ordering::Release);
        clear_capture_cancel(&self.cancel_slot, &self.cancel);
        self.lifecycle.store(false, Ordering::Release);
        abort_on_microphone_cleanup_timeout();
    }
}

fn clear_capture_cancel(slot: &CaptureCancelSlot, cancel: &Arc<AtomicBool>) {
    let mut current = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if current
        .generation
        .as_ref()
        .is_some_and(|registered| Arc::ptr_eq(registered, cancel))
    {
        current.generation = None;
    }
}

fn activate_microphone_if_open<T>(
    capture: &CaptureCancelSlot,
    active: &mut Option<T>,
    runtime: T,
    on_active: impl FnOnce(),
) -> Result<(), T> {
    let state = capture
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.session_closed.load(Ordering::Acquire) {
        return Err(runtime);
    }
    *active = Some(runtime);
    on_active();
    drop(state);
    Ok(())
}

/// Why a `microphone_stream_result` ends the microphone this Deck holds: a
/// disabled one is the Pier stopping it while the session goes on (every
/// Pier says a mid-session stop that way); an enabled one replaces it.
const fn microphone_result_stop_reason(enabled: bool) -> &'static str {
    if enabled {
        "renegotiated"
    } else {
        "host_stopped"
    }
}

/// Whether a Pier's `microphone_stream_stop` stops this Deck's microphone:
/// a valid stop for the generation capturing or starting. Piers now say a
/// mid-session stop with a disabled `microphone_stream_result`; older Linux
/// Piers sent this instead, and any other stop is ignored.
fn host_microphone_stop_applies(
    stop: &MicrophoneStreamStopMsg,
    capturing: Option<u32>,
    starting: Option<u32>,
) -> bool {
    stop.is_valid_for(capturing) || stop.is_valid_for(starting)
}

fn microphone_stop_message(
    generation: u32,
    reason: MicrophoneStreamReason,
) -> Result<Message, serde_json::Error> {
    Ok(Message::Text(serde_json::to_string(
        &MicrophoneStreamStopMsg::new(generation, reason),
    )?))
}

async fn next_microphone_frame(
    microphone: &mut Option<UpstreamMicrophone>,
) -> Result<
    Option<crate::microphone::CapturedMicrophoneFrame>,
    crate::microphone::MicrophoneCaptureError,
> {
    match microphone {
        Some(microphone) => microphone.receiver.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_microphone_start(
    pending: &mut Option<PendingMicrophoneStart>,
) -> Option<Result<UpstreamMicrophone, MicrophoneStartFailure>> {
    match pending {
        Some(pending) => Some(pending.join().await),
        None => std::future::pending().await,
    }
}

async fn wait_for_session_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        }
        None => std::future::pending().await,
    }
}

async fn stop_microphone_capture(
    microphone: &mut Option<UpstreamMicrophone>,
    pending: &mut Option<PendingMicrophoneStart>,
    deadline: Option<tokio::time::Instant>,
    stop_reason: &'static str,
) {
    if let Some(runtime) = microphone.take() {
        stop_microphone_runtime(runtime, deadline, stop_reason).await;
    }
    if let Some(startup) = pending.take() {
        startup.cancel_and_join(deadline, stop_reason).await;
    }
}

async fn stop_microphone_runtime(
    runtime: UpstreamMicrophone,
    deadline: Option<tokio::time::Instant>,
    stop_reason: &'static str,
) {
    // `&mut task` below, so the deadline borrows the handle rather than
    // consuming it, and an overrun escalates to a deliberate abort instead of
    // leaving the native stop running unwatched.
    #[allow(clippy::disallowed_methods)]
    let mut task = tokio::task::spawn_blocking(move || runtime.stop(stop_reason));
    if let Some(deadline) = deadline {
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            abort_on_microphone_cleanup_timeout();
        }
    } else {
        let _ = task.await;
    }
}

async fn send_bounded<S>(
    ws: &mut S,
    message: Message,
    cancellation: &SessionCancellation,
    close_receiver: &mut watch::Receiver<bool>,
) -> Result<(), ConnectSmokeError>
where
    S: Sink<Message> + Unpin,
    S::Error: Into<tokio_tungstenite::tungstenite::Error>,
{
    if cancellation.is_closed() {
        return Err(ConnectSmokeError::SessionClosed);
    }
    tokio::select! {
        biased;
        () = cancellation.cancelled(close_receiver) => Err(ConnectSmokeError::SessionClosed),
        result = timeout(OUTBOUND_WRITE_TIMEOUT, ws.send(message)) => {
            result
                .map_err(|_| ConnectSmokeError::Timeout)?
                .map_err(|error| ConnectSmokeError::WebSocket(error.into()))
        }
    }
}

/// Queues one HID or USB record without suspending session control. The
/// attachment has one finite overflow stage; its oldest record keeps its
/// place ahead of subsequent records when the lane worker drains.
const BULK_PENDING_LIMIT: usize = crate::runtime::lanes::BULK_CHANNEL;
const BULK_TERMINAL_LIMIT: usize =
    BULK_PENDING_LIMIT + arcen_usb_bridge::MAX_HID_FORWARD_DEVICES as usize;

#[derive(Default)]
struct BulkPending {
    messages: VecDeque<Message>,
    terminal_overflow: bool,
}

impl std::ops::Deref for BulkPending {
    type Target = VecDeque<Message>;

    fn deref(&self) -> &Self::Target {
        &self.messages
    }
}

impl std::ops::DerefMut for BulkPending {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.messages
    }
}

fn queue_usb_terminal(pending: &mut BulkPending, message: Message) {
    if pending.len() >= BULK_TERMINAL_LIMIT {
        pending.terminal_overflow = true;
        tracing::warn!(
            target: crate::log_target::USB,
            queued = pending.len(),
            "USB terminal backlog exhausted; optional bulk lane must stop"
        );
        return;
    }
    pending.push_back(message);
}

fn drain_bulk_once(
    bulk: &mpsc::Sender<Message>,
    pending: &mut VecDeque<Message>,
) -> Result<(), ConnectSmokeError> {
    if let Some(message) = pending.pop_front() {
        match bulk.try_send(message) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(message)) => pending.push_front(message),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(ConnectSmokeError::Timeout),
        }
    }
    Ok(())
}

#[derive(Default)]
struct UsbShutdownJobs {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    deferred: Vec<Box<dyn crate::runtime::usb::UsbTabletResponder>>,
    saturated: bool,
}

impl UsbShutdownJobs {
    fn schedule(&mut self, responder: Box<dyn crate::runtime::usb::UsbTabletResponder>) {
        self.tasks.retain(|task| !task.is_finished());
        if self.tasks.len() >= usize::from(arcen_usb_bridge::MAX_HID_FORWARD_DEVICES) {
            self.deferred.push(responder);
            self.saturated = true;
            return;
        }
        self.tasks.push(tokio::spawn(async move {
            responder.shutdown().await;
        }));
    }

    async fn finish(self, deadline: tokio::time::Instant) {
        let mut tasks = self.tasks;
        for responder in self.deferred {
            tasks.push(tokio::spawn(async move {
                responder.shutdown().await;
            }));
        }
        for mut task in tasks {
            match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(
                    target: crate::log_target::USB,
                    %error,
                    "USB responder cleanup task failed"
                ),
                Err(_) => {
                    task.abort();
                    tracing::warn!(
                        target: crate::log_target::USB,
                        "USB responder cleanup exceeded the session deadline; task cancelled"
                    );
                }
            }
        }
    }
}

fn disable_optional_bulk(
    workers: &crate::runtime::lanes::DeckLaneWorkers,
    disabled: &mut bool,
    pending: &mut BulkPending,
    clipboard: &ClipboardSession,
    captures: &mut crate::runtime::usb::UsbCaptures,
    capture: &mut Option<PendingUsbCapture>,
    devices: &mut crate::runtime::usb::UsbDevices,
    shutdown: &mut UsbShutdownJobs,
    cancellation: &SessionCancellation,
    peer_events: &PeerEventSender,
) -> Result<(), ConnectSmokeError> {
    if *disabled {
        return Ok(());
    }
    if devices.hello_device().is_some() {
        return Err(ConnectSmokeError::TransportUnavailable(
            "the mandatory Hard USB tablet cannot continue without its bulk lane".to_owned(),
        ));
    }
    *disabled = true;
    cancellation.bulk_disabled.store(true, Ordering::Release);
    workers.disable_bulk();
    pending.clear();
    pending.terminal_overflow = false;
    clipboard.clear();
    captures.clear();
    *capture = None;
    for responder in devices.take_all() {
        shutdown.schedule(responder);
    }
    peer_events.send_latest(SessionEvent::ConnectionStatusHint(Some(
        "Clipboard and USB are off for this session: their bulk stream is unavailable".to_owned(),
    )));
    Ok(())
}

fn stop_optional_usb(
    handle: u16,
    reason: &str,
    devices: &mut crate::runtime::usb::UsbDevices,
    pending: &mut BulkPending,
    jobs: &mut UsbShutdownJobs,
) -> Result<(), ConnectSmokeError> {
    if handle == arcen_protocol::messages::HELLO_USB_DEVICE {
        return Err(ConnectSmokeError::TransportUnavailable(format!(
            "physical Hard USB device stopped: {reason}"
        )));
    }
    if let Some((record, responder)) = devices.detach(handle, reason) {
        tracing::warn!(
            target: crate::log_target::USB,
            handle,
            %reason,
            "optional USB device stopped; the session continues"
        );
        jobs.schedule(responder);
        if let Some(message) = record.as_ref().and_then(usb_record) {
            queue_usb_terminal(pending, message);
        }
    }
    Ok(())
}

fn send_usb_completion(
    bulk: &mpsc::Sender<Message>,
    pending: &mut BulkPending,
    completion: Vec<u8>,
    handle: Option<u16>,
    devices: &mut crate::runtime::usb::UsbDevices,
    jobs: &mut UsbShutdownJobs,
    cancellation: &SessionCancellation,
) -> Result<(), ConnectSmokeError> {
    if let Err(error) = drain_bulk_once(bulk, pending) {
        if matches!(error, ConnectSmokeError::Timeout) {
            if let Some(handle) = handle {
                stop_optional_usb(handle, "bulk lane unavailable", devices, pending, jobs)?;
            } else {
                queue_usb_terminal(pending, Message::Binary(completion));
            }
            return Ok(());
        }
        return Err(error);
    }
    if pending.len() >= BULK_PENDING_LIMIT {
        if let Some(handle) = handle {
            stop_optional_usb(handle, "bulk lane saturated", devices, pending, jobs)?;
        } else {
            queue_usb_terminal(pending, Message::Binary(completion));
        }
        return Ok(());
    }
    let disconnected_reply = handle.is_none().then(|| completion.clone());
    match send_bulk(bulk, pending, Message::Binary(completion), cancellation) {
        Err(ConnectSmokeError::Timeout) => {
            if let Some(handle) = handle {
                stop_optional_usb(handle, "bulk lane unavailable", devices, pending, jobs)?;
            } else if let Some(frame) = disconnected_reply {
                queue_usb_terminal(pending, Message::Binary(frame));
            }
            Ok(())
        }
        result => result,
    }
}

fn send_bulk(
    bulk: &mpsc::Sender<Message>,
    pending: &mut VecDeque<Message>,
    message: Message,
    cancellation: &SessionCancellation,
) -> Result<(), ConnectSmokeError> {
    if cancellation.is_closed() {
        return Err(ConnectSmokeError::SessionClosed);
    }
    drain_bulk_once(bulk, pending)?;
    let message = if pending.is_empty() {
        match bulk.try_send(message) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Full(message)) => message,
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(ConnectSmokeError::Timeout),
        }
    } else {
        message
    };
    if pending.len() >= BULK_PENDING_LIMIT {
        return Err(ConnectSmokeError::Timeout);
    }
    pending.push_back(message);
    Ok(())
}

fn send_general_bulk(
    message: Message,
    workers: &crate::runtime::lanes::DeckLaneWorkers,
    pending: &mut BulkPending,
    disabled: &mut bool,
    clipboard: &ClipboardSession,
    captures: &mut crate::runtime::usb::UsbCaptures,
    capture: &mut Option<PendingUsbCapture>,
    devices: &mut crate::runtime::usb::UsbDevices,
    shutdown: &mut UsbShutdownJobs,
    cancellation: &SessionCancellation,
    peer_events: &PeerEventSender,
) -> Result<(), ConnectSmokeError> {
    if *disabled {
        tracing::warn!(
            target: crate::log_target::TRANSPORT,
            "bulk command refused after its lane was disabled"
        );
        return Ok(());
    }
    match send_bulk(&workers.bulk_out, pending, message, cancellation) {
        Ok(()) => Ok(()),
        Err(ConnectSmokeError::Timeout) => disable_optional_bulk(
            workers,
            disabled,
            pending,
            clipboard,
            captures,
            capture,
            devices,
            shutdown,
            cancellation,
            peer_events,
        ),
        Err(error) => Err(error),
    }
}

fn discard_disabled_bulk(bulk: &mut mpsc::Receiver<Message>) -> usize {
    let mut discarded = 0;
    while bulk.try_recv().is_ok() {
        discarded += 1;
    }
    discarded
}

/// The next host message for the session loop: from the control lane, or
/// forwarded from the bulk lane, tagged with the lane it arrived on.
async fn next_session_message(
    ws: &mut DirectSessionSocket,
    bulk: &mut mpsc::Receiver<Message>,
    allow_bulk: bool,
) -> (
    arcen_protocol::lanes::LaneRole,
    Option<Result<Message, WebSocketError>>,
) {
    tokio::select! {
        biased;
        message = ws.next() => (arcen_protocol::lanes::LaneRole::Control, message),
        Some(message) = bulk.recv(), if allow_bulk => (arcen_protocol::lanes::LaneRole::BulkAux, Some(Ok(message))),
    }
}

/// How a lane worker's end is reported: a peer on another transport layout
/// gets the shared "update both" message; anything else is a lost
/// transport, which the reconnect policy may resume.
fn lane_terminal_error(terminal: Option<arcen_transport::quic::LaneTerminal>) -> ConnectSmokeError {
    match terminal {
        Some(arcen_transport::quic::LaneTerminal::ConnectionLost(Some(mismatch))) => {
            ConnectSmokeError::TransportUnavailable(mismatch.message())
        }
        _ => ConnectSmokeError::UnexpectedEof,
    }
}

fn session_lane_end(
    terminal: Option<arcen_transport::quic::LaneTerminal>,
    input: &crate::runtime::lanes::InputAttachment,
) -> Result<SessionEnd, ConnectSmokeError> {
    let connection_lost = matches!(
        terminal.as_ref(),
        Some(
            arcen_transport::quic::LaneTerminal::ConnectionLost(_)
                | arcen_transport::quic::LaneTerminal::Ended(
                    arcen_transport::lanes::LaneEndReason::ConnectionEnded(_)
                )
        )
    );
    let error = lane_terminal_error(terminal);
    if !connection_lost && let Some(notice) = input.failure_notice() {
        let mut end = classify_disconnect(&error);
        end.message = notice.to_owned();
        return Ok(end);
    }
    Err(error)
}

async fn send_setup_message<S>(
    ws: &mut S,
    message: Message,
    cancellation: Option<&SessionCancellation>,
    close_receiver: Option<&mut watch::Receiver<bool>>,
) -> Result<(), ConnectSmokeError>
where
    S: Sink<Message> + Unpin,
    S::Error: Into<tokio_tungstenite::tungstenite::Error>,
{
    match (cancellation, close_receiver) {
        (Some(cancellation), Some(close_receiver)) => {
            send_bounded(ws, message, cancellation, close_receiver).await
        }
        (None, None) => ws
            .send(message)
            .await
            .map_err(|error| ConnectSmokeError::WebSocket(error.into())),
        _ => Err(ConnectSmokeError::SessionClosed),
    }
}

/// [`send_setup_message`] for a frame that carries a secret.
async fn send_secret_setup(
    ws: &mut impl crate::runtime::lanes::SecretSink,
    text: Zeroizing<String>,
    cancellation: Option<&SessionCancellation>,
    close_receiver: Option<&mut watch::Receiver<bool>>,
) -> Result<(), ConnectSmokeError> {
    let send = ws.send_secret(text);
    match (cancellation, close_receiver) {
        (Some(cancellation), Some(close_receiver)) => tokio::select! {
            biased;
            () = cancellation.cancelled(close_receiver) => Err(ConnectSmokeError::SessionClosed),
            result = timeout(OUTBOUND_WRITE_TIMEOUT, send) => result
                .map_err(|_| ConnectSmokeError::Timeout)?
                .map_err(ConnectSmokeError::WebSocket),
        },
        (None, None) => send.await.map_err(ConnectSmokeError::WebSocket),
        _ => Err(ConnectSmokeError::SessionClosed),
    }
}

async fn close_bounded<S>(ws: &mut S, deadline: tokio::time::Instant)
where
    S: Sink<Message> + Unpin,
{
    if tokio::time::Instant::now() < deadline {
        let _ = tokio::time::timeout_at(deadline, SinkExt::close(ws)).await;
    }
}

#[derive(Debug, Clone)]
pub enum SessionCommand {
    SubmitAuth(AuthSubmission),
    /// The user's answer to the host's offer to sign another account out.
    AccountSwitch(arcen_protocol::messages::AccountSwitchChoiceMsg),
    AcceptAuthentication,
    DeclineDisclaimer,
    Json(Value),
    Binary(Vec<u8>),
    HardUsbPen(arcen_input::PenEvent),
    /// Moves a device to the host, or gives one back, during the session
    /// (a Pier that speaks the per-device records; otherwise ignored).
    UsbDevice(UsbDeviceCommand),
    Close,
}

/// A device's move during a session (ADR 0030).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbDeviceCommand {
    /// Capture the ticked device and attach it on the host, because of
    /// `reason` (for the Pier's log).
    Use {
        tick: crate::hid_devices::ForwardTick,
        reason: String,
    },
    /// Give the device with these ids (and serial number, when given) back
    /// to this computer.
    GiveBack {
        vendor_id: u16,
        product_id: u16,
        serial: Option<String>,
        reason: String,
    },
}

#[derive(Clone)]
pub struct SessionCommandSender {
    sender: mpsc::UnboundedSender<SessionCommand>,
    /// Input messages bypass the session loop and go straight to the
    /// input/cursor lane's worker (ADR 0014).
    input: Option<Arc<crate::runtime::lanes::InputAttachment>>,
    cancellation: Arc<SessionCancellation>,
}

impl SessionCommandSender {
    pub fn send(
        &self,
        command: SessionCommand,
    ) -> Result<(), mpsc::error::SendError<SessionCommand>> {
        if matches!(command, SessionCommand::Close) {
            self.cancellation.close();
        }
        if self.cancellation.bulk_disabled.load(Ordering::Acquire)
            && match &command {
                SessionCommand::Json(value) => {
                    arcen_protocol::lanes::lane_for_message_type(
                        msg_type(value).unwrap_or_default(),
                    ) == arcen_protocol::lanes::LaneRole::BulkAux
                }
                SessionCommand::Binary(bytes) => {
                    arcen_protocol::lanes::lane_for_binary_message(bytes)
                        == Some(arcen_protocol::lanes::LaneRole::BulkAux)
                }
                _ => false,
            }
        {
            return Err(mpsc::error::SendError(command));
        }
        if let (Some(input), SessionCommand::Json(value)) = (self.input.as_ref(), &command)
            && arcen_protocol::lanes::lane_for_message_type(msg_type(value).unwrap_or_default())
                == arcen_protocol::lanes::LaneRole::InputCursor
        {
            let SessionCommand::Json(value) = command else {
                unreachable!("matched a JSON command above")
            };
            if self.cancellation.is_closed() {
                return Err(mpsc::error::SendError(SessionCommand::Json(value)));
            }
            return input
                .offer(value)
                .map_err(|value| mpsc::error::SendError(SessionCommand::Json(value)));
        }
        self.sender.send(command)
    }

    #[doc(hidden)]
    #[must_use]
    pub fn for_test(sender: mpsc::UnboundedSender<SessionCommand>) -> Self {
        let (cancellation, _) = SessionCancellation::new();
        Self {
            sender,
            input: None,
            cancellation,
        }
    }

    #[cfg(test)]
    fn session_closed(&self) -> bool {
        self.cancellation.is_closed()
    }

    #[must_use]
    pub fn microphone_lifecycle_active(&self) -> bool {
        self.cancellation
            .microphone_lifecycle
            .load(Ordering::Acquire)
    }

    #[doc(hidden)]
    pub fn set_microphone_lifecycle_for_test(&self, active: bool) {
        self.cancellation
            .microphone_lifecycle
            .store(active, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthenticationKind {
    InitialOptIn,
    Resume,
    Refresh,
}

pub struct SessionAuthentication {
    pub kind: AuthenticationKind,
    pub resume_grant: Option<String>,
    pub resume_window: Option<Duration>,
    pub resumed: bool,
    pub session_log_id: String,
}

impl fmt::Debug for SessionAuthentication {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionAuthentication")
            .field("kind", &self.kind)
            .field(
                "resume_grant",
                &self.resume_grant.as_ref().map(|_| "<redacted>"),
            )
            .field("resume_window", &self.resume_window)
            .field("resumed", &self.resumed)
            .field("session_log_id", &self.session_log_id)
            .finish()
    }
}

impl Drop for SessionAuthentication {
    fn drop(&mut self) {
        if let Some(grant) = &mut self.resume_grant {
            grant.zeroize();
        }
        self.session_log_id.zeroize();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransientTransportError {
    UnexpectedEof,
    ConnectionReset,
    TimedOut,
    ConnectionRefused,
    NetworkUnreachable,
    HostUnreachable,
    ConnectionAborted,
    BrokenPipe,
    NotConnected,
    TransientIo,
    /// The host ended a session that served its sign-in screen
    /// (`ServerHelloMsg::login_window`): someone signed in, and the desktop
    /// that replaces it is a new session. Expected, not a lost connection;
    /// transient so that every path that follows a lost transport follows it.
    SignInScreenClosed,
}

/// How a [`TransientTransportError::SignInScreenClosed`] end reads.
pub const SIGN_IN_SCREEN_CLOSED_TEXT: &str =
    "The host's sign-in screen closed when someone signed in.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalDisconnect {
    Manual,
    GracefulHostClose,
    Authentication,
    Protocol,
    TlsIdentity,
    Resume(Option<ResumeErrorCode>),
    Configuration,
    /// The host refused for its own state (busy, its seat or console held),
    /// not for the credentials.
    HostRefused(crate::sign_in::HostRefusal),
    /// A change of account stopped without a desktop.
    AccountSwitch(crate::account_switch::AccountSwitchStop),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectReason {
    Transient(TransientTransportError),
    Terminal(TerminalDisconnect),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEnd {
    pub reason: DisconnectReason,
    pub message: String,
    pub observed_at: Instant,
}

impl SessionEnd {
    #[must_use]
    pub fn transient(&self) -> bool {
        matches!(self.reason, DisconnectReason::Transient(_))
    }

    fn manual() -> Self {
        Self {
            reason: DisconnectReason::Terminal(TerminalDisconnect::Manual),
            message: "Disconnected".to_string(),
            observed_at: Instant::now(),
        }
    }

    /// A host close, keeping the reason the host gave. A host that refuses a
    /// session after sign-in says why in the close frame, and dropping it
    /// left the user with no idea what to fix.
    fn host_closed(frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame>) -> Self {
        let message = match frame.map(|frame| frame.reason.trim()) {
            Some(reason) if !reason.is_empty() => format!("Host closed the session: {reason}"),
            _ => "Host closed the session".to_string(),
        };
        Self {
            reason: DisconnectReason::Terminal(TerminalDisconnect::GracefulHostClose),
            message,
            observed_at: Instant::now(),
        }
    }
}

enum SessionAuth {
    Legacy,
    InitialOptIn { holder_nonce: String },
    Resume(ResumeAttempt),
}

impl fmt::Debug for SessionAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Legacy => formatter.write_str("Legacy"),
            Self::InitialOptIn { .. } => formatter.write_str("InitialOptIn(<redacted>)"),
            Self::Resume(attempt) => formatter.debug_tuple("Resume").field(attempt).finish(),
        }
    }
}

impl Drop for SessionAuth {
    fn drop(&mut self) {
        if let Self::InitialOptIn { holder_nonce } = self {
            holder_nonce.zeroize();
        }
    }
}

#[derive(Clone)]
pub struct AuthSubmission {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for AuthSubmission {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthSubmission")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

impl Drop for AuthSubmission {
    fn drop(&mut self) {
        self.clear_sensitive();
    }
}

impl AuthSubmission {
    fn clear_sensitive(&mut self) {
        self.password.zeroize();
    }
}

pub struct FullFrameRequestGate {
    min_interval: Duration,
    last_sent: Option<std::time::Instant>,
    pending: bool,
}

impl Default for FullFrameRequestGate {
    fn default() -> Self {
        Self {
            min_interval: FULL_FRAME_RETRY_INTERVAL,
            last_sent: None,
            pending: false,
        }
    }
}

impl FullFrameRequestGate {
    pub fn request(&mut self) {
        self.pending = true;
    }

    pub fn cancel_pending(&mut self) {
        self.pending = false;
    }

    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.pending
    }

    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        self.pending.then(|| {
            self.last_sent
                .map(|last| self.min_interval.saturating_sub(last.elapsed()))
                .unwrap_or_default()
        })
    }

    pub fn send_due(&mut self, commands: &SessionCommandSender) -> bool {
        if self.retry_after().is_none_or(|delay| !delay.is_zero()) {
            return false;
        }
        if commands
            .send(SessionCommand::Json(serde_json::json!({
                "type": "request_full_frame"
            })))
            .is_err()
        {
            self.pending = false;
            return false;
        }
        self.last_sent = Some(std::time::Instant::now());
        true
    }

    #[doc(hidden)]
    #[must_use]
    pub fn with_interval(min_interval: Duration) -> Self {
        Self {
            min_interval,
            ..Self::default()
        }
    }
}

pub struct SessionHandle {
    /// Every event of the session, in order; what the Pier drives is
    /// bounded ([`super::session_events`]).
    pub events: SessionEvents,
    pub event_sender: mpsc::UnboundedSender<SessionEvent>,
    pub media: IncomingMediaReceiver,
    pub commands: SessionCommandSender,
    pub clipboard: ClipboardSession,
}

/// Stable leading text of [`ConnectSmokeError::MultiMonitorUnsupported`]'s
/// rendered message.
///
/// The negotiation failure reaches the UI as an already-formatted string in
/// `SessionEnd::message`, so recognising it there means matching on text.
/// Pinning the prefix to one constant (asserted against the real rendered
/// message by `multi_monitor_unsupported_message_keeps_its_recognisable_prefix`)
/// keeps the UI's recovery offer from silently disappearing if the wording is
/// ever edited.
pub const MULTI_MONITOR_UNSUPPORTED_PREFIX: &str =
    arcen_protocol::messages::MULTI_MONITOR_UNSUPPORTED_PREFIX;

#[derive(Debug, Error)]
pub enum ConnectSmokeError {
    #[error("invalid WebSocket URL: {0}")]
    Url(#[from] url::ParseError),
    /// The session's message framing or the connection under it (QUIC
    /// lanes; the type is tungstenite's, the transport is not WebSocket).
    #[error("connection error: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("TLS trust configuration error: {0}")]
    Tls(#[from] TlsTrustError),
    #[error("TLS identity error: {0}")]
    TlsIdentity(String),
    /// Security mode High (the system's certificate authorities only) met a
    /// certificate no trusted authority issued: the plain-words refusal
    /// ([`crate::runtime::tls::high_security_untrusted_issuer`]).
    #[error("{0}")]
    UntrustedIssuer(String),
    #[error("untrusted server certificate")]
    CertificateUntrusted(CertInfo),
    /// A pinned host presented this certificate instead of the pinned one.
    #[error("{TOFU_PIN_MISMATCH_ERROR}")]
    CertificateChanged(CertInfo),
    #[error("connection timed out")]
    Timeout,
    #[error("{0}")]
    NetworkReachability(ReachabilityFailure),
    /// The host refused the sign-in, in the host's own words (they already
    /// say so; nothing is put in front of them).
    #[error("{}", sign_in_refusal_text(.0))]
    AuthFailed(String),
    /// The host refused for its own state, not the credentials: another
    /// session holds it, another remote desktop holds its seat, or its
    /// console refused. `message` is the host's words as the Deck shows
    /// them.
    #[error("{message}")]
    HostRefused {
        refusal: crate::sign_in::HostRefusal,
        message: String,
    },
    /// The host accepted the sign-in and then could not start the session.
    #[error("the host signed you in but could not start the session: {0}")]
    SessionSetupFailed(String),
    /// The host will not serve the video this Deck asked for. The password
    /// was not the problem; the reason is the host's.
    #[error("the host refused the requested video: {0}")]
    VideoRequestRefused(String),
    #[error("resume rejected: {message}")]
    ResumeRejected {
        message: String,
        error_code: Option<ResumeErrorCode>,
    },
    #[error("resume protocol error: {0}")]
    ResumeProtocol(&'static str),
    #[error("microphone stream error: {0}")]
    Microphone(&'static str),
    #[error(
        "Match My Layout could not be negotiated with this host: {0}. \
         Switch Displays to Primary Display Only in Settings and reconnect to use this host."
    )]
    MultiMonitorUnsupported(String),
    #[error("{}", DISCLAIMER_REQUIRED_TEXT)]
    DisclaimerRequired,
    #[error("host sent an invalid disclaimer: {0}")]
    InvalidDisclaimer(&'static str),
    #[error("{}", AUTH_DECLINED_TEXT)]
    AuthDeclined,
    #[error("unexpected first message type: {0}")]
    UnexpectedFirstMessage(String),
    #[error("expected text message, got binary/control frame")]
    NonTextMessage,
    #[error("host closed the connection during setup{0}")]
    ClosedByHost(String),
    /// A change of account stopped without a desktop; `detail` is what the
    /// host or the connection said, if anything.
    #[error("the change of account stopped ({}){}", .stop.reason_class(), detail_suffix(.detail))]
    AccountSwitch {
        stop: crate::account_switch::AccountSwitchStop,
        detail: String,
    },
    /// The host broke the change-of-account exchange.
    #[error("change-of-account protocol error: {0}")]
    AccountSwitchProtocol(crate::account_switch::AccountSwitchProtocolError),
    #[error("incoming control message is {size} bytes; limit is {limit} bytes")]
    ControlMessageTooLarge { size: usize, limit: usize },
    /// The Pier sent more session messages than this Deck had taken in
    /// ([`super::session_events::PEER_EVENT_LIMIT`] messages or
    /// [`super::session_events::PEER_EVENT_BYTE_LIMIT`] bytes waiting).
    #[error("the host sent more session messages than this Deck could take in ({limit} waiting)")]
    HostMessagesOverflow { limit: usize },
    #[error("clipboard protocol error: {0}")]
    Clipboard(&'static str),
    #[error("operating-system randomness is unavailable: {0}")]
    Randomness(String),
    #[error("connection ended without a WebSocket close frame")]
    UnexpectedEof,
    #[error("session was closed locally")]
    SessionClosed,
    #[error("{0}")]
    TransportUnavailable(String),
    #[error("{0}")]
    InputProtocolMismatch(#[from] arcen_protocol::messages::InputProtocolMismatch),
}

/// How [`ConnectSmokeError::AuthDeclined`] reads, in a session end's
/// message (`crate::sign_in` tells it from a host's refusal by it).
pub const AUTH_DECLINED_TEXT: &str = "authentication was declined";

/// How [`ConnectSmokeError::DisclaimerRequired`] reads.
pub const DISCLAIMER_REQUIRED_TEXT: &str = "host requires interactive disclaimer acceptance";

fn sign_in_refusal_text(message: &str) -> &str {
    if message.trim().is_empty() {
        "the host refused the sign-in"
    } else {
        message
    }
}

pub async fn connect_smoke(
    options: ConnectOptions,
) -> Result<ConnectSmokeResult, ConnectSmokeError> {
    let session_log_id = fresh_session_log_id()?;
    let identity = event_identity(&options);
    let telemetry = Arc::clone(&options.telemetry);
    let transport = crate::runtime::connector::resolve_transport(&options)
        .map_err(|message| ConnectSmokeError::TransportUnavailable(message.to_string()))?;
    emit_connect_attempt(&session_log_id, identity.clone(), transport.label());
    let span = tracing::info_span!(
        target: crate::log_target::SESSION,
        "deck_connection",
        sid = %session_log_id
    );
    let result = connect_smoke_correlated(options, session_log_id.clone())
        .instrument(span)
        .await;
    match &result {
        Ok(_) => {
            emit_auth_ok(&session_log_id, identity.clone(), "interactive");
            emit_connect_ok(&session_log_id, identity.clone(), None);
            emit_client_session_end(&session_log_id, identity, &telemetry, "smoke_complete");
        }
        Err(error) => {
            let mut fields = connect_fail_fields(error);
            let _ = fields.insert("stage", FieldValue::String("smoke".to_owned()));
            crate::logging::emit(
                LifecycleEventKind::ClientConnectFail,
                session_log_id,
                identity,
                fields,
                crate::log_target::TRANSPORT,
                "Deck smoke connection failed",
                None,
            );
        }
    }
    result
}

async fn connect_smoke_correlated(
    mut options: ConnectOptions,
    session_log_id: CorrelationId,
) -> Result<ConnectSmokeResult, ConnectSmokeError> {
    keep_session_decodable(&mut options);
    // The handshake check reads `auth_result` and cannot answer an offer.
    options.account_switch = crate::account_switch::AccountSwitchMode::Off;
    let (mut ws, uri, mut fsm) = open_websocket(&options, None, &session_log_id).await?;

    let first = recv_json(&mut ws, options.timeout).await?;
    match msg_type(&first).unwrap_or("<missing>") {
        AUTH_REQUEST => {
            let auth_request: AuthRequest = serde_json::from_value(first)?;
            validate_disclaimer(&auth_request)?;
            let auth_request = sign_in_challenge(auth_request);
            if auth_request.disclaimer.is_some() {
                return Err(ConnectSmokeError::DisclaimerRequired);
            }
            let submission = AuthSubmission {
                username: options.username.clone(),
                password: options.password.clone(),
            };
            send_auth(
                &mut ws,
                &options,
                &auth_request,
                submission,
                &session_log_id,
                &SessionAuth::Legacy,
                None,
                None,
            )
            .await?;
            options.password.zeroize();
            let auth_result = read_auth_answer(
                recv_auth_answer(&mut ws, &SessionAuth::Legacy, options.timeout).await?,
            )?;
            if !auth_result.success {
                return Err(auth_refusal(&auth_result));
            }
            let _ = fsm.send(ClientEvent::AuthOk);
            let hello = recv_json(&mut ws, options.timeout).await?;
            handle_hello(
                uri.as_str(),
                &mut ws,
                &mut fsm,
                &options,
                &session_log_id,
                hello,
            )
            .await
        }
        SERVER_HELLO => {
            options.password.zeroize();
            handle_hello(
                uri.as_str(),
                &mut ws,
                &mut fsm,
                &options,
                &session_log_id,
                first,
            )
            .await
        }
        other => Err(ConnectSmokeError::UnexpectedFirstMessage(other.to_string())),
    }
}

/// Never ask for a preset this decoder cannot decode, wherever the profile
/// was built: done once as a session starts, so every later use of the
/// profile (the initial request, the quality settings, the frame-rate
/// ceiling) reads the same decodable one.
fn keep_session_decodable(options: &mut ConnectOptions) {
    let capabilities = options.services.decode_capabilities();
    let _ = crate::connect_plan::keep_profile_decodable(&mut options.profile, &capabilities);
}

#[must_use]
pub fn spawn_session(options: ConnectOptions) -> SessionHandle {
    spawn_session_with_auth(options, SessionAuth::Legacy, None)
}

#[must_use]
pub fn spawn_session_opt_in(options: ConnectOptions, holder_nonce: String) -> SessionHandle {
    spawn_session_with_auth(options, SessionAuth::InitialOptIn { holder_nonce }, None)
}

#[must_use]
pub fn spawn_resume_session(
    options: ConnectOptions,
    attempt: ResumeAttempt,
    deadline: Instant,
) -> SessionHandle {
    spawn_session_with_auth(options, SessionAuth::Resume(attempt), Some(deadline))
}

fn reconnect_lifecycle_fields(attempt: &ResumeAttempt) -> StructuredFields {
    let mut fields = StructuredFields::default();
    let _ = fields.insert("attempt", FieldValue::Integer(i64::from(attempt.attempt)));
    let _ = fields.insert(
        "gap_ms",
        FieldValue::Integer(i64::try_from(attempt.gap.as_millis()).unwrap_or(i64::MAX)),
    );
    let _ = fields.insert("reason_class", FieldValue::String("transport".to_owned()));
    fields
}

fn spawn_session_with_auth(
    options: ConnectOptions,
    auth: SessionAuth,
    resume_deadline: Option<Instant>,
) -> SessionHandle {
    crate::support_bundle::snapshot::record_session_target(&options.host, options.port);
    let (event_tx, peer_events, events) = super::session_events::session_events();
    let event_sender = event_tx.clone();
    let (command_tx, commands) = mpsc::unbounded_channel();
    let input = Arc::new(crate::runtime::lanes::InputAttachment::default());
    let (cancellation, close_receiver) = SessionCancellation::new();
    let (media_tx, media) = incoming_media_inbox();
    // Exact still image: refinement records are processed only for a
    // connection that asked for them.
    media.refine().set_accepting(options.exact_still_image);
    // Canvas records are queued only for a connection that asked.
    media_tx.set_canvas_request(options.canvas.clone());
    let clipboard = ClipboardSession::new();
    let task_clipboard = clipboard.clone();
    let task_cancellation = Arc::clone(&cancellation);
    let task_input = Arc::clone(&input);
    let task_input_lifetime = InputSessionLifetime(Arc::clone(&input));
    tokio::spawn(async move {
        let _input_lifetime = task_input_lifetime;
        run_session(
            options,
            auth,
            resume_deadline,
            event_tx,
            peer_events,
            media_tx,
            commands,
            task_input,
            task_clipboard,
            task_cancellation,
            close_receiver,
        )
        .await;
    });
    SessionHandle {
        events,
        event_sender,
        media,
        commands: SessionCommandSender {
            sender: command_tx,
            input: Some(input),
            cancellation,
        },
        clipboard,
    }
}

struct InputSessionLifetime(Arc<crate::runtime::lanes::InputAttachment>);

impl Drop for InputSessionLifetime {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Hands a host message from the control lane to the media worker, in
/// order. A Pier that keeps sending while the Deck takes none in ends the
/// session: the control lane cannot be held back without stalling it.
fn forward_host_message(
    peer_events: &PeerEventSender,
    value: Value,
    bytes: usize,
) -> Result<(), ConnectSmokeError> {
    peer_events
        .try_send(
            super::session_events::PeerSource::ControlLane,
            SessionEvent::Json(value),
            bytes,
        )
        .map_err(|_| ConnectSmokeError::HostMessagesOverflow {
            limit: super::session_events::PEER_EVENT_LIMIT,
        })
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    options: ConnectOptions,
    auth: SessionAuth,
    resume_deadline: Option<Instant>,
    tx: mpsc::UnboundedSender<SessionEvent>,
    peer_events: PeerEventSender,
    media: IncomingMediaSender,
    commands: mpsc::UnboundedReceiver<SessionCommand>,
    input: Arc<crate::runtime::lanes::InputAttachment>,
    clipboard: ClipboardSession,
    cancellation: Arc<SessionCancellation>,
    close_receiver: watch::Receiver<bool>,
) {
    let session_log_id = match fresh_session_log_id() {
        Ok(id) => id,
        Err(error) => {
            let _ = tx.send(SessionEvent::Ended(classify_disconnect(&error)));
            return;
        }
    };
    let mut options = options;
    keep_session_decodable(&mut options);
    let identity = event_identity(&options);
    let telemetry = Arc::clone(&options.telemetry);
    let auth_method = session_auth_method(&auth);
    let transport = match crate::runtime::connector::resolve_transport(&options) {
        Ok(transport) => transport,
        Err(message) => {
            let error = ConnectSmokeError::TransportUnavailable(message.to_string());
            let _ = tx.send(SessionEvent::Ended(classify_disconnect(&error)));
            return;
        }
    };
    emit_connect_attempt(&session_log_id, identity.clone(), transport.label());
    if let SessionAuth::Resume(attempt) = &auth {
        telemetry.record_reconnect();
        crate::logging::emit(
            LifecycleEventKind::ClientReconnect,
            session_log_id.clone(),
            identity.clone(),
            reconnect_lifecycle_fields(attempt),
            crate::log_target::SESSION,
            "Deck reconnect attempt started",
            None,
        );
    }

    let span = tracing::info_span!(
        target: crate::log_target::SESSION,
        "deck_connection",
        sid = %session_log_id,
        previous_sid = tracing::field::Empty
    );
    if let SessionAuth::Resume(attempt) = &auth {
        span.record("previous_sid", attempt.previous_sid.as_str());
    }
    async move {
        let mut sign_in_screen = false;
        let result = run_session_correlated(
            options,
            auth,
            tx.clone(),
            peer_events,
            media,
            commands,
            input,
            clipboard,
            cancellation,
            close_receiver,
            resume_deadline,
            session_log_id.clone(),
            &mut sign_in_screen,
        )
        .await;
        let result = sign_in_screen_end(result, sign_in_screen);
        emit_session_result(&session_log_id, identity, &telemetry, auth_method, &result);
        publish_session_result(result, &tx);
    }
    .instrument(span)
    .await;
}

/// Reads the end of a session that served the host's sign-in screen.
///
/// Signing in there ends that session: the host lets its sign-in screen go
/// and serves the signed-in desktop as a new session, so the connection
/// simply stops. That is the hand-over the shells follow
/// (`reconnect_flow::follows_login_window`), not a lost connection, and it is
/// reported as such. A timeout or an unreachable network is still a network
/// failure, and a failed reconnect is reported by its own attempt.
fn sign_in_screen_end(
    result: Result<SessionEnd, ConnectSmokeError>,
    sign_in_screen: bool,
) -> Result<SessionEnd, ConnectSmokeError> {
    if !sign_in_screen {
        return result;
    }
    let end = match &result {
        Ok(end) => end.clone(),
        Err(error) => classify_disconnect(error),
    };
    let DisconnectReason::Transient(
        TransientTransportError::UnexpectedEof
        | TransientTransportError::ConnectionReset
        | TransientTransportError::ConnectionAborted
        | TransientTransportError::BrokenPipe
        | TransientTransportError::NotConnected,
    ) = end.reason
    else {
        return result;
    };
    tracing::info!(
        target: crate::log_target::SESSION,
        transport = %end.message,
        "the host's sign-in screen closed when someone signed in; its desktop is a new session",
    );
    Ok(SessionEnd {
        reason: DisconnectReason::Transient(TransientTransportError::SignInScreenClosed),
        message: SIGN_IN_SCREEN_CLOSED_TEXT.to_owned(),
        observed_at: end.observed_at,
    })
}

/// Says whether the host served the displays this attachment asked for:
/// one line when it did, a warning naming every difference when not.
fn log_served_layout(
    report: &arcen_protocol::served_layout::ServedLayoutReport,
    session_log_id: &CorrelationId,
) {
    if report.matches() {
        tracing::info!(
            target: crate::log_target::SESSION,
            event = "served_layout",
            sid = %session_log_id,
            verdict = "exact",
            requested = report.requested,
            served = report.served,
            summary = %report.summary(),
            "the host serves the displays this Deck asked for",
        );
    } else {
        tracing::warn!(
            target: crate::log_target::SESSION,
            event = "served_layout",
            sid = %session_log_id,
            verdict = if report.host_kept_layout { "host_layout_kept" } else { "mismatch" },
            requested = report.requested,
            served = report.served,
            summary = %report.summary(),
            "the host serves a different layout from the one this Deck asked for",
        );
    }
}

fn publish_session_result(
    result: Result<SessionEnd, ConnectSmokeError>,
    tx: &mpsc::UnboundedSender<SessionEvent>,
) {
    match result {
        Ok(end) => {
            let _ = tx.send(SessionEvent::Ended(end));
        }
        Err(ConnectSmokeError::CertificateUntrusted(info)) => {
            let _ = tx.send(SessionEvent::CertificateUntrusted(info));
        }
        Err(ConnectSmokeError::CertificateChanged(info)) => {
            tracing::warn!(
                target: crate::log_target::TLS,
                endpoint = %info.endpoint,
                presented_spki_sha256 = %info.spki_sha256_display,
                "a pinned host presented a different certificate",
            );
            let _ = tx.send(SessionEvent::CertificateChanged(info));
        }
        Err(error) => {
            tracing::warn!(
                target: crate::log_target::TRANSPORT,
                %error,
                "session ended with transport error",
            );
            let _ = tx.send(SessionEvent::Ended(classify_disconnect(&error)));
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session_correlated(
    mut options: ConnectOptions,
    auth: SessionAuth,
    tx: mpsc::UnboundedSender<SessionEvent>,
    peer_events: PeerEventSender,
    media: IncomingMediaSender,
    mut commands: mpsc::UnboundedReceiver<SessionCommand>,
    input: Arc<crate::runtime::lanes::InputAttachment>,
    clipboard: ClipboardSession,
    cancellation: Arc<SessionCancellation>,
    mut close_receiver: watch::Receiver<bool>,
    resume_deadline: Option<Instant>,
    session_log_id: CorrelationId,
    sign_in_screen: &mut bool,
) -> Result<SessionEnd, ConnectSmokeError> {
    let (mut ws, _uri, mut fsm) = cancellable_setup(
        open_websocket(&options, Some(&peer_events), &session_log_id),
        &cancellation,
        &mut close_receiver,
    )
    .await?;

    let first = cancellable_setup(
        recv_json(&mut ws, options.timeout),
        &cancellation,
        &mut close_receiver,
    )
    .await?;
    // What this attachment asks for, read from this Deck's displays when
    // the attempt started; never an earlier connection's request.
    let mut layout_request = None;
    let hello = match msg_type(&first).unwrap_or("<missing>") {
        AUTH_REQUEST => {
            tracing::info!(
                target: crate::log_target::TRANSPORT,
                "server requires authentication",
            );
            let auth_request: AuthRequest = serde_json::from_value(first)?;
            validate_disclaimer(&auth_request)?;
            let auth_request = if matches!(auth, SessionAuth::Resume(_)) {
                auth_request
            } else {
                sign_in_challenge(auth_request)
            };
            if matches!(auth, SessionAuth::Resume(_)) {
                validate_resume_request(&auth_request)?;
                layout_request = send_resume_auth(
                    &mut ws,
                    &options,
                    &auth,
                    &auth_request,
                    &session_log_id,
                    Some(&cancellation),
                    Some(&mut close_receiver),
                )
                .await?;
            } else if auth_request.auth_mode.as_deref() == Some("none")
                && auth_request.disclaimer.is_none()
            {
                layout_request = send_auth(
                    &mut ws,
                    &options,
                    &auth_request,
                    AuthSubmission {
                        username: String::new(),
                        password: String::new(),
                    },
                    &session_log_id,
                    &auth,
                    Some(&cancellation),
                    Some(&mut close_receiver),
                )
                .await?;
            } else {
                let _ = tx.send(SessionEvent::AuthRequired(auth_request.clone()));
                match next_sign_in_answer(&mut commands).await? {
                    SessionCommand::SubmitAuth(submission) => {
                        layout_request = send_auth(
                            &mut ws,
                            &options,
                            &auth_request,
                            submission,
                            &session_log_id,
                            &auth,
                            Some(&cancellation),
                            Some(&mut close_receiver),
                        )
                        .await?;
                    }
                    SessionCommand::DeclineDisclaimer => {
                        close_bounded(&mut ws, cancellation.cleanup_deadline()).await;
                        return Err(ConnectSmokeError::AuthDeclined);
                    }
                    SessionCommand::Close => {
                        close_bounded(&mut ws, cancellation.close_deadline()).await;
                        return Err(ConnectSmokeError::SessionClosed);
                    }
                    SessionCommand::AcceptAuthentication
                    | SessionCommand::AccountSwitch(_)
                    | SessionCommand::Json(_)
                    | SessionCommand::Binary(_)
                    | SessionCommand::HardUsbPen(_)
                    | SessionCommand::UsbDevice(_) => {
                        close_bounded(&mut ws, cancellation.cleanup_deadline()).await;
                        return Err(ConnectSmokeError::AuthDeclined);
                    }
                }
            }
            let mut answer = cancellable_setup(
                recv_auth_answer(&mut ws, &auth, options.timeout),
                &cancellation,
                &mut close_receiver,
            )
            .await?;
            // A resume never asked for a change of account
            // (`send_auth` alone sets `account_switch_v1`); an offer this
            // connection did not ask for is a protocol error.
            let switched_account =
                !matches!(auth, SessionAuth::Resume(_)) && account_switch::is_offer(&answer);
            if switched_account {
                answer = account_switch::follow_offer(
                    &mut ws,
                    answer,
                    options.account_switch,
                    &tx,
                    &mut commands,
                    &cancellation,
                    &mut close_receiver,
                    options.timeout,
                )
                .await?;
            }
            let auth_result = read_auth_answer(answer)?;
            if !auth_result.success {
                tracing::warn!(
                    target: crate::log_target::TRANSPORT,
                    message = %auth_result.message,
                    "authentication rejected",
                );
                if switched_account {
                    return Err(account_switch::new_login_failed(&auth_result.message));
                }
                return match &auth {
                    SessionAuth::Resume(_) => Err(ConnectSmokeError::ResumeRejected {
                        message: bounded_message(&auth_result.message),
                        error_code: auth_result.error_code,
                    }),
                    SessionAuth::Legacy | SessionAuth::InitialOptIn { .. } => {
                        Err(auth_refusal(&auth_result))
                    }
                };
            }
            if let Some(authentication) =
                validate_authentication_result(&auth, auth_result, &session_log_id)?
            {
                peer_events.send_latest(SessionEvent::Authenticated(authentication));
                await_authentication_acceptance(&mut ws, &mut commands, &cancellation).await?;
            }
            tracing::info!(
                target: crate::log_target::TRANSPORT,
                "authentication accepted",
            );
            let _ = fsm.send(ClientEvent::AuthOk);
            cancellable_setup(
                recv_json(&mut ws, options.timeout),
                &cancellation,
                &mut close_receiver,
            )
            .await?
        }
        SERVER_HELLO => {
            if matches!(auth, SessionAuth::Resume(_)) {
                return Err(ConnectSmokeError::ResumeProtocol(
                    "resume attempt bypassed the resume authentication exchange",
                ));
            }
            options.password.zeroize();
            first
        }
        other => return Err(ConnectSmokeError::UnexpectedFirstMessage(other.to_string())),
    };
    emit_auth_ok(
        &session_log_id,
        event_identity(&options),
        session_auth_method(&auth),
    );

    let mut clipboard_policy;
    let mut clipboard_reassembler;
    // Every device this session captured, each with its own lifecycle
    // (ADR 0030); the queue holds the devices to attach after the hello.
    let mut usb_devices = crate::runtime::usb::UsbDevices::default();
    let mut usb_attach_queue = crate::runtime::usb::UsbCaptures::default();
    // The Native tablet the hello offered, with the Pier's version, until
    // the Pier's first answer: a refusal naming it is remembered (#461).
    #[cfg(feature = "native-tablet")]
    let mut offered_tablet: Option<(String, arcen_protocol::messages::UsbHardDeviceMsg)> = None;
    // A session that ends after the shell gave its devices back holds none.
    let usb_hold_epoch = crate::runtime::usb::hold_epoch();
    let mut usb_capture: Option<PendingUsbCapture> = None;
    // SEC-raw-hid: captured from the host's ServerHelloMsg before it is
    // moved into `tx.send(SessionEvent::ServerHello(..))` below. This is
    // half of the mutual negotiation required to ever start the
    // experimental raw-HID capture session further down — see its use at
    // the `HidSession::start` call site.
    #[cfg(feature = "experimental-raw-hid")]
    let mut host_experimental_raw_hid = false;
    // The rate the host serves (a current Pier follows this Deck's display
    // for Auto and Speed), else the requested one, for the health judge.
    let mut served_target_fps = options.profile.max_fps;
    match msg_type(&hello).unwrap_or("<missing>") {
        SERVER_HELLO => {
            let server_hello: ServerHelloMsg = serde_json::from_value(hello)?;
            served_target_fps =
                crate::session_truth::served_max_fps(Some(&server_hello), options.profile.max_fps);
            media.set_limits(IncomingMediaLimits::for_pipeline(
                server_hello.active_pipeline.as_ref(),
            ));
            // Before any video lane is read: video for a monitor this hello
            // did not negotiate is refused at the inbox.
            media.set_video_routes(VideoRouteAdmission::from_server_hello(&server_hello));
            validate_server_transport(&options, &server_hello)?;
            validate_server_input_protocol(&server_hello)?;
            validate_server_region_input(&options, &server_hello)?;
            // What this connection captures follows from the Pier's hello
            // (ADR 0030 §6): a ticked tablet only where the Pier offers the
            // bridge, another ticked device only where it forwards
            // devices. A tablet that is not captured leaves the pen on
            // Tablet support, which the hello then asks for.
            #[cfg(feature = "native-tablet")]
            {
                let choice = forwarded_choice(&options);
                let plan = crate::hid_devices::forward_plan(&choice, &server_hello);
                usb_devices = crate::runtime::usb::UsbDevices::new(plan.per_device)
                    .with_out_written(server_hello.usb_out_written_v1());
                // A tablet this Pier refused before stays here, and the
                // hello asks for Tablet support at once (#461).
                let refused_before = if plan.tablet {
                    remembered_tablet_refusal(
                        options.services.directories().config.as_deref(),
                        &tablet_refusal_host(&options),
                        &server_hello.version,
                        &choice,
                    )
                } else {
                    None
                };
                if let Some((tick, reason)) = refused_before {
                    tracing::info!(
                        target: crate::log_target::USB,
                        pier_version = %server_hello.version,
                        %reason,
                        "Native tablet: this Pier refused this tablet before; it stays on this computer and the pen uses Tablet support",
                    );
                    let _ = tx.send(SessionEvent::UsbDevice(
                        crate::session_devices::UsbDeviceNews::NotSent {
                            tick,
                            why: crate::session_devices::NotSent::RefusedBefore(reason),
                        },
                    ));
                } else if plan.tablet {
                    match crate::runtime::usb::held_or_captured_tablet(
                        options.services.as_ref(),
                        &choice,
                    )
                    .await
                    {
                        // The component picks the tablet itself: one that is
                        // not the ticked one (that one unplugged, another
                        // attached) goes back at once, and the pen uses
                        // Tablet support.
                        Ok(responder)
                            if !crate::hid_devices::captured_is_chosen(
                                &choice,
                                &responder.device(),
                            ) =>
                        {
                            if tokio::time::timeout_at(
                                cancellation.cleanup_deadline(),
                                responder.shutdown(),
                            )
                            .await
                            .is_err()
                            {
                                tracing::warn!(
                                    target: crate::log_target::USB,
                                    "unmatched native tablet release exceeded cleanup budget"
                                );
                            }
                        }
                        Ok(responder) => usb_devices.insert_hello(responder),
                        Err(error) => {
                            tracing::warn!(
                                target: crate::log_target::TRANSPORT,
                                %error,
                                "native tablet bridge helper unavailable; preserving the requested mode for host negotiation",
                            );
                        }
                    }
                } else if choice.is_tablet() {
                    tracing::warn!(
                        target: crate::log_target::TRANSPORT,
                        "native tablet bridge unavailable; preserving the requested mode for host negotiation",
                    );
                }
                if plan.per_device {
                    // Each device is attached on its own after the hello,
                    // so connecting never waits for a capture.
                    for tick in plan.devices {
                        if !usb_attach_queue.push(tick.clone(), "ticked for this host".to_owned()) {
                            let _ = tx.send(SessionEvent::UsbDevice(
                                crate::session_devices::UsbDeviceNews::NotSent {
                                    tick,
                                    why: crate::session_devices::NotSent::Failed(
                                        "USB capture queue is full".to_owned(),
                                    ),
                                },
                            ));
                        }
                    }
                } else if let Some(
                    tick @ crate::hid_devices::ForwardTick::Device {
                        vendor_id,
                        product_id,
                        ..
                    },
                ) = plan.devices.into_iter().next()
                {
                    // A Pier that forwards but takes one device, in the
                    // hello, as before.
                    let serial = match &tick {
                        crate::hid_devices::ForwardTick::Device { serial, .. } => serial.clone(),
                        crate::hid_devices::ForwardTick::FirstTablet => None,
                    };
                    match crate::runtime::usb::held_or_captured_device(
                        options.services.as_ref(),
                        vendor_id,
                        product_id,
                        serial,
                    )
                    .await
                    {
                        Ok(responder) => {
                            usb_devices.insert_hello(responder);
                            let _ = tx.send(SessionEvent::UsbDevice(
                                crate::session_devices::UsbDeviceNews::Asked {
                                    tick: tick.clone(),
                                    handle: arcen_protocol::messages::HELLO_USB_DEVICE,
                                },
                            ));
                        }
                        Err(error) => {
                            let _ = tx.send(SessionEvent::UsbDevice(
                                crate::session_devices::UsbDeviceNews::NotSent {
                                    tick,
                                    why: crate::session_devices::NotSent::from_capture_error(
                                        &error,
                                    ),
                                },
                            ));
                        }
                    }
                }
            }
            if fsm.state_id() == "authenticating" {
                let _ = fsm.send(ClientEvent::AuthOk);
            }
            let _ = fsm.send(ClientEvent::HelloReceived);
            let usb_hard_device = usb_devices.hello_device();
            let tablet_mode = asked_tablet_mode(&options, usb_hard_device.as_ref());
            #[cfg(feature = "native-tablet")]
            if tablet_mode == TabletModeMsg::UsbTabletBridge {
                offered_tablet = usb_hard_device
                    .clone()
                    .map(|device| (server_hello.version.clone(), device));
            }
            send_client_ready(
                &mut ws,
                &options,
                &session_log_id,
                tablet_mode,
                usb_hard_device,
                Some(&cancellation),
                Some(&mut close_receiver),
            )
            .await?;
            emit_connect_ok(&session_log_id, event_identity(&options), None);
            clipboard_policy = negotiate_clipboard(&server_hello, options.clipboard_enabled);
            clipboard.set_policy(clipboard_policy);
            clipboard_reassembler = clipboard_policy.and_then(|policy| {
                usize::try_from(policy.max_bytes).ok().and_then(|maximum| {
                    arcen_protocol::clipboard::ClipboardReassembler::new(maximum).ok()
                })
            });
            tracing::info!(
                target: crate::log_target::VIDEO,
                event = "media_plan_received",
                sid = %session_log_id,
                encoder_backend = %server_hello.encoder_backend,
                codec = %server_hello.codec,
                width = server_hello.screen_width,
                height = server_hello.screen_height,
                ready = true,
                "Deck received active media plan"
            );
            #[cfg(feature = "experimental-raw-hid")]
            {
                host_experimental_raw_hid = server_hello.experimental_raw_hid;
            }
            if let Some(request) = &layout_request {
                let report = served_layout(request, &server_hello);
                log_served_layout(&report, &session_log_id);
                let _ = tx.send(SessionEvent::ServedLayout(report));
            }
            *sign_in_screen = server_hello.login_window;
            let _ = tx.send(SessionEvent::ServerHello(server_hello));
        }
        other => return Err(ConnectSmokeError::UnexpectedFirstMessage(other.to_string())),
    }

    let mut microphone = None;
    let mut microphone_start = None;
    let mut clipboard_expiry = tokio::time::interval(Duration::from_secs(1));
    clipboard_expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    keepalive.tick().await;
    let mut client_qos = tokio::time::interval(CLIENT_QOS_INTERVAL);
    client_qos.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    client_qos.tick().await;
    let mut health_sequence = 0_u64;
    let mut last_pong_sequence = 0_u64;
    let mut missed_health = 0_u32;
    let mut sent_health = VecDeque::<(u64, Instant)>::with_capacity(8);
    let mut health_tracker = HealthTracker::default();
    let mut degraded_since_ms = None;
    let mut telemetry_window = options.telemetry.window(epoch_ms());
    let mut previous_network = options
        .services
        .probe_network(&options.host, options.port)
        .snapshot;
    emit_network_active(
        &session_log_id,
        event_identity(&options),
        previous_network.as_ref(),
    );
    let mut microphone_stats_tick =
        tokio::time::interval(arcen_media::audio::MICROPHONE_STATS_INTERVAL);
    microphone_stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    microphone_stats_tick.tick().await;
    let canvas_requested = options.canvas.capability().is_some();
    let mut canvas_tick = tokio::time::interval(crate::canvas::ACK_INTERVAL);
    canvas_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_received = tokio::time::Instant::now();
    let mut first_binary_observed = false;

    // SEC-raw-hid: the experimental raw-HID tablet capture path is compiled
    // in only when this crate is built with the `experimental-raw-hid`
    // feature, and even then a session is only ever started when BOTH this
    // client has a local runtime opt-in (`experimental_raw_hid_client_opt_in`)
    // AND the connected host mutually negotiated the capability in its
    // ServerHelloMsg (`host_experimental_raw_hid`, captured above). Default
    // builds and peers that never negotiated the capability never start
    // this session, so no raw HID data is ever sent or accepted. `hid_tx`
    // itself is kept alive for the life of this loop even when a session is
    // started, so `hid_rx.recv()` below correctly awaits (Pending) instead
    // of resolving immediately once the `HidSession`'s clone is dropped.
    //
    // `hid_rx` always has *some* value (a real bounded receiver when the
    // feature is enabled, or `DisabledHidEventReceiver` — a stub that never
    // resolves — otherwise) so the `tokio::select!` branch below is always
    // present syntactically (the macro has no support for per-branch
    // `#[cfg]`) while the raw-HID vendor code paths themselves remain fully
    // compiled out of default builds.
    #[cfg(feature = "experimental-raw-hid")]
    let (hid_tx, mut hid_rx) = tokio::sync::mpsc::channel::<crate::runtime::raw_hid::HidEvent>(
        crate::runtime::raw_hid::HID_EVENT_CHANNEL_CAPACITY,
    );
    #[cfg(not(feature = "experimental-raw-hid"))]
    let mut hid_rx = DisabledHidEventReceiver;
    #[cfg(feature = "experimental-raw-hid")]
    let mut hid_session = should_start_experimental_raw_hid_capture(
        options.services.experimental_raw_hid_opt_in(),
        host_experimental_raw_hid,
    )
    .then(|| options.services.start_raw_hid_capture(hid_tx.clone()));
    #[cfg(feature = "experimental-raw-hid")]
    let mut hid_devices = HashMap::<u8, (u16, u16, u64, u64)>::new();
    // Every role but control runs on its own lane worker (ADR 0014): video
    // and audio readers, input/cursor and bulk workers. The session loop
    // below serves control only and never waits on a media lane.
    let Some(lanes) = ws.lanes() else {
        return Err(ConnectSmokeError::TransportUnavailable(
            "this Deck requires the QUIC lane transport".to_owned(),
        ));
    };
    let mut workers = crate::runtime::lanes::spawn_deck_lane_workers(
        &lanes,
        media.clone(),
        tx.clone(),
        peer_events.clone(),
        Arc::clone(&input),
    );
    let mut microphone_lane = crate::runtime::lanes::MicrophoneLane::default();
    let mut bulk_disabled = false;
    let mut bulk_pending = BulkPending::default();
    let mut usb_shutdown_jobs = UsbShutdownJobs::default();
    let outcome = async {
      loop {
        if cancellation.is_closed() {
            return Ok(SessionEnd::manual());
        }
        if !bulk_disabled
            && (workers.bulk_out.is_closed()
                || bulk_pending.terminal_overflow
                || usb_shutdown_jobs.saturated)
        {
            disable_optional_bulk(
                &workers,
                &mut bulk_disabled,
                &mut bulk_pending,
                &clipboard,
                &mut usb_attach_queue,
                &mut usb_capture,
                &mut usb_devices,
                &mut usb_shutdown_jobs,
                &cancellation,
                &peer_events,
            )?;
        }
        if bulk_disabled {
            let discarded = discard_disabled_bulk(&mut workers.bulk_in);
            if discarded > 0 {
                tracing::warn!(
                    target: crate::log_target::USB,
                    discarded,
                    "stale inbound bulk commands discarded after lane withdrawal"
                );
            }
        }
        #[cfg(feature = "experimental-raw-hid")]
        if bulk_disabled {
            drop(hid_session.take());
            hid_rx.close();
        }
        if !bulk_disabled {
            if let Err(error) = drain_bulk_once(&workers.bulk_out, &mut bulk_pending) {
                if matches!(error, ConnectSmokeError::Timeout) {
                    disable_optional_bulk(
                        &workers,
                        &mut bulk_disabled,
                        &mut bulk_pending,
                        &clipboard,
                        &mut usb_attach_queue,
                        &mut usb_capture,
                        &mut usb_devices,
                        &mut usb_shutdown_jobs,
                        &cancellation,
                        &peer_events,
                    )?;
                } else {
                    return Err(error);
                }
            }
        }
        if !bulk_disabled {
            start_next_usb_capture(&options.services, &mut usb_attach_queue, &mut usb_capture);
        }
        if bulk_disabled || clipboard.policy().is_none() {
            clipboard_policy = None;
            if let Some(reassembler) = clipboard_reassembler.as_mut() {
                reassembler.abort();
            }
            clipboard_reassembler = None;
        }
        tokio::select! {
            () = cancellation.cancelled(&mut close_receiver) => {
                return Ok(SessionEnd::manual());
            }
            permit = workers.bulk_out.reserve(), if !bulk_pending.is_empty() => {
                if cancellation.is_closed() {
                    return Ok(SessionEnd::manual());
                }
                let Ok(permit) = permit else {
                    disable_optional_bulk(&workers, &mut bulk_disabled, &mut bulk_pending, &clipboard, &mut usb_attach_queue, &mut usb_capture, &mut usb_devices, &mut usb_shutdown_jobs, &cancellation, &peer_events)?;
                    continue;
                };
                if let Some(message) = bulk_pending.pop_front() {
                    permit.send(message);
                }
            }
            command = commands.recv() => {
                let Some(command) = command else {
                    cancellation.close();
                    return Ok(SessionEnd::manual());
                };
                match command {
                    SessionCommand::SubmitAuth(_)
                    | SessionCommand::AcceptAuthentication
                    | SessionCommand::AccountSwitch(_)
                    | SessionCommand::DeclineDisclaimer => {
                        tracing::warn!(
                            target: crate::log_target::TRANSPORT,
                            "ignored authentication command after handshake",
                        );
                    }
                    SessionCommand::Json(value) => {
                        if msg_type(&value) == Some(arcen_protocol::messages::DISPLAY_UPDATE)
                            && let Ok(update) = <arcen_protocol::messages::DisplayUpdateMsg as serde::Deserialize>::deserialize(&value)
                        {
                            // Before it leaves: the root bound covers the
                            // new size before the Pier can send it (#781).
                            media.note_display_request(update.width, update.height);
                        }
                        let message = Message::Text(value.to_string());
                        if crate::runtime::lanes::message_lane(&message)
                            == Some(arcen_protocol::lanes::LaneRole::BulkAux)
                        {
                            send_general_bulk(message, &workers, &mut bulk_pending, &mut bulk_disabled, &clipboard, &mut usb_attach_queue, &mut usb_capture, &mut usb_devices, &mut usb_shutdown_jobs, &cancellation, &peer_events)?;
                        } else {
                            send_bounded(&mut ws, message, &cancellation, &mut close_receiver).await?;
                        }
                    }
                    SessionCommand::Binary(bytes) => {
                        let message = Message::Binary(bytes);
                        if crate::runtime::lanes::message_lane(&message)
                            == Some(arcen_protocol::lanes::LaneRole::BulkAux)
                        {
                            send_general_bulk(message, &workers, &mut bulk_pending, &mut bulk_disabled, &clipboard, &mut usb_attach_queue, &mut usb_capture, &mut usb_devices, &mut usb_shutdown_jobs, &cancellation, &peer_events)?;
                        } else {
                            send_bounded(&mut ws, message, &cancellation, &mut close_receiver).await?;
                        }
                    }
                    SessionCommand::UsbDevice(command) => match command {
                        UsbDeviceCommand::Use { tick, reason } if usb_devices.per_device() && !bulk_disabled => {
                            if !usb_attach_queue.push(tick.clone(), reason) {
                                let _ = tx.send(SessionEvent::UsbDevice(
                                    crate::session_devices::UsbDeviceNews::NotSent {
                                        tick,
                                        why: crate::session_devices::NotSent::Failed(
                                            "USB capture queue is full".to_owned(),
                                        ),
                                    },
                                ));
                            }
                        }
                        UsbDeviceCommand::GiveBack {
                            vendor_id,
                            product_id,
                            serial,
                            reason,
                        } => {
                            // Not attached yet: it leaves the queue, or goes
                            // back the moment its capture finishes. Every
                            // attached device the tick names goes back too
                            // (two identical devices without a serial
                            // number are one tick).
                            let _ = usb_attach_queue.give_back(vendor_id, product_id, serial.as_deref());
                            let mut detach_records = Vec::new();
                            for (record, responder) in
                                usb_devices.give_back(vendor_id, product_id, serial.as_deref(), &reason)
                            {
                                tracing::info!(
                                    target: crate::log_target::USB,
                                    vendor_id,
                                    product_id,
                                    %reason,
                                    "giving a forwarded device back to this computer",
                                );
                                detach_records.extend(record.as_ref().and_then(usb_record));
                                usb_shutdown_jobs.schedule(responder);
                            }
                            for message in detach_records {
                                if let Err(error) = send_bulk(&workers.bulk_out, &mut bulk_pending, message.clone(), &cancellation) {
                                    if matches!(error, ConnectSmokeError::Timeout) {
                                        queue_usb_terminal(&mut bulk_pending, message);
                                    } else {
                                        return Err(error);
                                    }
                                }
                            }
                        }
                        UsbDeviceCommand::Use { tick, .. } if bulk_disabled => {
                            let _ = tx.send(SessionEvent::UsbDevice(
                                crate::session_devices::UsbDeviceNews::NotSent {
                                    tick,
                                    why: crate::session_devices::NotSent::Failed(
                                        "bulk stream unavailable".to_owned(),
                                    ),
                                },
                            ));
                        }
                        UsbDeviceCommand::Use { tick, .. } => {
                            tracing::info!(
                                target: crate::log_target::USB,
                                "this host takes devices only when connecting; the device waits for the next connection",
                            );
                            let _ = tx.send(SessionEvent::UsbDevice(
                                crate::session_devices::UsbDeviceNews::NotSent {
                                    tick,
                                    why: crate::session_devices::NotSent::HostNeedsUpdate,
                                },
                            ));
                        }
                    },
                    SessionCommand::HardUsbPen(event) => {
                        #[cfg(feature = "native-tablet")]
                        usb_devices.update_pen(event);
                        #[cfg(not(feature = "native-tablet"))]
                        {
                            let _ = event;
                            tracing::warn!(
                                target: crate::log_target::USB,
                                "Hard USB pen state ignored because this Deck lacks native-tablet",
                            );
                        }
                    }
                    SessionCommand::Close => {
                        return Ok(SessionEnd::manual());
                    }
                }
            }
            () = wait_for_session_deadline(resume_deadline) => {
                ws.record_local_stall();
                return Err(ConnectSmokeError::Timeout);
            }
            () = tokio::time::sleep_until(last_received + STALL_TIMEOUT) => {
                // Video and audio arrive on their own lanes, not here.
                let media_activity = tokio::time::Instant::from_std(workers.activity.last());
                if media_activity > last_received {
                    last_received = media_activity;
                    continue;
                }
                ws.record_local_stall();
                return Err(ConnectSmokeError::Timeout);
            }
            _ = keepalive.tick() => {
                send_bounded(&mut ws, Message::Ping(vec![]), &cancellation, &mut close_receiver).await?;
            }
            _ = client_qos.tick() => {
                health_sequence = health_sequence.saturating_add(1);
                if last_pong_sequence < health_sequence.saturating_sub(1) {
                    missed_health = missed_health.saturating_add(1);
                } else {
                    missed_health = 0;
                }
                let network = options.services.probe_network(&options.host, options.port).snapshot;
                if network != previous_network {
                    emit_network_changed(
                        &session_log_id,
                        event_identity(&options),
                        previous_network.as_ref(),
                        network.as_ref(),
                    );
                    previous_network = network.clone();
                }
                let timestamp_ms = epoch_ms();
                let (telemetry, health, sample) = options.telemetry.snapshot(
                    &mut telemetry_window,
                    network,
                    timestamp_ms,
                    served_target_fps,
                    missed_health,
                );
                emit_health_transition(
                    &session_log_id,
                    event_identity(&options),
                    &mut health_tracker,
                    &mut degraded_since_ms,
                    timestamp_ms,
                    &health,
                    &sample,
                );
                options
                    .telemetry
                    .record_committed_health(health_tracker.current());
                if health_sequence.is_multiple_of(CLIENT_PROOF_INTERVALS) {
                    emit_health_snapshot(
                        &session_log_id,
                        event_identity(&options),
                        &health,
                        &sample,
                    );
                    emit_drop_notices(&session_log_id, event_identity(&options));
                }
                tracing::info!(
                    target: crate::log_target::HEALTH,
                    sid = %session_log_id,
                    health = ?health.overall,
                    missed_health,
                    // Why a window was not ok, from the info log alone.
                    dominant_cause = health
                        .client_experience
                        .dominant_cause
                        .map(health_cause_name),
                    fps_actual = sample.fps_actual,
                    fps_content = sample.fps_content,
                    frames_decoded = sample.frames_decoded,
                    frames_presented = sample.frames_presented,
                    frames_superseded = sample.frames_superseded,
                    frames_submitted_untimed = sample.frames_submitted_untimed,
                    // Frames left out because a further window could not
                    // be seen (#497).
                    frames_hidden = telemetry_window.hidden_frames(),
                    unpresented_basis_points = arcen_telemetry::unpresented_basis_points(&sample),
                    // Presentation is not judged for a window whose video
                    // could not be seen (minimised, hidden, occluded).
                    video_hidden = telemetry_window.video_hidden(),
                    "five-second client QoS snapshot",
                );
                if let Some(feedback) = ws.quic_feedback() {
                    tracing::info!(
                        target: crate::log_target::HEALTH,
                        sid = %session_log_id,
                        rtt_us = u64::try_from(feedback.rtt.as_micros()).unwrap_or(u64::MAX),
                        congestion_window_bytes = feedback.congestion_window,
                        congestion_events = feedback.congestion_events,
                        lost_packets = feedback.lost_packets,
                        lost_bytes = feedback.lost_bytes,
                        sent_packets = feedback.sent_packets,
                        current_mtu = feedback.current_mtu,
                        black_holes_detected = feedback.black_holes_detected,
                        "five-second QUIC path snapshot",
                    );
                }
                let ping = HealthPingMsg {
                    timestamp_ms,
                    sequence: health_sequence,
                    client_state: health
                        .overall
                        .map_or("unavailable", health_state_name)
                        .to_owned(),
                    client_telemetry: Some(telemetry),
                    ..HealthPingMsg::default()
                };
                sent_health.push_back((health_sequence, Instant::now()));
                while sent_health.len() > 8 {
                    sent_health.pop_front();
                }
                send_bounded(
                    &mut ws,
                    Message::Text(serde_json::to_string(&ping)?),
                    &cancellation,
                    &mut close_receiver,
                ).await?;
            }
            _ = microphone_stats_tick.tick(), if microphone.is_some() => {
                if let Some(runtime) = microphone.as_mut() {
                    runtime.log_stats(false, "running");
                }
            }
            completion = usb_devices.next_completion_with_handle() => {
                match completion {
                    Ok((handle, completion)) => {
                        send_usb_completion(
                            &workers.bulk_out,
                            &mut bulk_pending,
                            completion,
                            Some(handle),
                            &mut usb_devices,
                            &mut usb_shutdown_jobs,
                            &cancellation,
                        )
                        ?;
                    }
                    Err(failure) if failure.handle == arcen_protocol::messages::HELLO_USB_DEVICE => {
                        return Err(ConnectSmokeError::TransportUnavailable(format!(
                            "physical Hard USB completion failed: {}",
                            failure.reason
                        )));
                    }
                    Err(failure) => {
                        // One device's capture ended: it alone stops.
                        if let Some((record, responder)) =
                            usb_devices.detach(failure.handle, &failure.reason)
                        {
                            tracing::warn!(
                                target: crate::log_target::USB,
                                handle = failure.handle,
                                reason = %failure.reason,
                                "a forwarded device's capture ended; the session goes on",
                            );
                            usb_shutdown_jobs.schedule(responder);
                            if let Some(message) = record.as_ref().and_then(usb_record) {
                                if let Err(error) = send_bulk(&workers.bulk_out, &mut bulk_pending, message.clone(), &cancellation) {
                                    if matches!(error, ConnectSmokeError::Timeout) {
                                        queue_usb_terminal(&mut bulk_pending, message);
                                    } else {
                                        return Err(error);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            (tick, reason, captured) = next_usb_capture(&mut usb_capture) => {
                let attach = usb_attach_queue.finished();
                match captured {
                    // Given back while it was being captured: never attached.
                    Ok(responder) if !attach => usb_shutdown_jobs.schedule(responder),
                    Ok(responder) => match usb_devices.attach(responder, &reason) {
                        Ok(record) => {
                            usb_devices.start_optional_worker(record.device);
                            tracing::info!(
                                target: crate::log_target::USB,
                                handle = record.device,
                                vendor_id = record.usb_device.vendor_id,
                                product_id = record.usb_device.product_id,
                                %reason,
                                "asking the host to attach a forwarded device",
                            );
                            // The shell matches the host's answer by this
                            // handle, as the engine does.
                            let _ = tx.send(SessionEvent::UsbDevice(
                                crate::session_devices::UsbDeviceNews::Asked {
                                    tick: tick.clone(),
                                    handle: record.device,
                                },
                            ));
                            if let Some(message) = usb_record(&record) {
                                if let Err(error) = send_bulk(&workers.bulk_out, &mut bulk_pending, message, &cancellation) {
                                    if matches!(error, ConnectSmokeError::Timeout) {
                                        if let Some((_, responder)) = usb_devices.detach(record.device, "bulk lane saturated") {
                                            usb_shutdown_jobs.schedule(responder);
                                        }
                                        let _ = tx.send(SessionEvent::UsbDevice(
                                            crate::session_devices::UsbDeviceNews::NotSent {
                                                tick,
                                                why: crate::session_devices::NotSent::Failed(
                                                    "bulk lane saturated".to_owned(),
                                                ),
                                            },
                                        ));
                                    } else {
                                        return Err(error);
                                    }
                                }
                            }
                        }
                        Err(responder) => {
                            usb_shutdown_jobs.schedule(responder);
                            let _ = tx.send(SessionEvent::UsbDevice(
                                crate::session_devices::UsbDeviceNews::NotSent {
                                    tick,
                                    why: crate::session_devices::NotSent::Failed(
                                        "USB device limit reached".to_owned(),
                                    ),
                                },
                            ));
                        },
                    },
                    Err(error) => {
                        tracing::warn!(
                            target: crate::log_target::USB,
                            ?tick,
                            %error,
                            "the device could not be captured; it stays on this computer",
                        );
                        // A device given back meanwhile needs no word.
                        if attach {
                            let _ = tx.send(SessionEvent::UsbDevice(
                                crate::session_devices::UsbDeviceNews::NotSent {
                                    tick,
                                    why: crate::session_devices::NotSent::from_capture_error(
                                        &error,
                                    ),
                                },
                            ));
                        }
                    }
                }
            }
            terminal = workers.ended.recv() => {
                match terminal {
                    Some(arcen_transport::quic::LaneTerminal::Disabled(
                        arcen_protocol::lanes::LaneRole::BulkAux,
                    )) => {
                        disable_optional_bulk(
                            &workers,
                            &mut bulk_disabled,
                            &mut bulk_pending,
                            &clipboard,
                            &mut usb_attach_queue,
                            &mut usb_capture,
                            &mut usb_devices,
                            &mut usb_shutdown_jobs,
                            &cancellation,
                            &peer_events,
                        )?;
                    }
                    Some(arcen_transport::quic::LaneTerminal::Disabled(
                        role @ (arcen_protocol::lanes::LaneRole::AudioOutput
                        | arcen_protocol::lanes::LaneRole::Microphone),
                    )) => {
                        // The Pier reports the disabled stream on the control
                        // lane (`audio_stream_result`, a disabled
                        // `microphone_stream_result`).
                        tracing::warn!(
                            target: crate::log_target::TRANSPORT,
                            lane = %role,
                            "media lane disabled for this session"
                        );
                    }
                    other => {
                        let end = session_lane_end(other, &input);
                        if let Ok(end) = &end {
                            peer_events.send_latest(SessionEvent::ConnectionStatusHint(Some(end.message.clone())));
                        }
                        return end;
                    },
                }
            }
            (source_lane, message) = next_session_message(&mut ws, &mut workers.bulk_in, !bulk_disabled) => {
                last_received = tokio::time::Instant::now();
                let Some(message) = message else {
                    return Err(ConnectSmokeError::UnexpectedEof);
                };
                if let Ok(received) = &message
                    && let Some(lane) = crate::runtime::lanes::message_lane(received)
                        && lane != source_lane {
                            tracing::warn!(
                                target: crate::log_target::TRANSPORT,
                                received_on = %source_lane,
                                belongs_on = %lane,
                                "host message on the wrong lane dropped",
                            );
                            continue;
                        }
                match message? {
                    Message::Text(text) => {
                        if !control_size_allowed(text.len()) {
                            return Err(ConnectSmokeError::ControlMessageTooLarge {
                                size: text.len(),
                                limit: MAX_INCOMING_CONTROL_SIZE,
                            });
                        }
                        let text_len = text.len();
                        let value: Value = serde_json::from_str(&text)?;
                        if msg_type(&value) == Some(HEALTH_PONG)
                            && let Ok(pong) = serde_json::from_value::<HealthPongMsg>(value.clone())
                                && let Some((_, sent)) = sent_health
                                    .iter()
                                    .find(|(sequence, _)| *sequence == pong.sequence)
                                {
                                    options.telemetry.record_rtt(sent.elapsed());
                                    options.telemetry.record_clock_sample(
                                        pong.ping_timestamp_ms,
                                        pong.server_timestamp_ms,
                                        sent.elapsed(),
                                    );
                                    last_pong_sequence = last_pong_sequence.max(pong.sequence);
                                }
                        if msg_type(&value) == Some(AUTH_RESULT) {
                            let result = read_auth_answer(value)?;
                            let refresh =
                                validate_authentication_refresh(result, &session_log_id)?;
                            peer_events.send_latest(SessionEvent::Authenticated(refresh));
                            continue;
                        }
                        if msg_type(&value)
                            == Some(arcen_protocol::messages::AUDIO_STREAM_RESULT)
                        {
                            // Straight to the audio worker, in order with
                            // the audio lane's frames: the media worker may be
                            // busy setting up a decoder, and audio must not be
                            // played before its codec is known.
                            if let Ok(result) = serde_json::from_value::<
                                arcen_protocol::messages::AudioStreamResultMsg,
                            >(value.clone())
                            {
                                media.audio_lane().push_stream_result(result);
                            }
                        }
                        if msg_type(&value) == Some(CLIPBOARD_DATA) {
                            handle_clipboard_offer(
                                value,
                                clipboard_policy,
                                clipboard_reassembler.as_mut(),
                            );
                            continue;
                        }
                        if msg_type(&value)
                            == Some(arcen_protocol::messages::CLIPBOARD_TRANSFER_FAILED)
                        {
                            handle_clipboard_transfer_failed(
                                &value,
                                clipboard_reassembler.as_mut(),
                                &peer_events,
                            );
                            continue;
                        }
                        if msg_type(&value) == Some(arcen_protocol::messages::TABLET_MODE_RESULT) {
                            // A Pier that stopped Hard USB mid-session (its
                            // bulk stream failed) says so here.
                            #[cfg(feature = "native-tablet")]
                            if let Ok(result) = serde_json::from_value::<
                                arcen_protocol::messages::TabletModeResultMsg,
                            >(value.clone())
                            {
                                if let Some((pier_version, device)) = offered_tablet.take() {
                                    remember_tablet_refusal(
                                        options.services.directories().config.as_deref(),
                                        &tablet_refusal_host(&options),
                                        &pier_version,
                                        &device,
                                        &result,
                                    );
                                }
                                if !(result.accepted
                                    && result.active == TabletModeMsg::UsbTabletBridge)
                                {
                                    if let Some(responder) = usb_devices.take_hello() {
                                        tracing::warn!(
                                            target: crate::log_target::USB,
                                            reason = ?result.reason,
                                            "host stopped Hard USB for this session"
                                        );
                                        usb_shutdown_jobs.schedule(responder);
                                    }
                                }
                            }
                            forward_host_message(&peer_events, value, text_len)?;
                            continue;
                        }
                        if msg_type(&value) == Some(arcen_protocol::messages::USB_DEVICE_RESULT) {
                            if let Ok(result) = serde_json::from_value::<
                                arcen_protocol::messages::UsbDeviceResultMsg,
                            >(value.clone())
                            {
                                tracing::info!(
                                    target: crate::log_target::USB,
                                    handle = result.device,
                                    vendor_id = result.vendor_id,
                                    product_id = result.product_id,
                                    accepted = result.accepted,
                                    reason = result.reason.as_str(),
                                    "host answered for a forwarded device",
                                );
                                if let Some(responder) = usb_devices.on_result(&result) {
                                    usb_shutdown_jobs.schedule(responder);
                                }
                            }
                            forward_host_message(&peer_events, value, text_len)?;
                            continue;
                        }
                        if msg_type(&value) == Some(MICROPHONE_STREAM_STOP) {
                            let stop =
                                serde_json::from_value::<MicrophoneStreamStopMsg>(value.clone())
                                    .ok()
                                    .filter(|stop| {
                                        host_microphone_stop_applies(
                                            stop,
                                            microphone.as_ref().map(|runtime| runtime.generation),
                                            microphone_start
                                                .as_ref()
                                                .map(|pending| pending.generation),
                                        )
                                    });
                            if let Some(stop) = stop {
                                tracing::warn!(
                                    target: crate::log_target::AUDIO,
                                    event = "mic_deck_capture_failure",
                                    sid = %session_log_id,
                                    generation = stop.generation,
                                    reason = "host_stopped",
                                    host_reason = ?stop.reason,
                                    "the Pier stopped the microphone"
                                );
                                stop_microphone_capture(
                                    &mut microphone,
                                    &mut microphone_start,
                                    Some(cancellation.cleanup_deadline()),
                                    "host_stopped",
                                )
                                .await;
                                let _ = tx.send(SessionEvent::MicrophoneActive(false));
                            }
                            forward_host_message(&peer_events, value, text_len)?;
                            continue;
                        }
                        if msg_type(&value) == Some(MICROPHONE_STREAM_RESULT) {
                            let result = serde_json::from_value::<MicrophoneStreamResultMsg>(
                                value.clone(),
                            )?;
                            tracing::info!(
                                target: crate::log_target::AUDIO,
                                event = "mic_negotiation",
                                sid = %session_log_id,
                                platform = "macos",
                                enabled = result.enabled && options.microphone_enabled,
                                user_enabled = options.microphone_enabled,
                                codec = ?result.config.as_ref().map(|config| config.codec),
                                sample_rate_hz = 48_000u32,
                                channels = 1u8,
                                frame_duration_ms = 20u16,
                                generation = ?result.config.as_ref().map(|config| config.generation),
                                reason = ?result.reason,
                                "microphone negotiation completed"
                            );
                            let held = microphone
                                .as_ref()
                                .map(|runtime| runtime.generation)
                                .or_else(|| microphone_start.as_ref().map(|pending| pending.generation));
                            let stop_reason = microphone_result_stop_reason(result.enabled);
                            if let Some(generation) = held
                                && stop_reason == "host_stopped"
                            {
                                tracing::warn!(
                                    target: crate::log_target::AUDIO,
                                    event = "mic_deck_capture_failure",
                                    sid = %session_log_id,
                                    generation,
                                    reason = "host_stopped",
                                    host_reason = ?result.reason,
                                    "the Pier stopped the microphone"
                                );
                            }
                            stop_microphone_capture(
                                &mut microphone,
                                &mut microphone_start,
                                Some(cancellation.cleanup_deadline()),
                                stop_reason,
                            )
                            .await;
                            if options.microphone_enabled && result.enabled {
                                microphone_start = result.config.and_then(|config| {
                                    PendingMicrophoneStart::spawn(
                                        config,
                                        Arc::clone(&options.services),
                                        Arc::clone(&cancellation.capture),
                                        Arc::clone(&cancellation.microphone_lifecycle),
                                        session_log_id.clone(),
                                    )
                                });
                            } else {
                                microphone_start = None;
                            }
                            let _ = tx.send(SessionEvent::MicrophoneActive(false));
                            forward_host_message(&peer_events, value, text_len)?;
                            continue;
                        }
                        forward_host_message(&peer_events, value, text_len)?;
                    }
                    Message::Binary(bytes) => {
                        if !first_binary_observed {
                            first_binary_observed = true;
                            tracing::debug!(
                                target: crate::log_target::TRANSPORT,
                                bytes = bytes.len(),
                                frame_type = bytes.first().copied(),
                                "first binary frame received",
                            );
                        }
                        if bytes.first().copied() == Some(FrameType::Clipboard as u8) {
                            handle_clipboard_chunk(
                                &bytes,
                                clipboard_policy,
                                clipboard_reassembler.as_mut(),
                                &clipboard,
                            );
                            continue;
                        }
                        if bytes.first().copied() == Some(FrameType::UsbBridgeUrbSubmit as u8) {
                            #[cfg(feature = "native-tablet")]
                            {
                                if usb_devices.is_empty() && !usb_devices.per_device() {
                                    return Err(ConnectSmokeError::TransportUnavailable(
                                        "host sent a Hard USB URB without a captured responder"
                                            .to_owned(),
                                    ));
                                }
                                let (header, payload) =
                                    arcen_protocol::decode_usb_urb_submit(&bytes).map_err(|error| {
                                        ConnectSmokeError::TransportUnavailable(format!(
                                            "Hard USB submit frame is invalid: {error:?}"
                                        ))
                                    })?;
                                let reply = match usb_devices.submit(header, payload).await {
                                    Ok(Some(crate::runtime::usb::UsbSubmitResult::Immediate(completion))) => {
                                        Some(completion)
                                    }
                                    Ok(Some(crate::runtime::usb::UsbSubmitResult::Pending)) => None,
                                    // A device given back: the Pier's
                                    // request ends at once.
                                    Ok(None) => crate::runtime::usb::disconnected_completion(
                                        header.generation,
                                        header.urb_id,
                                    ),
                                    Err(failure)
                                        if failure.handle
                                            == arcen_protocol::messages::HELLO_USB_DEVICE =>
                                    {
                                        return Err(ConnectSmokeError::TransportUnavailable(format!(
                                            "Hard USB submit failed: {}",
                                            failure.reason
                                        )));
                                    }
                                    Err(failure) => {
                                        if let Some(completion) =
                                            crate::runtime::usb::disconnected_completion(
                                                header.generation,
                                                header.urb_id,
                                            )
                                        {
                                            queue_usb_terminal(
                                                &mut bulk_pending,
                                                Message::Binary(completion),
                                            );
                                        }
                                        if let Some((record, responder)) =
                                            usb_devices.detach(failure.handle, &failure.reason)
                                        {
                                            tracing::warn!(
                                                target: crate::log_target::USB,
                                                handle = failure.handle,
                                                reason = %failure.reason,
                                                "a forwarded device failed; it alone stops",
                                            );
                                            usb_shutdown_jobs.schedule(responder);
                                            if let Some(message) = record.as_ref().and_then(usb_record) {
                                                queue_usb_terminal(&mut bulk_pending, message);
                                            }
                                        }
                                        None
                                    }
                                };
                                if let Some(completion) = reply {
                                    let handle = usb_devices.handle_for_generation(header.generation);
                                    send_usb_completion(
                                        &workers.bulk_out,
                                        &mut bulk_pending,
                                        completion,
                                        handle,
                                        &mut usb_devices,
                                        &mut usb_shutdown_jobs,
                                        &cancellation,
                                    )
                                    ?;
                                }
                                continue;
                            }
                            #[cfg(not(feature = "native-tablet"))]
                            {
                                return Err(ConnectSmokeError::TransportUnavailable(
                                    "host sent a Hard USB URB to a Deck without native-tablet"
                                        .to_owned(),
                                ));
                            }
                        }
                        if bytes.first().copied() == Some(FrameType::UsbBridgeUrbCancel as u8) {
                            #[cfg(feature = "native-tablet")]
                            {
                                let (generation, urb_id) =
                                    arcen_protocol::decode_usb_urb_cancel(&bytes).map_err(|error| {
                                        ConnectSmokeError::TransportUnavailable(format!(
                                            "Hard USB cancel frame is invalid: {error:?}"
                                        ))
                                    })?;
                                if usb_devices.is_empty() && !usb_devices.per_device() {
                                    return Err(ConnectSmokeError::TransportUnavailable(
                                        "host cancelled a Hard USB URB without a captured responder"
                                            .to_owned(),
                                    ));
                                }
                                // `None` means the device will deliver the
                                // terminal completion asynchronously, or is
                                // gone.
                                let completion = match usb_devices.cancel(generation, urb_id).await {
                                    Ok(completion) => completion,
                                    Err(failure)
                                        if failure.handle
                                            == arcen_protocol::messages::HELLO_USB_DEVICE =>
                                    {
                                        return Err(ConnectSmokeError::TransportUnavailable(format!(
                                            "Hard USB cancellation failed: {}",
                                            failure.reason
                                        )));
                                    }
                                    Err(failure) => {
                                        if let Some((record, responder)) =
                                            usb_devices.detach(failure.handle, &failure.reason)
                                        {
                                            usb_shutdown_jobs.schedule(responder);
                                            if let Some(message) = record.as_ref().and_then(usb_record) {
                                                queue_usb_terminal(&mut bulk_pending, message);
                                            }
                                        }
                                        None
                                    }
                                };
                                if let Some(completion) = completion {
                                    let handle = usb_devices.handle_for_generation(generation);
                                    send_usb_completion(
                                        &workers.bulk_out,
                                        &mut bulk_pending,
                                        completion,
                                        handle,
                                        &mut usb_devices,
                                        &mut usb_shutdown_jobs,
                                        &cancellation,
                                    )
                                    ?;
                                }
                            }
                            continue;
                        }
                        match media.enqueue_bytes(&bytes) {
                            Ok(outcome) if outcome.notify => {
                                let _ = tx.send(SessionEvent::MediaReady);
                            }
                            Ok(_) => {}
                            Err(error) => {
                                let message = format!("{error:?}");
                                tracing::debug!(
                                    target: crate::log_target::TRANSPORT,
                                    ?error,
                                    "discarded malformed media packet",
                                );
                                if media.record_malformed(&bytes, message).notify {
                                    let _ = tx.send(SessionEvent::MediaReady);
                                }
                            }
                        }
                    }
                    Message::Close(frame) => return Ok(SessionEnd::host_closed(frame.as_ref())),
                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
                }
            }
            () = clipboard.outbound_notified() => {}
            result = clipboard_send_turn(&clipboard, &workers.bulk_out, &cancellation),
                if clipboard_policy.is_some() && clipboard.has_outbound_work() && bulk_pending.is_empty() => {
                if cancellation.is_closed() {
                    return Ok(SessionEnd::manual());
                }
                if let Err(error) = result {
                    if workers.bulk_out.is_closed() {
                        disable_optional_bulk(&workers, &mut bulk_disabled, &mut bulk_pending, &clipboard, &mut usb_attach_queue, &mut usb_capture, &mut usb_devices, &mut usb_shutdown_jobs, &cancellation, &peer_events)?;
                    } else {
                        return Err(error);
                    }
                }
            }
            _ = canvas_tick.tick(), if canvas_requested => {
                let _ = tx.send(SessionEvent::CanvasTick);
            }
            _ = clipboard_expiry.tick() => {
                if let Some(reassembler) = clipboard_reassembler.as_mut() {
                    let _ = reassembler.expire(Instant::now());
                }
            }
            Some(hid_event) = hid_rx.recv(), if !bulk_disabled => {
                #[cfg(not(feature = "experimental-raw-hid"))]
                {
                    // `DisabledHidEventReceiver::recv` never resolves, so
                    // this arm is unreachable in default builds; the
                    // `Infallible` type makes that provable at compile time.
                    let _: std::convert::Infallible = hid_event;
                    unreachable!("raw-HID capture is compiled out of this build");
                }
                #[cfg(feature = "experimental-raw-hid")]
                {
                use crate::runtime::raw_hid::HidEvent;
                use arcen_protocol::{
                    encode_hid_device_added, encode_hid_device_removed, encode_hid_report,
                    HidDeviceAddedHeader,
                };
                let affected_device = match &hid_event {
                    HidEvent::DeviceAdded { device_id, .. }
                    | HidEvent::DeviceRemoved { device_id }
                    | HidEvent::Report { device_id, .. } => Some(*device_id),
                    HidEvent::Error { device_id, .. } => *device_id,
                    HidEvent::PermissionGranted => None,
                };
                let frame = match hid_event {
                    HidEvent::DeviceAdded { device_id, vendor_id, product_id, descriptor } => {
                        hid_devices.insert(device_id, (vendor_id, product_id, 0, 0));
                        emit_hid_start(
                            &session_log_id,
                            event_identity(&options),
                            device_id,
                            vendor_id,
                            product_id,
                        );
                        encode_hid_device_added(
                            HidDeviceAddedHeader { device_id, vendor_id, product_id },
                            &descriptor,
                        )
                    }
                    HidEvent::DeviceRemoved { device_id } => {
                        if let Some((vendor_id, product_id, reports, errors)) =
                            hid_devices.remove(&device_id)
                        {
                            emit_hid_end(
                                &session_log_id,
                                event_identity(&options),
                                device_id,
                                vendor_id,
                                product_id,
                                reports,
                                errors,
                            );
                        }
                        encode_hid_device_removed(device_id).to_vec()
                    }
                    HidEvent::Report { device_id, data } => {
                        let Some((_, _, reports, _)) = hid_devices.get_mut(&device_id) else {
                            continue;
                        };
                        *reports = reports.saturating_add(1);
                        encode_hid_report(device_id, &data)
                    }
                    HidEvent::Error { device_id, reason_class } => {
                        if let Some(device_id) = device_id {
                            if let Some((_, _, _, errors)) = hid_devices.get_mut(&device_id) {
                                *errors = errors.saturating_add(1);
                            }
                        }
                        emit_hid_error(
                            &session_log_id,
                            event_identity(&options),
                            device_id,
                            reason_class,
                        );
                        continue;
                    }
                    HidEvent::PermissionGranted => {
                        emit_permission(
                            &session_log_id,
                            event_identity(&options),
                            LifecycleEventKind::PermissionGranted,
                            "input_monitoring",
                        );
                        continue;
                    }
                };
                if let Err(error) = send_bulk(
                    &workers.bulk_out,
                    &mut bulk_pending,
                    Message::Binary(frame),
                    &cancellation,
                ) {
                    if matches!(error, ConnectSmokeError::Timeout)
                        && let Some(device_id) = affected_device
                    {
                        if let Some((vendor_id, product_id, reports, errors)) =
                            hid_devices.remove(&device_id)
                        {
                            emit_hid_end(
                                &session_log_id,
                                event_identity(&options),
                                device_id,
                                vendor_id,
                                product_id,
                                reports,
                                errors,
                            );
                            queue_usb_terminal(
                                &mut bulk_pending,
                                Message::Binary(encode_hid_device_removed(device_id).to_vec()),
                            );
                        }
                        peer_events.send_latest(SessionEvent::ConnectionStatusHint(Some(
                            "An optional HID device stopped: its bulk stream is full".to_owned(),
                        )));
                        continue;
                    }
                    emit_hid_error(
                        &session_log_id,
                        event_identity(&options),
                        None,
                        "wire_error",
                    );
                    return Err(error);
                }
                }
            }
            frame = next_microphone_frame(&mut microphone) => {
                let frame = match frame {
                    Ok(Some(frame)) => frame,
                    Ok(None) => {
                        let generation = microphone.as_ref().map(|runtime| runtime.generation);
                        tracing::warn!(
                            target: crate::log_target::AUDIO,
                            event = "mic_deck_capture_failure",
                            sid = %session_log_id,
                            generation = ?generation,
                            reason = "capture_ended",
                            "microphone capture ended unexpectedly",
                        );
                        if let Some(runtime) = microphone.take() {
                            stop_microphone_runtime(
                                runtime,
                                Some(cancellation.cleanup_deadline()),
                                "capture_ended",
                            )
                            .await;
                        }
                        let _ = tx.send(SessionEvent::MicrophoneActive(false));
                        if let Some(generation) = generation {
                            send_bounded(
                                &mut ws,
                                microphone_stop_message(
                                    generation,
                                    MicrophoneStreamReason::CaptureFailure,
                                )?,
                                &cancellation,
                                &mut close_receiver,
                            )
                            .await?;
                        }
                        continue;
                    }
                    Err(error) => {
                        let generation = microphone.as_ref().map(|runtime| runtime.generation);
                        tracing::warn!(
                            target: crate::log_target::AUDIO,
                            event = "mic_deck_capture_failure",
                            sid = %session_log_id,
                            generation = ?generation,
                            reason = ?error,
                            ?error,
                            "microphone capture failed",
                        );
                        if let Some(runtime) = microphone.take() {
                            stop_microphone_runtime(
                                runtime,
                                Some(cancellation.cleanup_deadline()),
                                "capture_failure",
                            )
                            .await;
                        }
                        let _ = tx.send(SessionEvent::MicrophoneActive(false));
                        if let Some(generation) = generation {
                            send_bounded(
                                &mut ws,
                                microphone_stop_message(
                                    generation,
                                    MicrophoneStreamReason::CaptureFailure,
                                )?,
                                &cancellation,
                                &mut close_receiver,
                            )
                            .await?;
                        }
                        continue;
                    }
                };
                if cancellation.is_closed() {
                    return Ok(SessionEnd::manual());
                }
                let mut frame = frame;
                let encoded = microphone
                    .as_mut()
                    .ok_or(ConnectSmokeError::Microphone("runtime disappeared"))?
                    .encode(&frame);
                frame.zeroize();
                match encoded {
                    Ok(encoded) => {
                        let encoded_bytes = encoded.len();
                        arcen_protocol::decode_microphone_frame(&encoded).map_err(|_| {
                            ConnectSmokeError::Microphone("invalid microphone wire frame")
                        })?;
                        // The microphone has its own lane: a full queue drops
                        // this frame (the Pier conceals it); this loop never
                        // waits on the lane.
                        match microphone_lane
                            .send(&lanes, bytes::Bytes::copy_from_slice(&encoded))
                            .await
                        {
                            Ok(arcen_transport::quic::LaneWriteOutcome::DroppedFull) => {
                                if let Some(runtime) = microphone.as_mut() {
                                    runtime.record_transport_timeout();
                                }
                            }
                            Ok(_) => {
                                if let Some(runtime) = microphone.as_mut() {
                                    runtime.record_sent(encoded_bytes);
                                }
                            }
                            Err(arcen_transport::quic::LaneTerminal::Disabled(_)) => {
                                let generation =
                                    microphone.as_ref().map(|runtime| runtime.generation);
                                tracing::warn!(
                                    target: crate::log_target::AUDIO,
                                    event = "mic_deck_capture_failure",
                                    sid = %session_log_id,
                                    generation = ?generation,
                                    reason = "lane_unavailable",
                                    "microphone lane exhausted its recovery; microphone stopped",
                                );
                                if let Some(runtime) = microphone.take() {
                                    stop_microphone_runtime(
                                        runtime,
                                        Some(cancellation.cleanup_deadline()),
                                        "lane_unavailable",
                                    )
                                    .await;
                                }
                                let _ = tx.send(SessionEvent::MicrophoneActive(false));
                                if let Some(generation) = generation {
                                    send_bounded(
                                        &mut ws,
                                        microphone_stop_message(
                                            generation,
                                            MicrophoneStreamReason::CaptureFailure,
                                        )?,
                                        &cancellation,
                                        &mut close_receiver,
                                    )
                                    .await?;
                                }
                            }
                            Err(terminal) => return Err(lane_terminal_error(Some(terminal))),
                        }
                    }
                    Err(error) => {
                    let generation = microphone.as_ref().map(|runtime| runtime.generation);
                    tracing::warn!(
                            target: crate::log_target::AUDIO,
                            event = "mic_deck_capture_failure",
                            sid = %session_log_id,
                            generation = ?generation,
                            reason = "encode_failure",
                            %error,
                            "microphone encoding failed",
                        );
                    if let Some(runtime) = microphone.take() {
                        stop_microphone_runtime(
                            runtime,
                            Some(cancellation.cleanup_deadline()),
                            "encode_failure",
                        )
                        .await;
                    }
                    let _ = tx.send(SessionEvent::MicrophoneActive(false));
                        if let Some(generation) = generation {
                            send_bounded(
                                &mut ws,
                                microphone_stop_message(
                                    generation,
                                    MicrophoneStreamReason::CaptureFailure,
                                )?,
                                &cancellation,
                                &mut close_receiver,
                            )
                            .await?;
                        }
                    }
                }
            }
            started = next_microphone_start(&mut microphone_start) => {
                let generation = microphone_start.as_ref().map(|pending| pending.generation);
                match started {
                    Some(Ok(runtime)) => {
                        let activation = activate_microphone_if_open(
                            &cancellation.capture,
                            &mut microphone,
                            runtime,
                            || {
                                let _ = tx.send(SessionEvent::MicrophoneActive(true));
                                tracing::info!(
                                    target: crate::log_target::AUDIO,
                                    event = "mic_deck_permission",
                                    sid = %session_log_id,
                                    generation = ?generation,
                                    result = "granted",
                                    "Deck microphone permission accepted"
                                );
                                tracing::info!(
                                    target: crate::log_target::AUDIO,
                                    event = "mic_deck_capture_active",
                                    sid = %session_log_id,
                                    generation = ?generation,
                                    sample_rate_hz = 48_000u32,
                                    channels = 1u8,
                                    frame_duration_ms = 20u16,
                                    "Deck microphone capture active"
                                );
                            },
                        );
                        microphone_start = None;
                        if let Err(runtime) = activation {
                            stop_microphone_runtime(
                                runtime,
                                Some(cancellation.close_deadline()),
                                "session_cancelled",
                            )
                            .await;
                            return Ok(SessionEnd::manual());
                        }
                    }
                    Some(Err(MicrophoneStartFailure::Channel(reason, error))) => {
                        microphone = None;
                        let _ = tx.send(SessionEvent::MicrophoneActive(false));
                        tracing::warn!(
                            target: crate::log_target::AUDIO,
                            event = "mic_deck_capture_failure",
                            sid = %session_log_id,
                            generation = ?generation,
                            reason = ?reason,
                            error,
                            "microphone capture did not start",
                        );
                        if reason == MicrophoneStreamReason::PermissionDenied {
                            tracing::warn!(
                                target: crate::log_target::AUDIO,
                                event = "mic_deck_permission",
                                sid = %session_log_id,
                                generation = ?generation,
                                result = "denied",
                                "Deck microphone permission denied"
                            );
                        }
                        if let Some(pending) = microphone_start.as_ref() {
                            pending.log_terminal_summary("startup_failure");
                        }
                        microphone_start = None;
                        if let Some(generation) = generation {
                            send_bounded(
                                &mut ws,
                                microphone_stop_message(generation, reason)?,
                                &cancellation,
                                &mut close_receiver,
                            )
                            .await?;
                        }
                    }
                    Some(Err(MicrophoneStartFailure::Protocol(error))) => {
                        tracing::warn!(
                            target: crate::log_target::AUDIO,
                            event = "mic_deck_capture_failure",
                            sid = %session_log_id,
                            generation = ?generation,
                            reason = "protocol",
                            "microphone startup protocol failed",
                        );
                        if let Some(pending) = microphone_start.as_ref() {
                            pending.log_terminal_summary("startup_protocol_failure");
                        }
                        microphone_start = None;
                        return Err(ConnectSmokeError::Microphone(error));
                    }
                    None => {
                        microphone_start = None;
                        microphone = None;
                        let _ = tx.send(SessionEvent::MicrophoneActive(false));
                    }
                }
            }
        }
      }
    }
    .await;
    drop(workers);
    let keep = devices_wait_after(&outcome, cancellation.closed.load(Ordering::Acquire));
    let close_deadline = cancellation.close_deadline();
    let microphone_stop_reason = microphone_teardown_reason(&outcome);
    cancellation.close();
    stop_microphone_capture(
        &mut microphone,
        &mut microphone_start,
        Some(close_deadline),
        microphone_stop_reason,
    )
    .await;
    let _ = tx.send(SessionEvent::MicrophoneActive(false));
    close_bounded(&mut ws, close_deadline).await;

    #[cfg(feature = "experimental-raw-hid")]
    for (device_id, (vendor_id, product_id, reports, errors)) in hid_devices.drain() {
        emit_hid_end(
            &session_log_id,
            event_identity(&options),
            device_id,
            vendor_id,
            product_id,
            reports,
            errors,
        );
    }
    // A lost connection keeps the devices that can wait for the next one
    // (the shell gives them back when it stops retrying); a disconnect gives
    // every one back.
    for responder in usb_devices.take_all() {
        if keep {
            crate::runtime::usb::hold_or_release_bounded(responder, usb_hold_epoch, close_deadline)
                .await;
        } else {
            usb_shutdown_jobs.schedule(responder);
        }
    }
    usb_shutdown_jobs.finish(close_deadline).await;
    match outcome {
        Err(ConnectSmokeError::SessionClosed) => Ok(SessionEnd::manual()),
        other => other,
    }
}

pub(super) async fn open_websocket(
    options: &ConnectOptions,
    status_tx: Option<&PeerEventSender>,
    session_log_id: &CorrelationId,
) -> Result<(DirectSessionSocket, Url, ClientFsm), ConnectSmokeError> {
    let transport = resolve_transport(options)
        .map_err(|message| ConnectSmokeError::TransportUnavailable(message.to_string()))?;
    let uri = match transport {
        DirectTransportKind::Quic => {
            Url::parse(&format!("quic://{}:{}", options.host, options.port))?
        }
    };
    let mut fsm = ClientFsm::new();
    let _ = fsm.send(ClientEvent::ConnectRequested);
    tracing::info!(
        target: crate::log_target::TRANSPORT,
        uri = %uri,
        transport = transport.label(),
        tls = options.use_tls || transport == DirectTransportKind::Quic,
        timeout_ms = options.timeout.as_millis() as u64,
        "opening direct session transport",
    );

    let connection = match transport {
        DirectTransportKind::Quic => open_quic_socket(options, status_tx, Some(session_log_id))
            .await
            .map(DirectSessionSocket::Quic),
    };
    let socket = connection.map_err(|error| map_captured_certificate_error(options, error))?;
    let _ = fsm.send(ClientEvent::TlsOk);
    tracing::info!(
        target: crate::log_target::TRANSPORT,
        transport = transport.label(),
        tls = options.use_tls || transport == DirectTransportKind::Quic,
        "direct session transport connected",
    );
    Ok((socket, uri, fsm))
}

fn map_captured_certificate_error(
    options: &ConnectOptions,
    error: ConnectSmokeError,
) -> ConnectSmokeError {
    if is_tofu_capture_reject_message(&error.to_string())
        && let Some(info) = options.tls.take_captured_certificate()
    {
        return ConnectSmokeError::CertificateUntrusted(info);
    }
    error
}

async fn open_quic_socket(
    options: &ConnectOptions,
    status_tx: Option<&PeerEventSender>,
    session_log_id: Option<&CorrelationId>,
) -> Result<DirectQuicSocket, ConnectSmokeError> {
    // Lane refusals, failures and starvation reach the Deck's own log under
    // its session id (ADR 0014 section 8).
    let lane_sink = session_log_id
        .zip(crate::logging::handle())
        .map(|(sid, handle)| {
            Arc::new(arcen_transport::quic::ObservabilityLaneSink::new(
                handle,
                arcen_observability::LifecycleContext {
                    sid: sid.clone(),
                    user: None,
                    host: None,
                    peer_addr: None,
                    health_state: None,
                },
            )) as Arc<dyn arcen_transport::quic::LaneTelemetrySink>
        });
    // The TLS configuration is built per attempt, below, so that each dialled
    // address captures into its own slot. Nothing shared is constructed here.
    let (dial_host, dial_port) = options
        .broker_route
        .as_ref()
        .map_or((options.host.as_str(), options.port), |route| {
            (route.host.as_str(), route.port)
        });
    let addresses = timeout(
        options.timeout,
        tokio::net::lookup_host((dial_host, dial_port)),
    )
    .await
    .map_err(|_| ConnectSmokeError::Timeout)?
    .map_err(WebSocketError::Io)?
    .collect::<Vec<SocketAddr>>();
    if addresses.is_empty() {
        return Err(ConnectSmokeError::WebSocket(WebSocketError::Io(
            std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                "QUIC host resolved to no addresses",
            ),
        )));
    }

    let mut probe_book = AdvisoryProbeBook::new(&addresses);
    let mut last_error = None;
    // A pinned host that presented another certificate. Another address may
    // still present the pinned one, so this is reported only if none does.
    let mut changed_identity = None;
    let mut attempts = FuturesUnordered::new();
    let mut probes = FuturesUnordered::new();
    for remote_addr in addresses.iter().copied() {
        if let Some(delay) = probe_book.next_delay(remote_addr, Duration::ZERO) {
            probes.push(scheduled_udp_reachability_probe(remote_addr, delay));
        }
        let bind_addr = if remote_addr.is_ipv4() {
            SocketAddr::from(([0, 0, 0, 0], 0))
        } else {
            SocketAddr::from(([0_u16; 8], 0))
        };
        let endpoint = match deck_quic_endpoint(bind_addr) {
            Ok(endpoint) => endpoint,
            Err(error) => {
                last_error = Some(ConnectSmokeError::WebSocket(WebSocketError::Io(error)));
                continue;
            }
        };
        // Every address for this hostname is dialled concurrently. Give each
        // attempt a capture slot of its own: sharing one meant the last
        // certificate written won, so the fingerprint offered to the user was
        // not necessarily the one belonging to the connection whose error was
        // returned. An attacker who can get one extra address into the answer —
        // an added record, a spoofed mDNS reply, an owned IPv6 path — could win
        // that race and have their certificate shown under the real hostname.
        let attempt_tls = options.tls.with_private_capture_slot();
        let attempt_config = match attempt_tls
            .quic_rustls_config(DIRECT_QUIC_ALPN_PROTOCOL)
            .map_err(ConnectSmokeError::Tls)
            .and_then(|rustls_config| {
                arcen_transport::quic::client_crypto(rustls_config).map_err(|error| {
                    ConnectSmokeError::TransportUnavailable(format!(
                        "QUIC TLS configuration is unavailable: {error}"
                    ))
                })
            }) {
            Ok(crypto) => {
                let mut config = quinn::ClientConfig::new(Arc::new(crypto));
                // Grants the Pier the lanes it opens (video, audio) plus one
                // replacement each (ADR 0014).
                config.transport_config(lane_transport_config_arc(
                    &BoundedTransportPolicy::default(),
                    arcen_protocol::lanes::LaneEndpoint::Deck,
                ));
                config
            }
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        let lane_sink = lane_sink.clone();
        attempts.push(async move {
            let outcome = connect_session_lanes(
                DirectQuicDialParams {
                    endpoint: endpoint.clone(),
                    client_config: attempt_config,
                    remote_addr,
                    server_name: options.host.as_str(),
                },
                match lane_sink {
                    Some(sink) => LaneRuntimeConfig::new(arcen_protocol::lanes::LaneEndpoint::Deck)
                        .with_telemetry(sink),
                    None => LaneRuntimeConfig::new(arcen_protocol::lanes::LaneEndpoint::Deck),
                },
            )
            .await
            .map(|(lanes, control)| {
                crate::runtime::lanes::DeckLaneSocket::new(
                    SessionLaneSocket::new(lanes, control),
                    endpoint,
                )
            });
            (outcome, attempt_tls, remote_addr)
        });
    }

    let started = Instant::now();
    let deadline = started + options.timeout;
    // No queued attempt means every candidate failed during local setup; the
    // advisory probes alone must not turn that error into a timeout.
    while !attempts.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // No address presented the pinned certificate in time: a change
            // one did present is the answer, not the silent one's timeout.
            if let Some(info) = changed_identity {
                return Err(ConnectSmokeError::CertificateChanged(info));
            }
            return Err(probe_book.timeout_failure().map_or(
                ConnectSmokeError::Timeout,
                ConnectSmokeError::NetworkReachability,
            ));
        }
        tokio::select! {
            attempt = attempts.next(), if !attempts.is_empty() => {
                match attempt {
                    Some((Ok(socket), _attempt_tls, _remote_addr)) => {
                        tracing::debug!(
                            target: crate::log_target::TRANSPORT,
                            remote_addr = %socket.lanes().connection().remote_address(),
                            "QUIC TLS handshake and control lane completed",
                        );
                        publish_reachability_hint(status_tx, None);
                        return Ok(socket);
                    }
                    Some((Err(error), attempt_tls, remote_addr)) => {
                        let mapped = explain_untrusted_issuer(
                            lane_setup_error(error),
                            &attempt_tls.mode,
                            &options.host,
                        );
                        if is_tofu_capture_reject_message(&mapped.to_string()) {
                            // Read the capture from the attempt that actually failed,
                            // and record which peer it was, so the user is approving a
                            // fingerprint whose origin the dialog can name.
                            if let Some(mut info) = attempt_tls.take_captured_certificate() {
                                info.peer_address = Some(remote_addr.to_string());
                                return Err(ConnectSmokeError::CertificateUntrusted(info));
                            }
                            return Err(mapped);
                        }
                        if is_tofu_pin_mismatch_message(&mapped.to_string())
                            && let Some(mut info) = attempt_tls.take_captured_certificate()
                        {
                            info.peer_address = Some(remote_addr.to_string());
                            format!("{}:{}", options.host, options.port)
                                .clone_into(&mut info.endpoint);
                            changed_identity = Some(info);
                        }
                        last_error = Some(mapped);
                    }
                    None => {}
                }
            }
            probe = probes.next(), if !probes.is_empty() => {
                if let Some((remote_addr, failure)) = probe {
                    if let Some(failure) = failure {
                        tracing::debug!(
                            target: crate::log_target::TRANSPORT,
                            %remote_addr,
                            errno = failure.os_code,
                            reason_class = failure.reason_class(),
                            network_scope = failure.scope.as_str(),
                            "QUIC UDP advisory probe reported unreachable"
                        );
                    }
                    probe_book.record_probe(remote_addr, failure);
                    publish_reachability_hint(status_tx, probe_book.status_hint());
                    if let Some(delay) = probe_book.next_delay(remote_addr, started.elapsed()) {
                        probes.push(scheduled_udp_reachability_probe(remote_addr, delay));
                    }
                }
            }
            () = tokio::time::sleep(remaining) => {
                if let Some(info) = changed_identity {
                    return Err(ConnectSmokeError::CertificateChanged(info));
                }
                return Err(probe_book
                    .timeout_failure()
                    .map_or(ConnectSmokeError::Timeout, ConnectSmokeError::NetworkReachability));
            }
            else => break,
        }
    }

    if let Some(info) = changed_identity {
        return Err(ConnectSmokeError::CertificateChanged(info));
    }
    Err(last_error.unwrap_or_else(|| {
        probe_book.timeout_failure().map_or_else(
            || {
                ConnectSmokeError::WebSocket(WebSocketError::Io(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "QUIC connection had no usable remote address",
                )))
            },
            ConnectSmokeError::NetworkReachability,
        )
    }))
}

fn publish_reachability_hint(status_tx: Option<&PeerEventSender>, hint: Option<String>) {
    if let Some(events) = status_tx {
        events.send_latest(SessionEvent::ConnectionStatusHint(hint));
    }
}

async fn scheduled_udp_reachability_probe(
    remote_addr: SocketAddr,
    delay: Duration,
) -> (SocketAddr, Option<ReachabilityFailure>) {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    (remote_addr, udp_reachability_probe(remote_addr).await)
}

async fn udp_reachability_probe(remote_addr: SocketAddr) -> Option<ReachabilityFailure> {
    let bind_addr = if remote_addr.is_ipv4() {
        SocketAddr::from(([0, 0, 0, 0], 0))
    } else {
        SocketAddr::from(([0_u16; 8], 0))
    };
    let socket = match tokio::net::UdpSocket::bind(bind_addr).await {
        Ok(socket) => socket,
        Err(error) => {
            tracing::debug!(
                target: crate::log_target::TRANSPORT,
                %error,
                "QUIC UDP advisory probe bind failed; ignoring probe"
            );
            return None;
        }
    };
    if let Err(error) = socket.connect(remote_addr).await {
        return classify_reachability_error(&error, remote_addr);
    }
    if let Err(error) = socket.send(&[]).await {
        return classify_reachability_error(&error, remote_addr);
    }
    None
}

#[derive(Debug, Clone)]
struct AddressProbeEvidence {
    next_probe: usize,
    last_failure: Option<ReachabilityFailure>,
}

impl AddressProbeEvidence {
    const fn new() -> Self {
        Self {
            next_probe: 0,
            last_failure: None,
        }
    }
}

#[derive(Debug, Clone)]
struct AdvisoryProbeBook {
    addresses: BTreeMap<SocketAddr, AddressProbeEvidence>,
}

impl AdvisoryProbeBook {
    const PROBE_DELAYS: [Duration; 4] = [
        Duration::from_millis(0),
        Duration::from_secs(1),
        Duration::from_millis(2_500),
        Duration::from_secs(5),
    ];

    fn new(addresses: &[SocketAddr]) -> Self {
        Self {
            addresses: addresses
                .iter()
                .copied()
                .filter(|address| should_preflight_local_network(address.ip()))
                .map(|address| (address, AddressProbeEvidence::new()))
                .collect(),
        }
    }

    fn next_delay(&self, address: SocketAddr, elapsed: Duration) -> Option<Duration> {
        let evidence = self.addresses.get(&address)?;
        let target = Self::PROBE_DELAYS.get(evidence.next_probe).copied()?;
        Some(target.saturating_sub(elapsed))
    }

    fn record_probe(&mut self, address: SocketAddr, failure: Option<ReachabilityFailure>) {
        let Some(evidence) = self.addresses.get_mut(&address) else {
            return;
        };
        evidence.next_probe = evidence.next_probe.saturating_add(1);
        evidence.last_failure = failure;
    }

    fn status_hint(&self) -> Option<String> {
        self.timeout_failure()
            .map(|failure| failure.user_message().to_owned())
    }

    fn timeout_failure(&self) -> Option<ReachabilityFailure> {
        self.addresses
            .values()
            .filter_map(|evidence| evidence.last_failure)
            .fold(None, prefer_failure)
    }

    #[cfg(test)]
    fn probed_addresses(&self) -> Vec<SocketAddr> {
        self.addresses.keys().copied().collect()
    }
}
fn prefer_failure(
    current: Option<ReachabilityFailure>,
    candidate: ReachabilityFailure,
) -> Option<ReachabilityFailure> {
    match current {
        Some(current) if current.scope == candidate.scope => Some(current),
        _ => Some(candidate),
    }
}

/// Receive buffer the Deck asks for on its QUIC socket when
/// `ARCEN_QUIC_RECV_BUFFER_BYTES` is unset or not a number (lab knob; `0`
/// keeps the operating system's default).
const DECK_QUIC_RECV_BUFFER_DEFAULT: usize = 0;

/// The Deck's QUIC client endpoint: `quinn::Endpoint::client` with the
/// socket's receive buffer sized from `ARCEN_QUIC_RECV_BUFFER_BYTES`, and
/// the buffers and offloads the socket really has logged once.
fn deck_quic_endpoint(bind_addr: SocketAddr) -> std::io::Result<quinn::Endpoint> {
    let socket = std::net::UdpSocket::bind(bind_addr)?;
    let state = quinn::udp::UdpSocketState::new((&socket).into())?;
    let wanted = std::env::var("ARCEN_QUIC_RECV_BUFFER_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DECK_QUIC_RECV_BUFFER_DEFAULT);
    let set = if wanted > 0 {
        state
            .set_recv_buffer_size((&socket).into(), wanted)
            .map_err(|error| error.to_string())
    } else {
        Ok(())
    };
    tracing::info!(
        target: crate::log_target::TRANSPORT,
        recv_buffer_wanted = wanted,
        recv_buffer_set = ?set,
        recv_buffer_bytes = state.recv_buffer_size((&socket).into()).unwrap_or(0),
        send_buffer_bytes = state.send_buffer_size((&socket).into()).unwrap_or(0),
        max_gso_segments = state.max_gso_segments(),
        gro_segments = state.gro_segments(),
        "Deck QUIC socket",
    );
    let runtime = quinn::default_runtime()
        .ok_or_else(|| std::io::Error::other("no async runtime for the QUIC endpoint"))?;
    quinn::Endpoint::new(quinn::EndpointConfig::default(), None, socket, runtime)
}

#[cfg(test)]
fn synthetic_reachability_error(
    kind: std::io::ErrorKind,
    os_code: Option<i32>,
    remote_addr: SocketAddr,
) -> Option<ConnectSmokeError> {
    let error = match os_code {
        Some(code) => std::io::Error::from_raw_os_error(code),
        None => std::io::Error::from(kind),
    };
    classify_reachability_error(&error, remote_addr).map(ConnectSmokeError::NetworkReachability)
}

/// Maps a lane-carrier setup failure: a peer on another transport layout is
/// reported with the shared "update the Deck and the Pier" message.
fn lane_setup_error(error: SessionLaneSetupError) -> ConnectSmokeError {
    match error {
        SessionLaneSetupError::Connect(error) => quic_connect_error(error),
        SessionLaneSetupError::Mismatch(mismatch) => {
            ConnectSmokeError::TransportUnavailable(mismatch.message())
        }
        other => ConnectSmokeError::TransportUnavailable(other.to_string()),
    }
}

/// Maps every [`QuicTransportError`] variant to a typed, user-safe
/// [`ConnectSmokeError`], matched exhaustively (no wildcard arm) so that a
/// future transport-foundation addition fails this crate's build instead of
/// silently falling through to a generic bucket.
///
/// Classification follows the same shape as the connection failures already
/// handled here:
/// - Timeouts (`EstablishmentTimedOut`, `MonitorStreamTimedOut`) both surface
///   as [`ConnectSmokeError::Timeout`], which `classify_disconnect` already
///   treats as a transient, retryable outcome.
/// - Preface/protocol violations (`DirectPreface`, `MonitorPreface`) and the
///   other non-TLS, non-auth transport failures below all surface as an
///   opaque [`ConnectSmokeError::WebSocket`] IO error carrying only this
///   error's own `Display` text (already free of connection secrets),
///   which `classify_disconnect` treats as a terminal protocol failure --
///   consistent whether the rejected preface belonged to the primary
///   connection stream or a direct-monitor stream.
fn quic_connect_error(error: QuicTransportError) -> ConnectSmokeError {
    let message = error.to_string();
    if is_tofu_capture_reject_message(&message) {
        return ConnectSmokeError::TlsIdentity(TOFU_CAPTURE_REJECT_ERROR.to_string());
    }
    if is_tofu_pin_mismatch_message(&message) {
        return ConnectSmokeError::TlsIdentity(TOFU_PIN_MISMATCH_ERROR.to_string());
    }
    match error {
        QuicTransportError::Endpoint(error) => {
            ConnectSmokeError::WebSocket(WebSocketError::Io(error))
        }
        QuicTransportError::Connection(error)
            if arcen_transport::quic::is_key_exchange_refusal(&error) =>
        {
            ConnectSmokeError::TransportUnavailable(
                arcen_transport::tls::DECK_NEEDS_NEWER_PIER_MESSAGE.to_owned(),
            )
        }
        QuicTransportError::Connection(error) => {
            let is_tls_error = matches!(
                &error,
                quinn::ConnectionError::TransportError(error)
                    if quic_transport_code_is_tls(error.code)
            );
            if is_tls_error {
                quic_tls_identity_error(message)
            } else {
                ConnectSmokeError::WebSocket(WebSocketError::Io(error.into()))
            }
        }
        QuicTransportError::EstablishmentTimedOut => ConnectSmokeError::Timeout,
        // The direct-monitor stream preface (Carrier B; not yet the product
        // default) has its own bounded accept/parse deadline, distinct from
        // the primary connection's `EstablishmentTimedOut`, but the same
        // typed, already-transient-classified outcome applies either way.
        QuicTransportError::MonitorStreamTimedOut => ConnectSmokeError::Timeout,
        QuicTransportError::Closed => ConnectSmokeError::SessionClosed,
        QuicTransportError::Connect(error) => ConnectSmokeError::TransportUnavailable(format!(
            "QUIC connection parameters are invalid: {error}"
        )),
        QuicTransportError::Contract(_)
        | QuicTransportError::DirectPreface
        // The peer's direct-monitor stream preface (Carrier B) was rejected
        // as malformed or carrying an invalid session id -- a protocol
        // violation exactly like `DirectPreface`, so it is classified and
        // messaged identically (the specific reason is preserved in
        // `message` via this error's own `Display`).
        | QuicTransportError::MonitorPreface(_)
        | QuicTransportError::StreamWrite(_)
        | QuicTransportError::StreamRead(_)
        | QuicTransportError::DatagramSend(_)
        | QuicTransportError::Handshake(_)
        | QuicTransportError::Unauthorized(_)
        | QuicTransportError::MissingPeerIdentity
        | QuicTransportError::OutboundQueueFull
        | QuicTransportError::InboundQueueFull => {
            ConnectSmokeError::WebSocket(WebSocketError::Io(std::io::Error::other(message)))
        }
    }
}

fn quic_transport_code_is_tls(code: quinn::TransportErrorCode) -> bool {
    (0x100..0x200).contains(&u64::from(code))
}

fn quic_tls_identity_error(message: String) -> ConnectSmokeError {
    ConnectSmokeError::TlsIdentity(message)
}

/// Security mode High trusts only the system's certificate authorities; a
/// host presenting a certificate none of them issued (an Arcen Pier's own
/// self-signed one) is refused in plain words, not as a handshake alert.
fn explain_untrusted_issuer(
    error: ConnectSmokeError,
    mode: &crate::runtime::tls::TlsTrustMode,
    host: &str,
) -> ConnectSmokeError {
    match error {
        ConnectSmokeError::TlsIdentity(message)
            if *mode == crate::runtime::tls::TlsTrustMode::SystemCa
                && message.contains("UnknownIssuer") =>
        {
            ConnectSmokeError::UntrustedIssuer(crate::runtime::tls::high_security_untrusted_issuer(
                host,
            ))
        }
        other => other,
    }
}

/// Additive multi-monitor-v1 negotiation applied to an in-progress
/// `AuthResponse`, isolated from `send_auth` so it is directly unit-testable
/// without a mock transport.
///
/// `options.multi_monitor_topology` is only populated (see
/// the macOS Deck's `ui::app::connect_options_with_stream_sizing_policy`) when the
/// local Displays setting is Match My Layout with more than one active
/// display; every other case (Primary Display Only, Windowed, or Match My
/// Layout with a single display) passes `response` through unchanged, exactly
/// preserving today's legacy `.with_displays()`-only behavior. When a
/// topology selection *is* present but the host's `AuthRequest` never
/// advertised (or advertised an insufficient) `multi_monitor_v1` offer, this
/// fails the connection attempt with
/// [`ConnectSmokeError::MultiMonitorUnsupported`] instead of `send_auth`
/// silently reporting only the primary display. A host that offers fewer
/// monitors than the Deck has is asked for its primary and the first others
/// in roster order, kept in roster order
/// ([`crate::runtime::multi_monitor::bound_to_offer`]); the returned
/// [`LayoutRequest`] still names every local monitor, so the served layout
/// is compared with the whole layout and the Deck's display note names the
/// monitors left out: a subset is served only when the Deck says so (ADR
/// 0009, amendment 2026-12-06). `None` when no sidecar is negotiated.
fn apply_multi_monitor_negotiation(
    response: AuthResponse,
    options: &ConnectOptions,
    auth_request: &AuthRequest,
) -> Result<(AuthResponse, Option<LayoutRequest>), ConnectSmokeError> {
    match &options.multi_monitor_topology {
        Some(selection) => crate::runtime::multi_monitor::negotiate_multi_monitor_v1(
            response,
            auth_request,
            selection,
        )
        .map(|negotiated| {
            (
                negotiated.response,
                Some(LayoutRequest::Monitors(negotiated.requested)),
            )
        })
        .map_err(|error| ConnectSmokeError::MultiMonitorUnsupported(error.to_string())),
        None => Ok((response, None)),
    }
}

async fn send_auth<S>(
    ws: &mut S,
    options: &ConnectOptions,
    auth_request: &AuthRequest,
    mut submission: AuthSubmission,
    session_log_id: &CorrelationId,
    session_auth: &SessionAuth,
    cancellation: Option<&SessionCancellation>,
    close_receiver: Option<&mut watch::Receiver<bool>>,
) -> Result<Option<LayoutRequest>, ConnectSmokeError>
where
    S: Sink<Message> + Unpin,
    S: crate::runtime::lanes::SecretSink,
    S::Error: Into<tokio_tungstenite::tungstenite::Error>,
{
    let mode = auth_request.auth_mode.as_deref().unwrap_or("local");
    let response = if mode == "none" {
        AuthResponse::none()
    } else if mode == "pam" || auth_request.auth_methods.iter().any(|m| m == "pam") {
        AuthResponse::pam(&submission.username, &submission.password)
    } else {
        AuthResponse::password(
            &submission.username,
            hash_password(&submission.password, &auth_request.challenge),
        )
    };
    let mut response = auth_response_with_metadata(response, options);
    response.session_log_id = Some(session_log_id.to_string());
    response.disclaimer_acceptance_sha256 =
        auth_request.disclaimer.as_deref().map(disclaimer_digest);
    let (negotiated, requested_layout) =
        apply_multi_monitor_negotiation(response, options, auth_request)?;
    response = apply_resume_opt_in(negotiated, auth_request, session_auth);
    response = response.with_account_switch_v1(options.account_switch.advertises());
    let layout = requested_layout.or_else(|| LayoutRequest::from_auth_response(&response));
    submission.clear_sensitive();
    if response.monitors.is_empty() {
        tracing::info!(
            target: crate::log_target::SESSION,
            "no client displays enumerated; host will use its default resolution",
        );
    } else {
        tracing::info!(
            target: crate::log_target::SESSION,
            count = response.monitors.len(),
            primary = %format!("{}x{}", response.screen_width, response.screen_height),
            mode = %response.displays_mode,
            exact_still_image = response.lossless_refine_v1.is_some(),
            canvas = response.canvas_v1.is_some(),
            "reporting client display layout to host",
        );
    }

    let json = Zeroizing::new(serde_json::to_string(&response)?);
    send_secret_setup(ws, json, cancellation, close_receiver).await?;
    Ok(layout)
}

fn apply_resume_opt_in(
    response: AuthResponse,
    auth_request: &AuthRequest,
    session_auth: &SessionAuth,
) -> AuthResponse {
    match session_auth {
        SessionAuth::InitialOptIn { holder_nonce } if auth_request.supports_resume() => {
            response.with_resume_requested(holder_nonce)
        }
        SessionAuth::Legacy | SessionAuth::InitialOptIn { .. } | SessionAuth::Resume(_) => response,
    }
}

/// Sends the credential-free resume `AuthResponse`.
///
/// Whenever `options.multi_monitor_topology` is `Some` (a negotiated
/// multi-monitor-v1 session), this reuses the exact same
/// [`apply_multi_monitor_negotiation`] pure function `send_auth` used on the
/// original attach, fed this resume attempt's own fresh `auth_request`
/// (carrying the host's current pre-auth multi-monitor-v1 offer). Since
/// [`apply_multi_monitor_negotiation`]'s embedded `multi_monitor_v1` sidecar
/// is a deterministic function of `options`'s frozen, already-UI-scaled
/// `multi_monitor_topology`/carriers and of the offer's rotations and
/// `max_monitors`, this reproduces a byte-equivalent
/// `AuthMultiMonitorRequestMsg` to the one sent on the original attach
/// whenever the resume meets the same offer, using the exact same frozen
/// `ConnectOptions` instance `drive_reconnect` already threads through
/// unchanged (`self.reconnect_options`'s own `credential_free_clone`). A
/// resume that meets a different offer may ask for a different set of
/// monitors; the host binds its grant to the whole request
/// (`arcen_protocol::served_layout::resume_request_digest`), so it refuses
/// that resume and the Deck signs in afresh, with a fresh decision (ADR
/// 0009, amendment 2026-12-06, 7).
///
/// If the resume's own `auth_request` no longer advertises a usable
/// multi-monitor-v1 offer (missing entirely, or now rejects the unchanged
/// local topology), this propagates
/// [`ConnectSmokeError::MultiMonitorUnsupported`] instead of ever falling
/// back to sending a bare/legacy (`multi_monitor_v1: None`) resume response --
/// which would silently downgrade an active multi-monitor session and desync
/// the host's own committed roster expectations. That error is not
/// `transient()` and is not one of `handle_connection_closed`'s specially
/// handled terminal reasons, so it already flows through the existing
/// `return_to_credentials()` fallback -- a clean resume failure that lands
/// the user back on the credentials screen for a fresh full authentication,
/// never a broken/ambiguous resumed session.
///
/// Legacy/single-monitor sessions (`options.multi_monitor_topology` is
/// `None`) are entirely unaffected: [`apply_multi_monitor_negotiation`]'s own
/// `None` branch passes `response` through completely unchanged, exactly
/// preserving today's resume behavior.
async fn send_resume_auth<S>(
    ws: &mut S,
    options: &ConnectOptions,
    session_auth: &SessionAuth,
    auth_request: &AuthRequest,
    session_log_id: &CorrelationId,
    cancellation: Option<&SessionCancellation>,
    close_receiver: Option<&mut watch::Receiver<bool>>,
) -> Result<Option<LayoutRequest>, ConnectSmokeError>
where
    S: Sink<Message> + Unpin,
    S: crate::runtime::lanes::SecretSink,
    S::Error: Into<tokio_tungstenite::tungstenite::Error>,
{
    let SessionAuth::Resume(attempt) = session_auth else {
        return Err(ConnectSmokeError::ResumeProtocol(
            "resume response requested for a non-resume handshake",
        ));
    };
    let mut response = auth_response_with_metadata(
        AuthResponse::resume(&attempt.holder_nonce, &attempt.grant),
        options,
    );
    let (negotiated, requested_layout) =
        apply_multi_monitor_negotiation(response, options, auth_request)?;
    response = negotiated;
    response.session_log_id = Some(session_log_id.to_string());
    tracing::info!(
        target: crate::log_target::SESSION,
        previous_sid = %attempt.previous_sid,
        "attempting credential-free session resume",
    );
    let json = Zeroizing::new(serde_json::to_string(&response)?);
    send_secret_setup(ws, json, cancellation, close_receiver).await?;
    Ok(requested_layout.or_else(|| LayoutRequest::from_auth_response(&response)))
}

#[allow(clippy::result_large_err)]
fn validate_resume_request(auth_request: &AuthRequest) -> Result<(), ConnectSmokeError> {
    if auth_request.disclaimer.is_some() {
        return Err(ConnectSmokeError::ResumeProtocol(
            "resume handshake unexpectedly required a disclaimer",
        ));
    }
    if !auth_request.supports_resume() {
        return Err(ConnectSmokeError::ResumeRejected {
            message: "host does not advertise session resume".to_string(),
            error_code: Some(ResumeErrorCode::Unsupported),
        });
    }
    Ok(())
}

#[allow(clippy::result_large_err)]
fn validate_authentication_result(
    auth: &SessionAuth,
    mut result: AuthResult,
    session_log_id: &CorrelationId,
) -> Result<Option<SessionAuthentication>, ConnectSmokeError> {
    if result.error_code.is_some() {
        if let Some(grant) = &mut result.resume_grant {
            grant.zeroize();
        }
        return Err(ConnectSmokeError::ResumeProtocol(
            "successful auth result carried a resume error code",
        ));
    }
    match auth {
        SessionAuth::Legacy => {
            if result.resumed {
                if let Some(grant) = &mut result.resume_grant {
                    grant.zeroize();
                }
                return Err(ConnectSmokeError::ResumeProtocol(
                    "legacy authentication unexpectedly reported a resumed session",
                ));
            }
            if let Some(grant) = &mut result.resume_grant {
                grant.zeroize();
            }
            Ok(None)
        }
        SessionAuth::InitialOptIn { .. } => {
            if result.resumed {
                if let Some(grant) = &mut result.resume_grant {
                    grant.zeroize();
                }
                return Err(ConnectSmokeError::ResumeProtocol(
                    "initial authentication unexpectedly reported a resumed session",
                ));
            }
            if result.resume_grant.as_deref() == Some("")
                && result.resume_window_secs.is_none_or(|window| window != 0)
            {
                if let Some(grant) = &mut result.resume_grant {
                    grant.zeroize();
                }
                return Err(ConnectSmokeError::ResumeProtocol(
                    "initial auth result carried an empty resume grant",
                ));
            }
            match (&result.resume_grant, result.resume_window_secs) {
                (Some(_), None) | (None, Some(1..=u32::MAX)) => {
                    if let Some(grant) = &mut result.resume_grant {
                        grant.zeroize();
                    }
                    return Err(ConnectSmokeError::ResumeProtocol(
                        "initial auth result had an incomplete resume grant/window pair",
                    ));
                }
                _ => {}
            }
            Ok(Some(SessionAuthentication {
                kind: AuthenticationKind::InitialOptIn,
                resume_grant: result.resume_grant.take(),
                resume_window: result
                    .resume_window_secs
                    .map(|seconds| Duration::from_secs(u64::from(seconds))),
                resumed: false,
                session_log_id: session_log_id.to_string(),
            }))
        }
        SessionAuth::Resume(_) => {
            if !result.resumed {
                if let Some(grant) = &mut result.resume_grant {
                    grant.zeroize();
                }
                return Err(ConnectSmokeError::ResumeProtocol(
                    "resume authentication did not report resumed=true",
                ));
            }
            if result.resume_grant.as_deref().is_none_or(str::is_empty)
                || result.resume_window_secs.is_none_or(|window| window == 0)
            {
                if let Some(grant) = &mut result.resume_grant {
                    grant.zeroize();
                }
                return Err(ConnectSmokeError::ResumeProtocol(
                    "resume authentication omitted the successor grant/window",
                ));
            }
            Ok(Some(SessionAuthentication {
                kind: AuthenticationKind::Resume,
                resume_grant: result.resume_grant.take(),
                resume_window: result
                    .resume_window_secs
                    .map(|seconds| Duration::from_secs(u64::from(seconds))),
                resumed: true,
                session_log_id: session_log_id.to_string(),
            }))
        }
    }
}

#[allow(clippy::result_large_err)]
fn validate_authentication_refresh(
    mut result: AuthResult,
    session_log_id: &CorrelationId,
) -> Result<SessionAuthentication, ConnectSmokeError> {
    const MAX_REFRESH_MESSAGE_CHARS: usize = 240;

    let valid = result.msg_type == AUTH_RESULT
        && result.success
        && !result.resumed
        && result.error_code.is_none()
        && result.message.chars().count() <= MAX_REFRESH_MESSAGE_CHARS
        && result
            .resume_grant
            .as_deref()
            .is_some_and(|grant| !grant.is_empty() && grant.len() <= MAX_RESUME_GRANT_BYTES)
        && result
            .resume_window_secs
            .is_some_and(|window| (1..=7_200).contains(&window));
    if !valid {
        if let Some(grant) = &mut result.resume_grant {
            grant.zeroize();
        }
        return Err(ConnectSmokeError::ResumeProtocol(
            "invalid in-band resume grant refresh",
        ));
    }

    Ok(SessionAuthentication {
        kind: AuthenticationKind::Refresh,
        resume_grant: result.resume_grant.take(),
        resume_window: result
            .resume_window_secs
            .map(|seconds| Duration::from_secs(u64::from(seconds))),
        resumed: false,
        session_log_id: session_log_id.to_string(),
    })
}

/// The UI's next answer during sign-in. A session message the UI queued
/// before the host accepted the sign-in (a health ping, a display update,
/// pen state) is not an answer: it is dropped, never read as declining the
/// sign-in. Sign-in can outlast such a message's interval (PAM, a same-user
/// liveness proof); declining then logged the user's desktop out.
async fn next_sign_in_answer(
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
) -> Result<SessionCommand, ConnectSmokeError> {
    let deadline = tokio::time::Instant::now() + AUTH_INTERACTION_TIMEOUT;
    loop {
        let command = tokio::time::timeout_at(deadline, commands.recv())
            .await
            .map_err(|_| ConnectSmokeError::Timeout)?
            .ok_or(ConnectSmokeError::AuthDeclined)?;
        match command {
            SessionCommand::Json(_)
            | SessionCommand::Binary(_)
            | SessionCommand::HardUsbPen(_)
            | SessionCommand::UsbDevice(_) => {
                tracing::debug!(
                    target: crate::log_target::TRANSPORT,
                    "session message queued before sign-in completed was dropped"
                );
            }
            answer => return Ok(answer),
        }
    }
}

async fn await_authentication_acceptance<S>(
    ws: &mut S,
    commands: &mut mpsc::UnboundedReceiver<SessionCommand>,
    cancellation: &SessionCancellation,
) -> Result<(), ConnectSmokeError>
where
    S: Sink<Message> + Unpin,
    S::Error: Into<tokio_tungstenite::tungstenite::Error>,
{
    match next_sign_in_answer(commands).await? {
        SessionCommand::AcceptAuthentication => Ok(()),
        SessionCommand::Close => {
            close_bounded(ws, cancellation.close_deadline()).await;
            Err(ConnectSmokeError::SessionClosed)
        }
        SessionCommand::DeclineDisclaimer
        | SessionCommand::SubmitAuth(_)
        | SessionCommand::AccountSwitch(_)
        | SessionCommand::Json(_)
        | SessionCommand::Binary(_)
        | SessionCommand::HardUsbPen(_)
        | SessionCommand::UsbDevice(_) => {
            close_bounded(ws, cancellation.cleanup_deadline()).await;
            Err(ConnectSmokeError::AuthDeclined)
        }
    }
}

/// The Deck draws host cursor images (`arcen_protocol::cursor`) as its
/// native cursor, so a host may report its cursor as images rather than
/// draw it into the video.
pub const DECK_DRAWS_CURSOR_IMAGES: bool = true;

/// The Deck draws its cursor where the host reports its pointer
/// (`arcen_protocol::cursor_position`) when the host pointer moves for a
/// reason the Deck did not cause, such as a USB-bridged tablet.
pub const DECK_FOLLOWS_HOST_POINTER: bool = true;

/// The Deck always asks for the automatic cursor (`cursor_automatic_v1`):
/// a host that knows it decides (cursor images: the Deck draws them; none:
/// the host draws the pointer into the video). The stored
/// `cursor_preference` still goes with it, unchanged, as the request a host
/// older than 0.20.7 serves, so a Host choice keeps Host there.
pub const DECK_ASKS_FOR_AUTOMATIC_CURSOR: bool = true;

fn auth_response_with_metadata(response: AuthResponse, options: &ConnectOptions) -> AuthResponse {
    let mut response = response
        .with_displays(options.monitors.clone(), &options.displays_mode)
        .with_optional_timezone(options.timezone.clone())
        .with_cursor_preference(options.cursor_preference)
        .with_cursor_image_v1(DECK_DRAWS_CURSOR_IMAGES)
        .with_cursor_position_v1(DECK_FOLLOWS_HOST_POINTER)
        .with_cursor_automatic_v1(DECK_ASKS_FOR_AUTOMATIC_CURSOR)
        .with_display_refresh(options.display_refresh.clone());
    let capabilities = options.services.decode_capabilities();
    // `options.profile` is already decodable (`keep_profile_decodable` at
    // the start of every session), so this request, the later quality
    // settings and Negotiated Truth all name the same preset.
    let profile = &options.profile;
    let quality = rust_viewer_quality_settings(profile);
    // The first link of the HDR chain, stated where the ask is actually made.
    // `transfer` is what carries it: 10-bit BT.709 is an ordinary SDR request
    // for banding headroom, so depth alone must not read as HDR.
    let hdr_requested = quality.transfer == "pq" || quality.transfer == "hlg";
    tracing::info!(
        target: crate::log_target::SESSION,
        event = "deck_color_request",
        hdr_requested,
        pipeline = profile.pipeline.as_ref().map(arcen_protocol::messages::StreamPipeline::token),
        transfer = %quality.transfer,
        primaries = %quality.color_primaries,
        bit_depth = %quality.bit_depth,
        chroma = %quality.chroma,
        matrix = %quality.color_matrix,
        range = %quality.color_range,
        codec = %quality.codec,
        main10_decode = capabilities.main10,
        "Deck colour request",
    );
    response.initial_video = Some(InitialVideoRequestMsg {
        quality,
        capabilities: ClientVideoCapabilitiesMsg {
            srgb_transfer: PRESENTS_SRGB_TRANSFER,
            ..capabilities.video_capabilities()
        },
        pipeline: profile.pipeline.clone(),
    });
    // Only ever set from an explicit user choice; the host treats it as
    // authorisation to destroy a running desktop.
    response.replace_incompatible_desktop = options.replace_incompatible_desktop;
    // Exact still image: asked for only while the user's switch is on and
    // this build can decode tiles.
    response.lossless_refine_v1 = options
        .exact_still_image
        .then(arcen_media::refine::hub::DeckRefineHub::capability)
        .flatten();
    // Canvas: only a Deck whose sink executes canvas work, with the switch
    // on (ADR 0028).
    response.canvas_v1 = options.canvas.capability().cloned();
    // The host's desk: the user's choice, which the host's administrator may
    // override (`privacy.desk`).
    response.desk_privacy_request = Some(
        arcen_session::console_session::desk_privacy::DeckDeskPrivacy::from_setting(
            options.keep_desk_private,
        )
        .token()
        .to_owned(),
    );
    response
}

fn validate_disclaimer(auth_request: &AuthRequest) -> Result<(), ConnectSmokeError> {
    for disclaimer in [
        auth_request.disclaimer.as_deref(),
        auth_request.sign_in_disclaimer.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if disclaimer.is_empty() {
            return Err(ConnectSmokeError::InvalidDisclaimer("text is empty"));
        }
        if disclaimer.len() > MAX_DISCLAIMER_CONTENT_BYTES {
            return Err(ConnectSmokeError::InvalidDisclaimer("text exceeds 16 KiB"));
        }
        if disclaimer.chars().any(char::is_control) {
            return Err(ConnectSmokeError::InvalidDisclaimer(
                "text contains control characters",
            ));
        }
    }
    Ok(())
}

/// The challenge as a sign-in reads it: a host that holds a session a Deck
/// may resume sends its disclaimer for a sign-in only
/// (`sign_in_disclaimer`, #625), which a sign-in shows and acknowledges as
/// it would `disclaimer`. A resume never reads it.
fn sign_in_challenge(mut auth_request: AuthRequest) -> AuthRequest {
    if auth_request.disclaimer.is_none() {
        auth_request.disclaimer = auth_request.sign_in_disclaimer.take();
    }
    auth_request
}

fn disclaimer_digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

async fn handle_hello<S>(
    uri: &str,
    ws: &mut S,
    fsm: &mut ClientFsm,
    options: &ConnectOptions,
    session_log_id: &CorrelationId,
    hello: Value,
) -> Result<ConnectSmokeResult, ConnectSmokeError>
where
    S: Sink<Message> + Unpin,
    S::Error: Into<tokio_tungstenite::tungstenite::Error>,
{
    match msg_type(&hello).unwrap_or("<missing>") {
        SERVER_HELLO => {
            let server_hello: ServerHelloMsg = serde_json::from_value(hello)?;
            validate_server_transport(options, &server_hello)?;
            validate_server_input_protocol(&server_hello)?;
            validate_server_region_input(options, &server_hello)?;
            if fsm.state_id() == "authenticating" {
                let _ = fsm.send(ClientEvent::AuthOk);
            }
            let _ = fsm.send(ClientEvent::HelloReceived);
            send_client_ready(
                ws,
                options,
                session_log_id,
                asked_tablet_mode(options, None),
                None,
                None,
                None,
            )
            .await?;
            Ok(ConnectSmokeResult {
                uri: uri.to_string(),
                server_hello: Some(server_hello),
                fsm_state: fsm.state_id(),
            })
        }
        other => Err(ConnectSmokeError::UnexpectedFirstMessage(other.to_string())),
    }
}

/// The tablet mode the hello asks for: what the connection was made with,
/// except that a forwarded tablet this connection did not capture asks for
/// Tablet support (`arcen_input::deck_pen_mode`), and a non-tablet device
/// never asks for the bridge.
fn asked_tablet_mode(
    options: &ConnectOptions,
    captured: Option<&arcen_protocol::messages::UsbHardDeviceMsg>,
) -> TabletModeMsg {
    match options.tablet_mode_requested {
        TabletModeMsg::UsbTabletBridge => crate::hid_devices::asked_tablet_mode(captured.is_some()),
        other => other,
    }
}

/// The host as this Deck remembers its Native tablet refusals.
#[cfg(feature = "native-tablet")]
fn tablet_refusal_host(options: &ConnectOptions) -> String {
    format!("{}:{}", options.host, options.port)
}

/// The ticked tablet and the reason this Pier gave when it refused it
/// before, while that refusal holds ([`crate::tablet_refusals`]). A tablet
/// ticked as "the first tablet" is not known before it is captured, so it is
/// always offered.
#[cfg(feature = "native-tablet")]
fn remembered_tablet_refusal(
    config: Option<&std::path::Path>,
    host: &str,
    pier_version: &str,
    choice: &crate::hid_devices::ForwardChoice,
) -> Option<(crate::hid_devices::ForwardTick, String)> {
    let tick = choice.tablet()?;
    let crate::hid_devices::ForwardTick::Device {
        vendor_id,
        product_id,
        ..
    } = tick
    else {
        return None;
    };
    crate::tablet_refusals::TabletRefusals::load(config)
        .find(
            host,
            pier_version,
            *vendor_id,
            *product_id,
            std::time::SystemTime::now(),
        )
        .map(|refusal| (tick.clone(), refusal.reason.clone()))
}

/// Remembers the Pier's first answer to the tablet the hello offered when
/// it is a refusal of that tablet ([`crate::tablet_refusals`]).
#[cfg(feature = "native-tablet")]
fn remember_tablet_refusal(
    config: Option<&std::path::Path>,
    host: &str,
    pier_version: &str,
    device: &arcen_protocol::messages::UsbHardDeviceMsg,
    result: &arcen_protocol::messages::TabletModeResultMsg,
) {
    let Some(refusal) = crate::tablet_refusals::TabletRefusal::from_result(
        result,
        host,
        pier_version,
        device.vendor_id,
        device.product_id,
        std::time::SystemTime::now(),
    ) else {
        return;
    };
    let mut refusals = crate::tablet_refusals::TabletRefusals::load(config);
    refusals.remember(refusal);
    match refusals.save(config) {
        Ok(()) => tracing::info!(
            target: crate::log_target::USB,
            vendor_id = device.vendor_id,
            product_id = device.product_id,
            pier_version,
            "Native tablet refused; this Deck keeps the tablet and uses Tablet support with this Pier until it is updated",
        ),
        Err(error) => tracing::warn!(
            target: crate::log_target::USB,
            %error,
            "Native tablet refusal could not be remembered; the next connection asks again",
        ),
    }
}

/// The device a connection forwards: the ticked one, or the first tablet
/// for a connection that asks for the bridge without a device list (the
/// command-line tools). Nothing on a Deck whose system may not use its USB
/// component ([`crate::DeckServices::native_tablet_supported`]; an ARM64
/// PC, or Windows 10 while it is not qualified there), whatever the saved
/// ticks say: they stay in the settings for a system that may.
fn forwarded_choice(options: &ConnectOptions) -> crate::hid_devices::ForwardChoice {
    if !options.services.native_tablet_supported() {
        return crate::hid_devices::ForwardChoice::nothing();
    }
    crate::hid_devices::effective_choice(options.usb_forward.clone(), options.tablet_mode_requested)
}

async fn send_client_ready<S>(
    ws: &mut S,
    options: &ConnectOptions,
    session_log_id: &CorrelationId,
    tablet_mode: TabletModeMsg,
    usb_hard_device: Option<arcen_protocol::messages::UsbHardDeviceMsg>,
    cancellation: Option<&SessionCancellation>,
    mut close_receiver: Option<&mut watch::Receiver<bool>>,
) -> Result<(), ConnectSmokeError>
where
    S: Sink<Message> + Unpin,
    S::Error: Into<tokio_tungstenite::tungstenite::Error>,
{
    let client_hello =
        client_hello_with_usb_device(options, session_log_id, tablet_mode, usb_hard_device);
    send_setup_message(
        ws,
        Message::Text(serde_json::to_string(&client_hello)?),
        cancellation,
        close_receiver.as_deref_mut(),
    )
    .await?;
    send_setup_message(
        ws,
        Message::Text(serde_json::to_string(&rust_viewer_quality_settings(
            &options.profile,
        ))?),
        cancellation,
        close_receiver.as_deref_mut(),
    )
    .await?;
    // A session opened through a broker names the broker to the Pier (ADR
    // 0036). A direct session sends nothing new.
    if let Some(fingerprint) = options
        .broker_route
        .as_ref()
        .and_then(|route| route.fingerprint.as_deref())
    {
        send_setup_message(
            ws,
            Message::Text(serde_json::to_string(
                &arcen_protocol::broker_pairing::ViaBrokerMsg::new(fingerprint),
            )?),
            cancellation,
            close_receiver,
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
fn client_hello_with_metadata(
    options: &ConnectOptions,
    session_log_id: &CorrelationId,
) -> ClientHelloMsg {
    client_hello_with_usb_device(options, session_log_id, options.tablet_mode_requested, None)
}

/// Applies a real (or, in tests, fabricated) [`DecodeCapabilities`] probe
/// result onto `hello`'s codec/colour-fidelity flags and `decoder_backend`.
/// Factored out from [`client_hello_with_usb_device`] so this mapping is
/// unit-testable without a real `VTDecompressionSession` -- see
/// `client_hello_capability_flags_come_from_the_probe_not_the_requested_profile`.
///
/// Every flag here comes from `capabilities` alone: none of them are
/// re-derived from `hello`'s own connection-specific fields. A capability
/// claim describes what this Deck can decode at all, independent of what a
/// given connection's `quality_settings` happens to request next (that
/// message -- not `client_hello` -- carries the actual requested depth,
/// range and matrix). This makes every flag here consistent with the
/// older `supports_h264`/`supports_h265`/`supports_av1`/`supports_yuv444`
/// flags, which were always unconditional capability claims, rather than
/// the narrower, request-conditioned guess this replaces.
/// This Deck tags an `srgb` stream with `CoreMedia`'s sRGB transfer function
/// and presents every SDR transfer on an sRGB (or Display P3) layer
/// (`video_render::presentation_colorspace_for`), so a host may serve the
/// desktop's own sRGB code values instead of re-encoding them as BT.709.
/// It is a presentation fact of this build, not a per-machine decode probe.
const PRESENTS_SRGB_TRANSFER: bool = true;

fn apply_decode_capabilities(
    mut hello: ClientHelloMsg,
    capabilities: DecodeCapabilities,
) -> ClientHelloMsg {
    hello.supports_h264 = capabilities.h264;
    hello.supports_h265 = capabilities.h265;
    hello.supports_av1 = capabilities.av1;
    hello.supports_yuv444 = capabilities.yuv444;
    hello.supports_main10 = capabilities.main10;
    hello.supports_main12 = capabilities.main12;
    hello.supports_full_range = capabilities.full_range;
    hello.supports_identity_matrix = capabilities.identity_matrix;
    hello.supports_bt601_matrix = capabilities.bt601_matrix;
    hello.supports_bt2020_ncl_matrix = capabilities.bt2020_ncl_matrix;
    hello.supports_srgb_transfer = PRESENTS_SRGB_TRANSFER;
    hello.decoder_backend = capabilities.decoder_backend_label().to_string();
    hello
}

fn client_hello_with_usb_device(
    options: &ConnectOptions,
    session_log_id: &CorrelationId,
    tablet_mode: TabletModeMsg,
    usb_hard_device: Option<arcen_protocol::messages::UsbHardDeviceMsg>,
) -> ClientHelloMsg {
    // A forwarded tablet the connection fell back from is Tablet support:
    // its typed pen is offered like any other.
    let tablet_input_enabled = options.tablet_input_enabled
        || (tablet_mode == TabletModeMsg::LocalTermination
            && options.tablet_mode_requested == TabletModeMsg::UsbTabletBridge);
    let network = options
        .services
        .probe_network(&options.host, options.port)
        .snapshot;
    let input_capabilities =
        deck_input_capabilities(tablet_input_enabled, options.services.captures_typed_pen());
    let hello = ClientHelloMsg {
        audio_output: Some(
            arcen_media::audio::AudioPolicy {
                opus_available: true,
                pcm_available: true,
            }
            .capabilities(),
        ),
        microphone_output: options.microphone_enabled.then(|| {
            arcen_media::audio::MicrophonePolicy {
                operator_enabled: true,
                backend_available: true,
                codecs: arcen_media::audio::MicrophoneCodecAvailability {
                    opus: true,
                    pcm: true,
                },
            }
            .capabilities()
            .expect("enabled Deck microphone policy has codecs")
        }),
        session_log_id: Some(session_log_id.to_string()),
        clipboard_protocol_version: if options.clipboard_enabled {
            CLIPBOARD_PROTOCOL_VERSION
        } else {
            0
        },
        clipboard_text_c2s: options.clipboard_enabled,
        clipboard_text_s2c: options.clipboard_enabled,
        clipboard_image_c2s: options.clipboard_enabled,
        clipboard_image_s2c: options.clipboard_enabled,
        supports_pen: input_capabilities.pen == InputCapabilityAvailability::Available,
        input_capabilities,
        tablet_mode_requested: tablet_mode,
        tablet_mode_capabilities: deck_tablet_mode_capabilities(
            tablet_input_enabled,
            options.services.captures_typed_pen(),
            options.services.native_tablet_supported(),
        ),
        transport_capabilities: vec![selected_transport_capability(options).to_string()],
        // Protocol v5 carries audio on its own lane (ADR 0014); the pre-lane
        // priority stream opt-in means nothing to a lane Pier.
        audio_priority_stream_v1: false,
        // SEC-raw-hid: advertises only this client's own local runtime
        // opt-in for the experimental raw-HID tablet capture path. This is
        // one half of a mutual negotiation — the host independently decides
        // whether to permit raw HID based on its own opt-in AND this flag,
        // and this client independently decides whether to *start* capture
        // based on its own opt-in AND the host's advertised
        // `ServerHelloMsg.experimental_raw_hid` (see
        // `should_start_experimental_raw_hid_capture`). Default builds
        // (feature disabled) always advertise `false`.
        experimental_raw_hid: client_experimental_raw_hid_opt_in(options.services.as_ref()),
        usb_hard_v1: usb_hard_device.is_some(),
        usb_hard_device,
        ..ClientHelloMsg::default()
            .with_display_size(&options.monitors)
            .with_optional_timezone(options.timezone.clone())
            .with_cursor_preference(options.cursor_preference)
            .with_cursor_image_v1(DECK_DRAWS_CURSOR_IMAGES)
            .with_cursor_position_v1(DECK_FOLLOWS_HOST_POINTER)
            .with_cursor_automatic_v1(DECK_ASKS_FOR_AUTOMATIC_CURSOR)
            .with_network_snapshot(network)
    };
    let hello = apply_decode_capabilities(hello, options.services.decode_capabilities());
    // A Deck that can capture devices forwards admitted HID devices and
    // speaks the per-device records (ADR 0030); the Pier decides.
    let hello = if cfg!(feature = "native-tablet") && options.services.native_tablet_supported() {
        hello.with_usb_hid_forward_v1().with_usb_hard_devices_v1()
    } else {
        hello
    };
    hello.with_build_identity(options.services.build_identity())
}

fn selected_transport_capability(options: &ConnectOptions) -> &'static str {
    let _ = options;
    arcen_protocol::CAPABILITY_TRANSPORT_QUIC
}

fn validate_server_transport(
    options: &ConnectOptions,
    hello: &ServerHelloMsg,
) -> Result<(), ConnectSmokeError> {
    let expected = selected_transport_capability(options);
    let matches = match hello.negotiated_transport.as_deref() {
        Some(actual) => actual == expected,
        None => false,
    };
    if matches {
        return Ok(());
    }
    Err(ConnectSmokeError::TransportUnavailable(format!(
        "host transport mismatch: expected {expected}, received {}",
        hello.negotiated_transport.as_deref().unwrap_or("none")
    )))
}

fn validate_server_region_input(
    options: &ConnectOptions,
    hello: &ServerHelloMsg,
) -> Result<(), ConnectSmokeError> {
    if options.multi_monitor_topology.is_none()
        || supports_region_input_v1(hello.input_protocol_version, hello.input_capabilities)
    {
        return Ok(());
    }
    Err(ConnectSmokeError::MultiMonitorUnsupported(format!(
        "region input requires input protocol v{INPUT_PROTOCOL_VERSION} and \
         input_capabilities.region_input=available (host reported v{} / {:?})",
        hello.input_protocol_version, hello.input_capabilities.region_input,
    )))
}

fn validate_server_input_protocol(hello: &ServerHelloMsg) -> Result<(), ConnectSmokeError> {
    arcen_protocol::messages::require_current_input_protocol(hello.input_protocol_version)?;
    Ok(())
}

/// Truthful input capability report for this connection attempt. Region
/// input-v1 is always available in this Deck build; `pen` (and every per-axis
/// field, mirrored to the same value) is [`crate::typed_pen_capability`]:
/// `Available` when tablet input is enabled and this Deck captures typed pen
/// samples, `Unavailable` otherwise.
///
/// It deliberately does **not** depend on whether a tablet is attached right
/// now (`DeckServices::tablet_presence`). The hello cannot be renegotiated
/// mid-session; tying the capability to presence left a
/// tablet plugged in after connecting without pressure until a reconnect.
/// Advertising it with no tablet attached sends nothing: the host merely
/// keeps its typed pen path ready.
///
/// Mirroring the overall `pen` value onto every per-axis field is a
/// deliberate, documented simplification: `ClientHello` is a one-shot
/// handshake with no empirical per-axis truth yet, and any axis-level
/// refinement happens later, locally, in the in-session Tablet Monitor
/// diagnostic panel — it is not re-sent over the wire mid-session.
fn deck_input_capabilities(
    tablet_input_enabled: bool,
    captures_typed_pen: bool,
) -> InputCapabilitiesMsg {
    let pen = protocol_availability(crate::typed_pen_capability(
        tablet_input_enabled,
        captures_typed_pen,
    ));
    InputCapabilitiesMsg {
        absolute_pointer: InputCapabilityAvailability::Available,
        relative_pointer: InputCapabilityAvailability::Available,
        host_cursor: InputCapabilityAvailability::Available,
        region_input: InputCapabilityAvailability::Available,
        gestures: InputCapabilityAvailability::Available,
        gesture_routes: arcen_protocol::messages::GestureRoutesMsg::default(),
        pixel_scroll: arcen_protocol::messages::GestureRouteMsg::Unknown,
        mouse_buttons: arcen_protocol::messages::MouseButtonsMsg {
            left: InputCapabilityAvailability::Available,
            middle: InputCapabilityAvailability::Available,
            right: InputCapabilityAvailability::Available,
            back: InputCapabilityAvailability::Available,
            forward: InputCapabilityAvailability::Available,
        },
        pen,
        pen_pressure: pen,
        pen_tilt: pen,
        pen_rotation: pen,
        pen_eraser: pen,
        pen_proximity: pen,
        pen_barrel_buttons: pen,
        // A host capability.
        pen_button_actions: InputCapabilityAvailability::Unknown,
        // The Deck sends its input method's committed text, and shows what a
        // host reports it could not type.
        text_commit: InputCapabilityAvailability::Available,
        text_commit_unicode: InputCapabilityAvailability::Available,
        // The Deck sends AltGr and the ISO key as their own keys to a host
        // that accepts them.
        extended_keys: InputCapabilityAvailability::Available,
        // A host capability.
        meta_pointer_mask: InputCapabilityAvailability::Unknown,
        pc_keys: arcen_protocol::messages::PcKeysMsg::default(),
        // A host capability.
        lock_states: InputCapabilityAvailability::Unknown,
    }
}

const fn protocol_availability(
    availability: arcen_input::CapabilityAvailability,
) -> InputCapabilityAvailability {
    match availability {
        arcen_input::CapabilityAvailability::Available => InputCapabilityAvailability::Available,
        arcen_input::CapabilityAvailability::Unavailable => {
            InputCapabilityAvailability::Unavailable
        }
        arcen_input::CapabilityAvailability::Unknown => InputCapabilityAvailability::Unknown,
    }
}

/// Tablet-mode capabilities: local termination follows
/// [`crate::typed_pen_capability`] (never tablet presence, see
/// [`deck_input_capabilities`]).
fn deck_tablet_mode_capabilities(
    tablet_input_enabled: bool,
    captures_typed_pen: bool,
    native_tablet_supported: bool,
) -> TabletModeCapabilitiesMsg {
    let local = protocol_availability(crate::typed_pen_capability(
        tablet_input_enabled,
        captures_typed_pen,
    ));
    TabletModeCapabilitiesMsg {
        local_termination: local,
        // Physical Hard USB ownership is independent of the local Deck's
        // typed-pen setting. A feature build advertises this capability only
        // after capture succeeds and exact device metadata is attached to the
        // same ClientHello.
        usb_tablet_bridge: if native_tablet_supported {
            InputCapabilityAvailability::Available
        } else {
            InputCapabilityAvailability::Unavailable
        },
        disabled_mouse_compat: InputCapabilityAvailability::Available,
    }
}

/// Whether this client has locally opted in to the experimental raw-HID
/// tablet capture path. Always `false` in default (feature-disabled) builds.
fn client_experimental_raw_hid_opt_in(services: &dyn crate::DeckServices) -> bool {
    cfg!(feature = "experimental-raw-hid") && services.experimental_raw_hid_opt_in()
}

/// Decide whether to actually start the experimental raw-HID capture
/// session: BOTH this client's own runtime opt-in AND the host's
/// independently negotiated `experimental_raw_hid` capability (as advertised
/// in its `ServerHelloMsg`) are required. Neither side alone is sufficient —
/// a feature-enabled-but-not-opted-in client, or a host that never
/// negotiated the capability (including every legacy/default host), must
/// never result in raw HID capture starting.
#[cfg(feature = "experimental-raw-hid")]
fn should_start_experimental_raw_hid_capture(
    client_opt_in: bool,
    host_experimental_raw_hid: bool,
) -> bool {
    client_opt_in && host_experimental_raw_hid
}

#[cfg(feature = "experimental-raw-hid")]
#[cfg(test)]
mod experimental_raw_hid_negotiation_tests {
    use super::should_start_experimental_raw_hid_capture;

    #[test]
    fn capture_never_starts_unless_both_client_and_host_opt_in() {
        assert!(!should_start_experimental_raw_hid_capture(false, false));
        assert!(!should_start_experimental_raw_hid_capture(true, false));
        assert!(!should_start_experimental_raw_hid_capture(false, true));
        assert!(should_start_experimental_raw_hid_capture(true, true));
    }
}

fn negotiate_clipboard(
    hello: &ServerHelloMsg,
    locally_enabled: bool,
) -> Option<ClipboardPolicyMsg> {
    if !locally_enabled {
        return None;
    }
    let policy = hello.clipboard?;
    deck_negotiation(policy)?;
    Some(policy)
}

/// The host abandoned a clipboard transfer (ADR 0014: its bulk stream had
/// no room): discard what arrived of it and say so, only when the notice
/// cost the user a copy: partial data was discarded, or the transfer had not
/// started here and will now be refused. A repeated or stale notice says
/// nothing.
fn handle_clipboard_transfer_failed(
    value: &Value,
    reassembler: Option<&mut arcen_protocol::clipboard::ClipboardReassembler>,
    events: &PeerEventSender,
) {
    let Ok(failed) = serde_json::from_value::<arcen_protocol::messages::ClipboardTransferFailedMsg>(
        value.clone(),
    ) else {
        return;
    };
    // The notice (control lane) has no order with the transfer's offer and
    // chunks (bulk lane): only that transfer is scrubbed, a newer one is left
    // alone, and a late offer for it is refused as stale.
    let Some(reassembler) = reassembler else {
        return;
    };
    let unseen = failed.sequence > reassembler.latest_sequence();
    let discarded = reassembler.abandon(failed.sequence);
    tracing::warn!(
        target: crate::log_target::TRANSPORT,
        sequence = failed.sequence,
        reason = ?failed.reason,
        discarded,
        unseen,
        "host abandoned a clipboard transfer"
    );
    if discarded || unseen {
        events.send_latest(SessionEvent::ConnectionStatusHint(Some(
            "A clipboard copy from the host could not be delivered".to_owned(),
        )));
    }
}

fn handle_clipboard_offer(
    value: Value,
    policy: Option<ClipboardPolicyMsg>,
    reassembler: Option<&mut arcen_protocol::clipboard::ClipboardReassembler>,
) {
    let (Some(wire_policy), Some(reassembler)) = (policy, reassembler) else {
        return;
    };
    let Ok(offer) = serde_json::from_value::<ClipboardDataMsg>(value) else {
        tracing::warn!(
            target: crate::log_target::TRANSPORT,
            reason = "invalid_metadata",
            "rejected clipboard offer"
        );
        return;
    };
    let Some(negotiation) = deck_negotiation(wire_policy) else {
        return;
    };
    if let Err(error) = arcen_media::clipboard::relay::admit_size(
        negotiation,
        arcen_media::clipboard::ClipboardFlow::HostToClient,
        offer.kind.into(),
        usize::try_from(offer.size_bytes).unwrap_or(usize::MAX),
    ) {
        tracing::warn!(
            target: crate::log_target::TRANSPORT,
            sequence = offer.sequence,
            kind = ?offer.kind,
            size = offer.size_bytes,
            reason = error.token(),
            "rejected clipboard offer"
        );
        return;
    }
    if let Err(error) = reassembler.begin(offer.clone()) {
        tracing::warn!(
            target: crate::log_target::TRANSPORT,
            sequence = offer.sequence,
            kind = ?offer.kind,
            size = offer.size_bytes,
            reason = %error,
            "rejected clipboard offer"
        );
    }
}

fn handle_clipboard_chunk(
    bytes: &[u8],
    wire_policy: Option<ClipboardPolicyMsg>,
    reassembler: Option<&mut arcen_protocol::clipboard::ClipboardReassembler>,
    session: &ClipboardSession,
) {
    let (Some(wire_policy), Some(reassembler)) = (wire_policy, reassembler) else {
        return;
    };
    let Ok((header, payload)) = decode_clipboard_chunk(bytes) else {
        tracing::warn!(
            target: crate::log_target::TRANSPORT,
            reason = "invalid_chunk",
            "rejected clipboard chunk"
        );
        return;
    };
    let Some(negotiation) = deck_negotiation(wire_policy) else {
        return;
    };
    if let Err(error) = arcen_media::clipboard::relay::admit_size(
        negotiation,
        arcen_media::clipboard::ClipboardFlow::HostToClient,
        header.kind.into(),
        usize::try_from(header.total_size).unwrap_or(usize::MAX),
    ) {
        tracing::warn!(
            target: crate::log_target::TRANSPORT,
            sequence = header.sequence,
            kind = ?header.kind,
            size = header.total_size,
            reason = error.token(),
            "rejected clipboard chunk"
        );
        reassembler.abort();
        return;
    }
    let mut completed = match reassembler.push(header, payload) {
        Ok(Some(completed)) => completed,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(
                target: crate::log_target::TRANSPORT,
                sequence = header.sequence,
                kind = ?header.kind,
                size = header.total_size,
                reason = %error,
                "rejected clipboard chunk"
            );
            reassembler.abort();
            return;
        }
    };
    // A host copy marked truncated is taken as its prefix: Piers never send
    // one, but the 0.23.2 Windows Pier did. Text is checked here (a UTF-8
    // scan); an image only passes the cheap checks here, and its PNG decode
    // runs on the session's image checker (#716), never on this loop.
    let kind: arcen_media::clipboard::ClipboardKind = completed.kind.into();
    let queued = match kind {
        arcen_media::clipboard::ClipboardKind::TextUtf8 => ReceivedHostItem::checked(
            negotiation,
            completed.sequence,
            kind,
            completed.take_bytes(),
            completed.truncated,
        )
        .map(|item| session.queue_inbound(item)),
        arcen_media::clipboard::ClipboardKind::ImagePng => {
            arcen_media::clipboard::check::Admitted::admit_received(
                negotiation,
                completed.sequence,
                kind,
                completed.take_bytes(),
                completed.truncated,
            )
            .map(|admitted| session.queue_inbound_image(admitted))
        }
    };
    if let Err(error) = queued {
        tracing::warn!(
            target: crate::log_target::TRANSPORT,
            sequence = completed.sequence,
            kind = ?completed.kind,
            reason = error.token(),
            "rejected clipboard item"
        );
    }
}

/// Maps one shared clipboard wire message onto this transport.
fn clipboard_wire_message(
    message: arcen_protocol::clipboard::ClipboardWireMessage,
) -> Result<Message, ConnectSmokeError> {
    Ok(match message {
        arcen_protocol::clipboard::ClipboardWireMessage::Offer(offer) => {
            Message::Text(serde_json::to_string(&offer)?)
        }
        arcen_protocol::clipboard::ClipboardWireMessage::Chunk(frame) => Message::Binary(frame),
    })
}

async fn clipboard_send_turn(
    clipboard: &ClipboardSession,
    bulk: &mpsc::Sender<Message>,
    cancellation: &SessionCancellation,
) -> Result<(), ConnectSmokeError> {
    let permit = bulk.reserve().await.map_err(|_| {
        ConnectSmokeError::TransportUnavailable("the bulk lane is unavailable".to_owned())
    })?;
    if cancellation.is_closed() {
        return Err(ConnectSmokeError::SessionClosed);
    }
    // Reserve first; when a newer copy or policy withdrawal races capacity,
    // step the current outbox only after the actual slot becomes available.
    let step = clipboard
        .step_outbound()
        .map_err(|_| ConnectSmokeError::Clipboard("frame encoding"))?;
    if let arcen_media::clipboard::relay::Step::Ready { message, .. } = step {
        if cancellation.is_closed() {
            return Err(ConnectSmokeError::SessionClosed);
        }
        permit.send(clipboard_wire_message(message)?);
    }
    Ok(())
}

pub(super) fn fresh_session_log_id() -> Result<CorrelationId, ConnectSmokeError> {
    let mut bytes = [0_u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| ConnectSmokeError::Randomness(error.to_string()))?;
    Ok(CorrelationId::from_uuid_v4_bytes(bytes))
}

fn event_identity(options: &ConnectOptions) -> crate::logging::EventIdentity {
    crate::logging::EventIdentity {
        user: (!options.username.is_empty()).then(|| options.username.clone()),
        host: Some(options.host.clone()),
        peer_addr: Some(format!("{}:{}", options.host, options.port)),
    }
}

fn emit_connect_attempt(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    transport_label: &'static str,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert("transport", FieldValue::String(transport_label.to_owned()));
    crate::logging::emit(
        LifecycleEventKind::ClientConnectAttempt,
        sid.clone(),
        identity,
        fields,
        crate::log_target::TRANSPORT,
        "Deck connection attempt started",
        None,
    );
}

fn emit_connect_ok(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    rtt_ms: Option<u32>,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "tls_version",
        FieldValue::String("tls1.2_or_1.3".to_owned()),
    );
    if let Some(rtt_ms) = rtt_ms {
        let _ = fields.insert("rtt_ms", FieldValue::Integer(i64::from(rtt_ms)));
    }
    crate::logging::emit(
        LifecycleEventKind::ClientConnectOk,
        sid.clone(),
        identity,
        fields,
        crate::log_target::TRANSPORT,
        "Deck authenticated connection established",
        None,
    );
}

fn connect_fail_fields(error: &ConnectSmokeError) -> StructuredFields {
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "reason_class",
        FieldValue::String(connect_error_class(error).to_owned()),
    );
    if let ConnectSmokeError::NetworkReachability(failure) = error {
        if let Some(code) = failure.os_code {
            let _ = fields.insert("errno", FieldValue::Integer(i64::from(code)));
        }
        let _ = fields.insert(
            "network_scope",
            FieldValue::String(failure.scope.as_str().to_owned()),
        );
    }
    fields
}

fn emit_session_result(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    telemetry: &ClientTelemetry,
    auth_method: &'static str,
    result: &Result<SessionEnd, ConnectSmokeError>,
) {
    let reason = match result {
        Ok(end) => disconnect_reason_class(end.reason),
        Err(error) => connect_error_class(error),
    };
    if result.is_err() {
        let error = result.as_ref().err().unwrap();
        let mut fields = connect_fail_fields(error);
        let _ = fields.insert("stage", FieldValue::String("session".to_owned()));
        crate::logging::emit(
            LifecycleEventKind::ClientConnectFail,
            sid.clone(),
            identity.clone(),
            fields,
            crate::log_target::TRANSPORT,
            "Deck connection failed",
            None,
        );
        if connect_error_class(error) == "auth" {
            emit_auth_fail(sid, identity.clone(), auth_method);
        }
    }

    emit_client_session_end(sid, identity, telemetry, reason);
}

fn emit_client_session_end(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    telemetry: &ClientTelemetry,
    reason: &'static str,
) {
    let elapsed = telemetry.session_duration();
    let fields = client_session_end_fields(telemetry, elapsed, reason);
    crate::logging::emit(
        LifecycleEventKind::ClientSessionEnd,
        sid.clone(),
        identity,
        fields,
        crate::log_target::SESSION,
        "Deck session ended",
        None,
    );
}

fn client_session_end_fields(
    telemetry: &ClientTelemetry,
    elapsed: Duration,
    reason: &'static str,
) -> StructuredFields {
    let summary = telemetry.summary(elapsed);
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "duration_ms",
        FieldValue::Integer(i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)),
    );
    let _ = fields.insert("reason_class", FieldValue::String(reason.to_owned()));
    let _ = fields.insert(
        "frames_decoded",
        FieldValue::Integer(i64::try_from(summary.frames_decoded).unwrap_or(i64::MAX)),
    );
    let _ = fields.insert(
        "frames_dropped",
        FieldValue::Integer(i64::try_from(summary.frames_dropped).unwrap_or(i64::MAX)),
    );
    let _ = fields.insert(
        "avg_fps",
        FieldValue::Integer(i64::try_from(summary.avg_fps).unwrap_or(i64::MAX)),
    );
    let _ = fields.insert(
        "avg_rtt_ms",
        FieldValue::Integer(i64::try_from(summary.avg_rtt_ms).unwrap_or(i64::MAX)),
    );
    let _ = fields.insert(
        "worst_health",
        FieldValue::String(
            summary
                .worst_health
                .map_or("unavailable", health_state_name)
                .to_owned(),
        ),
    );
    let _ = fields.insert(
        "reconnects",
        FieldValue::Integer(i64::try_from(summary.reconnects).unwrap_or(i64::MAX)),
    );
    fields
}

fn session_auth_method(auth: &SessionAuth) -> &'static str {
    match auth {
        SessionAuth::Resume(_) => "resume_grant",
        SessionAuth::Legacy | SessionAuth::InitialOptIn { .. } => "interactive",
    }
}

fn emit_auth_ok(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    auth_method: &'static str,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert("auth_method", FieldValue::String(auth_method.to_owned()));
    let _ = fields.insert(
        "identity_binding",
        FieldValue::String("host_validated".to_owned()),
    );
    crate::logging::emit(
        LifecycleEventKind::SessionAuthOk,
        sid.clone(),
        identity,
        fields,
        crate::log_target::AUTH,
        "Deck authentication succeeded",
        None,
    );
}

fn emit_auth_fail(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    auth_method: &'static str,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert("auth_method", FieldValue::String(auth_method.to_owned()));
    let _ = fields.insert("stage", FieldValue::String("authentication".to_owned()));
    let _ = fields.insert("reason_class", FieldValue::String("denied".to_owned()));
    crate::logging::emit(
        LifecycleEventKind::SessionAuthFail,
        sid.clone(),
        identity,
        fields,
        crate::log_target::AUTH,
        "Deck authentication failed",
        None,
    );
}

fn detail_suffix(detail: &str) -> String {
    if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    }
}

/// Tells a refused sign-in from a host that signed the user in and then
/// failed to start the session; both arrive as an unsuccessful `auth_result`.
///
/// A refused video request is never a failed sign-in, whether the Pier says
/// so with `session_setup_failed` and a coded reason
/// (`arcen_session::session_setup`) or, as Piers before it did, only with
/// its "Video request rejected" wording.
///
/// Nor is a host that refused for its own state (busy, its seat or console
/// held: [`crate::sign_in::HostRefusal`]), whichever flag it set.
fn auth_refusal(result: &AuthResult) -> ConnectSmokeError {
    use arcen_session::session_setup::SetupRefusal;
    match SetupRefusal::from_message(&result.message) {
        Some(SetupRefusal::VideoRequest(detail)) => {
            return ConnectSmokeError::VideoRequestRefused(bounded_message(&detail));
        }
        Some(SetupRefusal::MultiMonitor(detail)) if result.session_setup_failed => {
            return ConnectSmokeError::MultiMonitorUnsupported(bounded_message(&detail));
        }
        _ => {}
    }
    let message = bounded_message(&result.message);
    if let Some(refusal) = crate::sign_in::HostRefusal::from_reason(&result.message) {
        return ConnectSmokeError::HostRefused { refusal, message };
    }
    if result.session_setup_failed {
        ConnectSmokeError::SessionSetupFailed(message)
    } else {
        ConnectSmokeError::AuthFailed(message)
    }
}

/// The host refusal for its own state that a host's close before the
/// session started states (`ClosedByHost` carries `": reason"`), if any: a
/// close of that kind is that refusal, not a dropped connection.
fn setup_close_refusal(error: &ConnectSmokeError) -> Option<crate::sign_in::HostRefusal> {
    match error {
        ConnectSmokeError::ClosedByHost(reason) => {
            crate::sign_in::HostRefusal::from_reason(reason.trim_start_matches(": "))
        }
        _ => None,
    }
}

fn connect_error_class(error: &ConnectSmokeError) -> &'static str {
    if let Some(refusal) = setup_close_refusal(error) {
        return refusal.reason_class();
    }
    match error {
        ConnectSmokeError::Timeout => "timeout",
        ConnectSmokeError::HostRefused { refusal, .. } => refusal.reason_class(),
        ConnectSmokeError::AccountSwitch { stop, .. } => stop.reason_class(),
        ConnectSmokeError::NetworkReachability(failure) => failure.reason_class(),
        ConnectSmokeError::Tls(_)
        | ConnectSmokeError::TlsIdentity(_)
        | ConnectSmokeError::UntrustedIssuer(_)
        | ConnectSmokeError::CertificateUntrusted(_)
        | ConnectSmokeError::CertificateChanged(_) => "tls",
        ConnectSmokeError::AuthFailed(_)
        | ConnectSmokeError::AuthDeclined
        | ConnectSmokeError::DisclaimerRequired => "auth",
        ConnectSmokeError::Url(_) | ConnectSmokeError::Randomness(_) => "dns",
        ConnectSmokeError::UnexpectedEof
        | ConnectSmokeError::ClosedByHost(_)
        | ConnectSmokeError::WebSocket(_) => "tcp",
        _ => "protocol",
    }
}

fn disconnect_reason_class(reason: DisconnectReason) -> &'static str {
    match reason {
        DisconnectReason::Terminal(TerminalDisconnect::Manual) => "user_quit",
        DisconnectReason::Terminal(TerminalDisconnect::GracefulHostClose) => "host_closed",
        DisconnectReason::Terminal(TerminalDisconnect::Authentication) => "auth",
        DisconnectReason::Terminal(TerminalDisconnect::TlsIdentity) => "tls",
        DisconnectReason::Transient(TransientTransportError::TimedOut) => "timeout",
        DisconnectReason::Transient(TransientTransportError::SignInScreenClosed) => {
            "sign_in_handover"
        }
        DisconnectReason::Transient(_) => "network",
        DisconnectReason::Terminal(TerminalDisconnect::Resume(_)) => "reconnect_failed",
        DisconnectReason::Terminal(TerminalDisconnect::Configuration) => "configuration",
        DisconnectReason::Terminal(TerminalDisconnect::HostRefused(refusal)) => {
            refusal.reason_class()
        }
        DisconnectReason::Terminal(TerminalDisconnect::AccountSwitch(stop)) => stop.reason_class(),
        DisconnectReason::Terminal(TerminalDisconnect::Protocol) => "protocol",
    }
}

fn emit_network_active(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    snapshot: Option<&ClientNetworkSnapshotMsg>,
) {
    let Some(snapshot) = snapshot else {
        return;
    };
    let mut fields = network_fields(snapshot);
    crate::logging::emit(
        LifecycleEventKind::NetworkPathActive,
        sid.clone(),
        identity,
        std::mem::take(&mut fields),
        crate::log_target::TRANSPORT,
        "client network path active",
        None,
    );
}

fn emit_network_changed(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    old: Option<&ClientNetworkSnapshotMsg>,
    new: Option<&ClientNetworkSnapshotMsg>,
) {
    match (old, new) {
        (Some(old), Some(new)) => {
            let mut fields = StructuredFields::default();
            let _ = fields.insert(
                "old_kind",
                FieldValue::String(interface_name(old.interface_kind()).to_owned()),
            );
            let _ = fields.insert(
                "new_kind",
                FieldValue::String(interface_name(new.interface_kind()).to_owned()),
            );
            if let Some(value) = old.link_mbps() {
                let _ = fields.insert("old_mbps", FieldValue::Integer(i64::from(value)));
            }
            if let Some(value) = new.link_mbps() {
                let _ = fields.insert("new_mbps", FieldValue::Integer(i64::from(value)));
            }
            let _ = fields.insert(
                "reason_class",
                FieldValue::String("interface_change".to_owned()),
            );
            crate::logging::emit(
                LifecycleEventKind::NetworkPathChanged,
                sid.clone(),
                identity,
                fields,
                crate::log_target::TRANSPORT,
                "client network path changed",
                None,
            );
        }
        (Some(old), None) => {
            let mut fields = StructuredFields::default();
            let _ = fields.insert(
                "interface_kind",
                FieldValue::String(interface_name(old.interface_kind()).to_owned()),
            );
            crate::logging::emit(
                LifecycleEventKind::NetworkPathLost,
                sid.clone(),
                identity,
                fields,
                crate::log_target::TRANSPORT,
                "client network path unavailable",
                None,
            );
        }
        (None, Some(new)) => emit_network_active(sid, identity, Some(new)),
        (None, None) => {}
    }
}

fn network_fields(snapshot: &ClientNetworkSnapshotMsg) -> StructuredFields {
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "interface_kind",
        FieldValue::String(interface_name(snapshot.interface_kind()).to_owned()),
    );
    let _ = fields.insert(
        "scope",
        FieldValue::String(scope_name(snapshot.scope()).to_owned()),
    );
    if let Some(value) = snapshot.link_mbps() {
        let _ = fields.insert("link_mbps", FieldValue::Integer(i64::from(value)));
    }
    if let Some(value) = snapshot.rssi_dbm() {
        let _ = fields.insert("rssi_dbm", FieldValue::Integer(i64::from(value)));
    }
    if let Some(value) = snapshot.mtu() {
        let _ = fields.insert("mtu", FieldValue::Integer(i64::from(value)));
    }
    fields
}

fn interface_name(kind: NetworkInterfaceKind) -> &'static str {
    match kind {
        NetworkInterfaceKind::Ethernet => "ethernet",
        NetworkInterfaceKind::Wifi => "wifi",
        NetworkInterfaceKind::Cellular => "cellular",
        NetworkInterfaceKind::Vpn => "vpn",
        NetworkInterfaceKind::Loopback => "loopback",
        NetworkInterfaceKind::Other => "other",
    }
}

fn scope_name(scope: NetworkScopeMsg) -> &'static str {
    match scope {
        NetworkScopeMsg::Lan => "lan",
        NetworkScopeMsg::Wan => "wan",
    }
}

fn emit_health_transition(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    tracker: &mut HealthTracker,
    degraded_since_ms: &mut Option<u64>,
    timestamp_ms: u64,
    health: &arcen_telemetry::HealthAssessment,
    sample: &arcen_telemetry::QosSample,
) {
    let Some((kind, fields, state)) =
        health_transition_fields(tracker, degraded_since_ms, timestamp_ms, health, sample)
    else {
        return;
    };
    crate::logging::emit(
        kind,
        sid.clone(),
        identity,
        fields,
        crate::log_target::HEALTH,
        "client health state changed",
        Some(state),
    );
}

fn health_transition_fields(
    tracker: &mut HealthTracker,
    degraded_since_ms: &mut Option<u64>,
    timestamp_ms: u64,
    health: &arcen_telemetry::HealthAssessment,
    sample: &arcen_telemetry::QosSample,
) -> Option<(LifecycleEventKind, StructuredFields, HealthState)> {
    let transition = tracker.update(timestamp_ms, health).ok()??;
    let mut fields = StructuredFields::default();
    let kind = match transition.current {
        HealthState::Ok => {
            let _ = fields.insert(
                "previous_state",
                FieldValue::String(
                    transition
                        .previous
                        .map_or("unavailable", health_state_name)
                        .to_owned(),
                ),
            );
            let duration = degraded_since_ms
                .take()
                .map_or(0, |started| timestamp_ms.saturating_sub(started));
            let _ = fields.insert(
                "degraded_duration_ms",
                FieldValue::Integer(i64::try_from(duration).unwrap_or(i64::MAX)),
            );
            LifecycleEventKind::HealthOk
        }
        state => {
            degraded_since_ms.get_or_insert(timestamp_ms);
            let cause = health
                .client_experience
                .dominant_cause
                .unwrap_or(HealthCause::Heartbeat);
            let value = match cause {
                HealthCause::Fps => arcen_telemetry::fps_value(sample),
                HealthCause::Rtt => sample.rtt_ms.unwrap_or(0),
                HealthCause::Loss => unpresented_basis_points(sample),
                HealthCause::InputLatency => sample.input_latency_ms.unwrap_or(0),
                HealthCause::Heartbeat => sample.heartbeat_misses.unwrap_or(0),
            };
            let _ = fields.insert(
                "dominant_cause",
                FieldValue::String(health_cause_name(cause).to_owned()),
            );
            let _ = fields.insert("value", FieldValue::Integer(i64::from(value)));
            let _ = fields.insert(
                "threshold",
                FieldValue::Integer(i64::from(health_threshold(cause, state, sample))),
            );
            // The unit (`unpresented` is basis points) and the frame-rate
            // rule, so a reader cannot take 533 for frames or percent.
            arcen_observability::insert_health_value_context(&mut fields, cause, sample);
            if cause == HealthCause::Loss {
                arcen_observability::insert_unpresented_counts(&mut fields, sample);
            }
            if state == HealthState::Critical {
                LifecycleEventKind::HealthCritical
            } else {
                LifecycleEventKind::HealthDegraded
            }
        }
    };
    Some((kind, fields, transition.current))
}

fn health_threshold(
    cause: HealthCause,
    state: HealthState,
    sample: &arcen_telemetry::QosSample,
) -> u32 {
    let targets = arcen_telemetry::QosTargets::default();
    let critical = state == HealthState::Critical;
    match cause {
        // Judged against what arrived, not the target: a still desktop
        // arrives as a keepalive a second (`arcen_telemetry::fps_expected`).
        HealthCause::Fps => arcen_telemetry::fps_threshold(sample, &targets, state).unwrap_or(0),
        HealthCause::Rtt => {
            if critical {
                targets.rtt_critical_ms()
            } else {
                targets.rtt_degraded_ms()
            }
        }
        HealthCause::Loss => u32::from(if critical {
            targets.drop_critical_basis_points()
        } else {
            targets.drop_degraded_basis_points()
        }),
        HealthCause::InputLatency => {
            if critical {
                targets.input_critical_ms()
            } else {
                targets.input_degraded_ms()
            }
        }
        HealthCause::Heartbeat => targets.heartbeat_critical_misses(),
    }
}

/// Fraction of decoded frames that never reached the screen, in basis points,
/// from the shared policy that judged it.
///
/// **This is not transport loss**, despite feeding `HealthCause::Loss`. Every
/// frame counted here arrived intact and decoded successfully; it was then
/// superseded by a newer frame before the UI presented it. A session can
/// report a large value here with zero packet drops — one did, and the
/// resulting `loss=2602` sent a tester looking for a network fault that did
/// not exist. Real packet loss is reported separately as loss epochs.
fn unpresented_basis_points(sample: &arcen_telemetry::QosSample) -> u32 {
    arcen_telemetry::unpresented_basis_points(sample).unwrap_or(0)
}

fn emit_health_snapshot(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    health: &arcen_telemetry::HealthAssessment,
    sample: &arcen_telemetry::QosSample,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "overall_state",
        FieldValue::String(
            health
                .overall
                .map_or("unavailable", health_state_name)
                .to_owned(),
        ),
    );
    if let Some(state) = health.client_experience.state {
        let _ = fields.insert(
            "client_state",
            FieldValue::String(health_state_name(state).to_owned()),
        );
    }
    if let Some(value) = sample.rtt_ms {
        let _ = fields.insert("rtt_ms", FieldValue::Integer(i64::from(value)));
    }
    let _ = fields.insert(
        "heartbeat_misses",
        FieldValue::Integer(i64::from(sample.heartbeat_misses.unwrap_or(0))),
    );
    crate::logging::emit(
        LifecycleEventKind::HealthSnapshot,
        sid.clone(),
        identity,
        fields,
        crate::log_target::HEALTH,
        "sixty-second client proof of life",
        health.overall,
    );
}

fn emit_drop_notices(sid: &CorrelationId, identity: crate::logging::EventIdentity) {
    let Some(handle) = crate::logging::handle() else {
        return;
    };
    let Ok(notices) = handle.take_drop_notices(sid) else {
        return;
    };
    for notice in notices {
        crate::logging::emit(
            notice.kind(),
            sid.clone(),
            identity.clone(),
            notice.fields().clone(),
            crate::log_target::HEALTH,
            "bounded observability sink dropped records",
            None,
        );
    }
}

#[cfg(feature = "experimental-raw-hid")]
fn emit_hid_start(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    device_id: u8,
    vendor_id: u16,
    product_id: u16,
) {
    let mut attached = StructuredFields::default();
    let _ = attached.insert("vendor_id", FieldValue::Integer(i64::from(vendor_id)));
    let _ = attached.insert("product_id", FieldValue::Integer(i64::from(product_id)));
    let _ = attached.insert("transport", FieldValue::String("usb".to_owned()));
    crate::logging::emit(
        LifecycleEventKind::HidDeviceAttached,
        sid.clone(),
        identity.clone(),
        attached,
        crate::log_target::USB,
        "HID device attached",
        None,
    );
    let mut start = StructuredFields::default();
    let _ = start.insert("device_id", FieldValue::String(device_id.to_string()));
    let _ = start.insert("vendor_id", FieldValue::Integer(i64::from(vendor_id)));
    let _ = start.insert("product_id", FieldValue::Integer(i64::from(product_id)));
    crate::logging::emit(
        LifecycleEventKind::HidPassthroughStart,
        sid.clone(),
        identity,
        start,
        crate::log_target::USB,
        "HID passthrough started",
        None,
    );
}

#[cfg(feature = "experimental-raw-hid")]
#[allow(clippy::too_many_arguments)]
fn emit_hid_end(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    device_id: u8,
    vendor_id: u16,
    product_id: u16,
    reports: u64,
    errors: u64,
) {
    let mut end = StructuredFields::default();
    let _ = end.insert("device_id", FieldValue::String(device_id.to_string()));
    let _ = end.insert(
        "reports_forwarded",
        FieldValue::Integer(i64::try_from(reports).unwrap_or(i64::MAX)),
    );
    let _ = end.insert(
        "errors",
        FieldValue::Integer(i64::try_from(errors).unwrap_or(i64::MAX)),
    );
    crate::logging::emit(
        LifecycleEventKind::HidPassthroughEnd,
        sid.clone(),
        identity.clone(),
        end,
        crate::log_target::USB,
        "HID passthrough ended",
        None,
    );
    let mut detached = StructuredFields::default();
    let _ = detached.insert("vendor_id", FieldValue::Integer(i64::from(vendor_id)));
    let _ = detached.insert("product_id", FieldValue::Integer(i64::from(product_id)));
    let _ = detached.insert("transport", FieldValue::String("usb".to_owned()));
    crate::logging::emit(
        LifecycleEventKind::HidDeviceDetached,
        sid.clone(),
        identity,
        detached,
        crate::log_target::USB,
        "HID device detached",
        None,
    );
}

#[cfg(feature = "experimental-raw-hid")]
fn emit_hid_error(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    device_id: Option<u8>,
    reason_class: &'static str,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "device_id",
        FieldValue::String(device_id.map_or_else(|| "unknown".to_owned(), |id| id.to_string())),
    );
    let _ = fields.insert("reason_class", FieldValue::String(reason_class.to_owned()));
    // Say what to do about it. `exclusive_access` is the expected failure when
    // a tablet vendor's own driver is running and holding the pen collection;
    // it was measured to clear the moment every vendor process is stopped.
    // Without this the reader gets an errno class and no way forward.
    if let Some(remedy) = hid_error_remedy(reason_class) {
        let _ = fields.insert("remedy", FieldValue::String(remedy.to_owned()));
    }
    crate::logging::emit(
        LifecycleEventKind::HidPassthroughError,
        sid.clone(),
        identity.clone(),
        fields,
        crate::log_target::USB,
        "HID passthrough error",
        None,
    );
    // Only report a permission problem when it actually is one.
    // "permission_denied" is `IOHIDCheckAccess`'s explicit answer, and
    // "not_permitted" is the OS refusing the open. Everything else --
    // notably "exclusive_access", where the device is simply owned by
    // another driver -- must not be dressed up as a denial: doing so
    // previously printed PERMISSION_DENIED in the same second as
    // PERMISSION_GRANTED and sent the reader to re-grant a permission they
    // already had.
    if reason_class == "permission_denied" || reason_class == "not_permitted" {
        emit_permission(
            sid,
            identity,
            LifecycleEventKind::PermissionDenied,
            "input_monitoring",
        );
    }
}

/// Actionable next step for a HID failure, where one is actually known.
///
/// Returns `None` rather than inventing advice: a wrong remedy is worse than
/// none, having already cost one evening of re-granting a permission that was
/// never the problem.
#[cfg(feature = "experimental-raw-hid")]
fn hid_error_remedy(reason_class: &str) -> Option<&'static str> {
    match reason_class {
        "exclusive_access" => Some(
            "another process holds the tablet right now; restart the vendor driver \
             (its tablet driver) or unplug and replug the tablet, then reconnect",
        ),
        "permission_denied" | "not_permitted" => Some(
            "grant Arcen Deck access under System Settings > Privacy & Security > \
             Input Monitoring, then relaunch",
        ),
        _ => None,
    }
}

#[cfg(feature = "experimental-raw-hid")]
fn emit_permission(
    sid: &CorrelationId,
    identity: crate::logging::EventIdentity,
    kind: LifecycleEventKind,
    permission_name: &'static str,
) {
    if !PROCESS_PERMISSION_EVENTS.claim(kind) {
        return;
    }
    let mut permission = StructuredFields::default();
    let _ = permission.insert("permission", FieldValue::String(permission_name.to_owned()));
    let _ = permission.insert("platform", FieldValue::String("macos".to_owned()));
    crate::logging::emit(
        kind,
        sid.clone(),
        identity,
        permission,
        crate::log_target::AUTH,
        "macOS permission state changed",
        None,
    );
}

fn health_state_name(state: HealthState) -> &'static str {
    match state {
        HealthState::Ok => "ok",
        HealthState::Degraded => "degraded",
        HealthState::Critical => "critical",
    }
}

fn health_cause_name(cause: HealthCause) -> &'static str {
    match cause {
        HealthCause::Fps => "fps",
        HealthCause::Rtt => "rtt",
        // Not transport loss, and saying "loss" cost a tester a whole session
        // hunting a network fault that did not exist: a run reporting
        // `loss=2602` had zero packet drops and delivered essentially every
        // host frame. What this cause actually measures is decoded frames that
        // never reached the screen — see `unpresented_basis_points`. Real
        // packet loss is reported separately as "loss epochs".
        HealthCause::Loss => "unpresented",
        HealthCause::InputLatency => "input_latency",
        HealthCause::Heartbeat => "heartbeat",
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub(super) fn classify_disconnect(error: &ConnectSmokeError) -> SessionEnd {
    classify_disconnect_at(error, Instant::now())
}

/// Developer-only (`doc-shots`): the session end the engine reports for
/// `error`, for a rendered scene that shows its outcome.
#[cfg(any(test, feature = "doc-shots"))]
#[must_use]
pub fn session_end_for(error: &ConnectSmokeError) -> SessionEnd {
    classify_disconnect(error)
}

/// Whether a session's devices may wait for the next connection: only after
/// a transient loss, never after the user closed the session (a
/// disconnect, a give-up, a quit).
fn devices_wait_after(outcome: &Result<SessionEnd, ConnectSmokeError>, closed: bool) -> bool {
    !closed
        && match outcome {
            Ok(end) => end.transient(),
            Err(error) => classify_disconnect(error).transient(),
        }
}

fn microphone_teardown_reason(outcome: &Result<SessionEnd, ConnectSmokeError>) -> &'static str {
    let reason = match outcome {
        Ok(end) => end.reason,
        Err(error) => classify_disconnect(error).reason,
    };
    match reason {
        DisconnectReason::Terminal(TerminalDisconnect::Manual) => "manual",
        DisconnectReason::Terminal(TerminalDisconnect::GracefulHostClose) => "host_closed",
        DisconnectReason::Transient(TransientTransportError::TimedOut) => "timeout",
        DisconnectReason::Transient(TransientTransportError::UnexpectedEof) => "unexpected_eof",
        DisconnectReason::Transient(_) => "transport_failure",
        DisconnectReason::Terminal(TerminalDisconnect::Authentication) => "authentication_failure",
        DisconnectReason::Terminal(TerminalDisconnect::TlsIdentity) => "tls_failure",
        DisconnectReason::Terminal(TerminalDisconnect::Resume(_)) => "resume_failure",
        DisconnectReason::Terminal(TerminalDisconnect::Configuration) => "configuration_failure",
        DisconnectReason::Terminal(TerminalDisconnect::HostRefused(_)) => "host_refused",
        DisconnectReason::Terminal(TerminalDisconnect::AccountSwitch(_)) => "account_switch",
        DisconnectReason::Terminal(TerminalDisconnect::Protocol) => "protocol_failure",
    }
}

fn classify_disconnect_at(error: &ConnectSmokeError, observed_at: Instant) -> SessionEnd {
    use std::io::ErrorKind;
    use tokio_tungstenite::tungstenite::{Error as WebSocketError, error::ProtocolError};

    if let Some(refusal) = setup_close_refusal(error) {
        return SessionEnd {
            reason: DisconnectReason::Terminal(TerminalDisconnect::HostRefused(refusal)),
            message: bounded_message(&error.to_string()),
            observed_at,
        };
    }
    let reason = match error {
        ConnectSmokeError::SessionClosed => DisconnectReason::Terminal(TerminalDisconnect::Manual),
        ConnectSmokeError::Timeout => {
            DisconnectReason::Transient(TransientTransportError::TimedOut)
        }
        ConnectSmokeError::NetworkReachability(failure) => match failure.class {
            arcen_session::network_reachability::ReachabilityFailureClass::HostUnreachable => {
                DisconnectReason::Transient(TransientTransportError::HostUnreachable)
            }
            arcen_session::network_reachability::ReachabilityFailureClass::NetworkUnreachable => {
                DisconnectReason::Transient(TransientTransportError::NetworkUnreachable)
            }
        },
        ConnectSmokeError::UnexpectedEof => {
            DisconnectReason::Transient(TransientTransportError::UnexpectedEof)
        }
        ConnectSmokeError::WebSocket(WebSocketError::Protocol(
            ProtocolError::ResetWithoutClosingHandshake,
        )) => DisconnectReason::Transient(TransientTransportError::UnexpectedEof),
        ConnectSmokeError::WebSocket(WebSocketError::Io(error)) => {
            let transient = match error.kind() {
                ErrorKind::UnexpectedEof => TransientTransportError::UnexpectedEof,
                ErrorKind::ConnectionReset => TransientTransportError::ConnectionReset,
                ErrorKind::TimedOut => TransientTransportError::TimedOut,
                ErrorKind::ConnectionRefused => TransientTransportError::ConnectionRefused,
                ErrorKind::NetworkUnreachable => TransientTransportError::NetworkUnreachable,
                ErrorKind::HostUnreachable => TransientTransportError::HostUnreachable,
                ErrorKind::ConnectionAborted => TransientTransportError::ConnectionAborted,
                ErrorKind::BrokenPipe => TransientTransportError::BrokenPipe,
                ErrorKind::NotConnected => TransientTransportError::NotConnected,
                ErrorKind::Interrupted | ErrorKind::WouldBlock => {
                    TransientTransportError::TransientIo
                }
                _ => {
                    return SessionEnd {
                        reason: DisconnectReason::Terminal(TerminalDisconnect::Protocol),
                        message: bounded_message(&error.to_string()),
                        observed_at,
                    };
                }
            };
            DisconnectReason::Transient(transient)
        }
        ConnectSmokeError::WebSocket(WebSocketError::ConnectionClosed)
        | ConnectSmokeError::ClosedByHost(_) => {
            DisconnectReason::Terminal(TerminalDisconnect::GracefulHostClose)
        }
        ConnectSmokeError::WebSocket(WebSocketError::Tls(_))
        | ConnectSmokeError::Tls(_)
        | ConnectSmokeError::TlsIdentity(_)
        | ConnectSmokeError::UntrustedIssuer(_)
        | ConnectSmokeError::CertificateUntrusted(_)
        | ConnectSmokeError::CertificateChanged(_) => {
            DisconnectReason::Terminal(TerminalDisconnect::TlsIdentity)
        }
        ConnectSmokeError::ResumeRejected { error_code, .. } => {
            DisconnectReason::Terminal(TerminalDisconnect::Resume(*error_code))
        }
        ConnectSmokeError::AuthFailed(_)
        | ConnectSmokeError::AuthDeclined
        | ConnectSmokeError::DisclaimerRequired => {
            DisconnectReason::Terminal(TerminalDisconnect::Authentication)
        }
        ConnectSmokeError::HostRefused { refusal, .. } => {
            DisconnectReason::Terminal(TerminalDisconnect::HostRefused(*refusal))
        }
        ConnectSmokeError::AccountSwitch { stop, .. } => {
            DisconnectReason::Terminal(TerminalDisconnect::AccountSwitch(*stop))
        }
        ConnectSmokeError::Url(_)
        | ConnectSmokeError::Randomness(_)
        | ConnectSmokeError::TransportUnavailable(_)
        | ConnectSmokeError::InputProtocolMismatch(_)
        | ConnectSmokeError::MultiMonitorUnsupported(_)
        | ConnectSmokeError::SessionSetupFailed(_)
        | ConnectSmokeError::VideoRequestRefused(_) => {
            DisconnectReason::Terminal(TerminalDisconnect::Configuration)
        }
        ConnectSmokeError::Json(_)
        | ConnectSmokeError::Clipboard(_)
        | ConnectSmokeError::InvalidDisclaimer(_)
        | ConnectSmokeError::UnexpectedFirstMessage(_)
        | ConnectSmokeError::NonTextMessage
        | ConnectSmokeError::ControlMessageTooLarge { .. }
        | ConnectSmokeError::HostMessagesOverflow { .. }
        | ConnectSmokeError::ResumeProtocol(_)
        | ConnectSmokeError::AccountSwitchProtocol(_)
        | ConnectSmokeError::Microphone(_)
        | ConnectSmokeError::WebSocket(_) => {
            DisconnectReason::Terminal(TerminalDisconnect::Protocol)
        }
    };
    SessionEnd {
        reason,
        message: bounded_message(&error.to_string()),
        observed_at,
    }
}

fn bounded_message(message: &str) -> String {
    const LIMIT: usize = 240;
    let mut output: String = message.chars().take(LIMIT).collect();
    if message.chars().count() > LIMIT {
        output.push('…');
    }
    output
}

/// Builds the `quality_settings` message sent right after `client_hello`,
/// carrying the Deck's requested depth, range and matrix alongside the
/// existing codec/chroma/fps
/// (`docs/architecture/color-fidelity.md`'s "Where colour lives" table), plus
/// the encode intent, which is orthogonal to all of them: it tells the host
/// what to optimise for, not what to encode.
fn rust_viewer_quality_settings(profile: &StreamProfile) -> QualitySettings {
    QualitySettings {
        quality_bias: 0.3,
        max_fps: profile.max_fps.clamp(1, 240),
        max_bandwidth_mbps: 25.0,
        codec: profile.codec.clone(),
        chroma: profile.chroma.clone(),
        video_selection: profile.video_selection,
        bit_depth: profile.bit_depth.clone(),
        color_range: profile.color_range.clone(),
        color_matrix: profile.color_matrix.clone(),
        transfer: profile.transfer.clone(),
        color_primaries: profile.color_primaries.clone(),
        encode_intent: profile.encode_intent.clone(),
        motion_priority: profile.motion_priority.clone(),
        force_lossless: false,
        intra_refresh: false,
        enable_audio: true,
        audio_bitrate_kbps: 128,
        ..QualitySettings::default()
    }
}

/// How long this connection waits for the host's answer to the credentials
/// (or resume) it sent. A sign-in waits for the host's own login
/// ([`crate::sign_in::sign_in_answer_wait`]); a resume is answered from a
/// session the host already holds and keeps the connection's deadline, so a
/// reconnect schedule is never held past its own window.
fn auth_answer_wait(auth: &SessionAuth, connection_timeout: Duration) -> Duration {
    match auth {
        SessionAuth::Resume(_) => connection_timeout,
        SessionAuth::Legacy | SessionAuth::InitialOptIn { .. } => {
            crate::sign_in::sign_in_answer_wait(connection_timeout)
        }
    }
}

/// Reads the host's answer to the credentials (or resume) this connection
/// sent, within [`auth_answer_wait`].
async fn recv_auth_answer<S>(
    ws: &mut S,
    auth: &SessionAuth,
    connection_timeout: Duration,
) -> Result<Value, ConnectSmokeError>
where
    S: Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let wait = auth_answer_wait(auth, connection_timeout);
    let started = tokio::time::Instant::now();
    tracing::info!(
        target: crate::log_target::TRANSPORT,
        wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        "waiting for the host to sign in",
    );
    let answer = recv_json(ws, wait).await;
    let elapsed = started.elapsed();
    if answer.is_ok() && elapsed > connection_timeout {
        tracing::info!(
            target: crate::log_target::TRANSPORT,
            elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            "the host took longer than a network step to sign in",
        );
    }
    answer
}

/// The host's `auth_result`, read as a relaying Pier service reads it
/// (shared `read_auth_result`): an answer of another type is the wrong
/// frame, never a sign-in.
fn read_auth_answer(answer: Value) -> Result<AuthResult, ConnectSmokeError> {
    arcen_protocol::messages::auth_result_from_value(answer).map_err(|refusal| match refusal {
        arcen_protocol::messages::AuthResultRefusal::AnotherMessage(kind) => {
            ConnectSmokeError::UnexpectedFirstMessage(
                kind.unwrap_or_else(|| "<missing>".to_owned()),
            )
        }
        arcen_protocol::messages::AuthResultRefusal::Malformed(error) => {
            ConnectSmokeError::Json(error)
        }
    })
}

pub async fn recv_json<S>(ws: &mut S, wait: Duration) -> Result<Value, ConnectSmokeError>
where
    S: Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let message = timeout(remaining, ws.next())
            .await
            .map_err(|_| ConnectSmokeError::Timeout)?
            .ok_or_else(|| ConnectSmokeError::ClosedByHost(String::new()))??;
        match message {
            Message::Text(text) if control_size_allowed(text.len()) => {
                return Ok(serde_json::from_str(&text)?);
            }
            Message::Binary(bytes) if control_size_allowed(bytes.len()) => {
                return Ok(serde_json::from_slice(&bytes)?);
            }
            Message::Text(text) => {
                return Err(ConnectSmokeError::ControlMessageTooLarge {
                    size: text.len(),
                    limit: MAX_INCOMING_CONTROL_SIZE,
                });
            }
            Message::Binary(bytes) => {
                return Err(ConnectSmokeError::ControlMessageTooLarge {
                    size: bytes.len(),
                    limit: MAX_INCOMING_CONTROL_SIZE,
                });
            }
            Message::Close(frame) => {
                let reason = frame
                    .map(|frame| frame.reason.to_string())
                    .filter(|reason| !reason.is_empty())
                    .map(|reason| format!(": {reason}"))
                    .unwrap_or_default();
                return Err(ConnectSmokeError::ClosedByHost(reason));
            }
            // Pings/pongs mid-handshake are keepalive, not the reply we await;
            // tungstenite queues the pong response internally.
            Message::Ping(_) | Message::Pong(_) => continue,
            _ => return Err(ConnectSmokeError::NonTextMessage),
        }
    }
}

fn control_size_allowed(size: usize) -> bool {
    size <= MAX_INCOMING_CONTROL_SIZE
}

#[cfg(test)]
mod tests {
    /// A capture stand-in with the platform streams' stop semantics: drop
    /// asks the worker to stop and reaps it off the caller's thread.
    struct TestMicrophoneStream {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl crate::microphone::MicrophoneStream for TestMicrophoneStream {
        fn stop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for TestMicrophoneStream {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = std::thread::spawn(move || {
                    let _ = thread.join();
                });
            }
        }
    }

    use super::*;
    use crate::runtime::clipboard_session::ClipboardItem;
    use arcen_protocol::messages::ClipboardContentKind;
    use arcen_protocol::wire::CLIPBOARD_CHUNK_PAYLOAD_BYTES;

    /// The UI recognises this failure by prefix in order to offer an inline
    /// recovery instead of leaving the user at a dead-end error (the
    /// pier-windows-software.example.internal field report: the host advertises `max_monitors: 1`,
    /// and the message told the user to change a setting they could not find
    /// from where they were standing). Editing the wording without updating
    /// the constant would silently remove that offer, so tie them together.
    #[test]
    fn multi_monitor_unsupported_message_keeps_its_recognisable_prefix() {
        let rendered = ConnectSmokeError::MultiMonitorUnsupported(
            "requested topology has 2 monitors but max_monitors advertises 1".to_string(),
        )
        .to_string();
        assert!(
            rendered.starts_with(MULTI_MONITOR_UNSUPPORTED_PREFIX),
            "the UI matches this failure by prefix; rendered message was: {rendered}",
        );
    }

    use arcen_protocol::messages::CLIENT_HELLO;
    use arcen_transport::quic::MonitorStreamPrefaceError;
    use arcen_transport::tls::{PinKind, TlsPin};
    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    fn untrusted_cert_info() -> CertInfo {
        CertInfo {
            endpoint: "probe.test:18443".to_string(),
            server_name: "probe.test".to_string(),
            peer_address: None,
            certificate_sha256: TlsPin::new(PinKind::CertificateSha256, [0x24; 32]),
            certificate_sha256_display: crate::runtime::tls::format_fingerprint(&[0x24; 32]),
            spki_sha256: TlsPin::new(PinKind::SubjectPublicKeyInfoSha256, [0x42; 32]),
            spki_sha256_display: crate::runtime::tls::format_fingerprint(&[0x42; 32]),
            not_before_epoch_secs: 1_700_000_000,
            not_after_epoch_secs: 1_800_000_000,
            cert_der_len: 512,
        }
    }

    /// Exact still image is asked for only while the user's switch is on.
    #[test]
    fn the_exact_still_image_capability_follows_the_setting() {
        let mut options = transport_test_options();
        options.exact_still_image = false;
        assert!(
            auth_response_with_metadata(AuthResponse::none(), &options)
                .lossless_refine_v1
                .is_none()
        );
        options.exact_still_image = true;
        let asked = auth_response_with_metadata(AuthResponse::none(), &options);
        let capability = asked
            .lossless_refine_v1
            .as_ref()
            .expect("the Deck decodes tiles");
        assert!(capability.accepts(arcen_protocol::refine::RefineDomain::Rgb));
    }

    #[test]
    fn the_desk_privacy_request_follows_the_setting() {
        let mut options = transport_test_options();
        assert!(options.keep_desk_private);
        assert_eq!(
            auth_response_with_metadata(AuthResponse::none(), &options)
                .desk_privacy_request
                .as_deref(),
            Some("private")
        );
        options.keep_desk_private = false;
        assert_eq!(
            auth_response_with_metadata(AuthResponse::none(), &options)
                .desk_privacy_request
                .as_deref(),
            Some("visible")
        );
    }

    /// `canvas_v1` is sent exactly when the request carries it: never for a
    /// Deck without a canvas executor or with the switch off.
    #[test]
    fn the_canvas_capability_follows_the_request() {
        let mut options = transport_test_options();
        for request in [
            crate::canvas::CanvasRequest::Unavailable,
            crate::canvas::CanvasRequest::Off,
        ] {
            options.canvas = request;
            assert!(
                auth_response_with_metadata(AuthResponse::none(), &options)
                    .canvas_v1
                    .is_none()
            );
        }
        options.canvas = crate::canvas::CanvasRequest::for_executor(
            Some(crate::present::CanvasExecutorFacts {
                max_canvas_px: 8_192,
            }),
            true,
            true,
            crate::canvas::DEFAULT_CACHE_MIB,
        );
        let asked = auth_response_with_metadata(AuthResponse::none(), &options);
        let capability = asked.canvas_v1.clone().expect("requested");
        assert_eq!(capability.max_canvas_px, 8_192);
        assert_eq!(capability.max_surfaces_per_monitor, 2);
    }

    /// Grading on a GPU without HEVC Main 4:4:4 10-bit (NVIDIA GRID
    /// V100D-16Q) goes out as Auto: the initial request, its pipeline and
    /// the later quality settings never ask for what the decoder lacks.
    #[test]
    fn a_preset_the_decoder_cannot_decode_is_never_requested() {
        let v100d = DecodeCapabilities {
            backend: crate::decode::DecoderBackendFamily::D3d11Video,
            h264: true,
            h265: true,
            main10: true,
            full_range: true,
            bt601_matrix: true,
            bt2020_ncl_matrix: true,
            hardware_accelerated: Some(true),
            ..DecodeCapabilities::default()
        };
        for preset in [
            crate::settings::StreamingPreset::Grading,
            crate::settings::StreamingPreset::Hdr,
        ] {
            let mut options = transport_test_options();
            options.services = Arc::new(crate::services::test_support::DecoderServices(v100d));
            let mut performance = crate::settings::PerformanceMode::Standard;
            let mut color = crate::settings::ColorFidelitySettings::default();
            preset.apply_to(&mut performance, &mut color);
            crate::connect_plan::apply_streaming_settings(&mut options.profile, performance, color);
            let mut ungated = options.profile.clone();
            keep_session_decodable(&mut options);
            let auth = auth_response_with_metadata(AuthResponse::none(), &options);
            let video = auth.initial_video.clone().expect("auth-time video request");
            assert_eq!(
                video.pipeline,
                Some(arcen_protocol::messages::StreamPipeline::Auto),
                "{preset:?}"
            );
            assert_eq!(video.quality.chroma, "yuv420");
            assert_eq!(video.quality.bit_depth, "8");
            assert_eq!(
                video.quality.video_selection,
                VideoSelectionIntent::AdaptivePerformance
            );
            assert!(!video.capabilities.yuv444);

            assert_eq!(
                crate::connect_plan::keep_profile_decodable(&mut ungated, &v100d),
                Some(preset.wire_pipeline().expect("a named preset"))
            );
            // The quality settings sent after the hello ask for the same.
            assert_eq!(
                rust_viewer_quality_settings(&options.profile),
                video.quality
            );
            assert_eq!(rust_viewer_quality_settings(&ungated), video.quality);
        }
        // A GPU that decodes HEVC Main 4:4:4 10-bit keeps Grading and HDR.
        let rtx = DecodeCapabilities {
            yuv444: true,
            ..v100d
        };
        let mut options = transport_test_options();
        options.services = Arc::new(crate::services::test_support::DecoderServices(rtx));
        let mut performance = crate::settings::PerformanceMode::Standard;
        let mut color = crate::settings::ColorFidelitySettings::default();
        crate::settings::StreamingPreset::Hdr.apply_to(&mut performance, &mut color);
        crate::connect_plan::apply_streaming_settings(&mut options.profile, performance, color);
        keep_session_decodable(&mut options);
        let auth = auth_response_with_metadata(AuthResponse::none(), &options);
        let video = auth
            .initial_video
            .as_ref()
            .expect("auth-time video request");
        assert_eq!(
            video.pipeline,
            Some(arcen_protocol::messages::StreamPipeline::Hdr)
        );
        assert_eq!(video.quality.chroma, "yuv444");
    }

    fn transport_test_options() -> ConnectOptions {
        ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "127.0.0.1".to_string(),
            port: 18_444,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(1),
            tls: TlsTrustConfig::system_ca(),
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: true,
            microphone_enabled: false,
            tablet_input_enabled: false,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        }
    }

    fn multi_monitor_test_topology(count: usize) -> arcen_media::RequestedMonitorTopology {
        use arcen_media::{Monitor, MonitorIdentity, RequestedMonitor, Rotation};
        let monitors = (0..count)
            .map(|index| {
                let monitor = Monitor {
                    identity: MonitorIdentity {
                        // Numeric so `legacy_client_monitor_id`'s
                        // `id.parse::<u32>()` succeeds and yields distinct
                        // legacy monitor ids across the topology.
                        id: (1000 + index).to_string(),
                        name: format!("Display {index}"),
                        vendor: 1,
                        model: 2,
                        serial: index as u32,
                    },
                    x: index as i32 * 960,
                    y: 0,
                    width_px: 1920,
                    height_px: 1080,
                    scale: 2.0,
                    refresh_hz: 60,
                    rotation: Rotation::Degrees0,
                    primary: index == 0,
                    width_mm: 300.0,
                    height_mm: 200.0,
                    color: None,
                };
                RequestedMonitor::new(monitor, 960, 540).expect("valid requested monitor")
            })
            .collect();
        arcen_media::RequestedMonitorTopology::new(monitors).expect("valid topology")
    }

    /// Same shape as [`multi_monitor_test_topology`] but with an explicit
    /// rotation and per-monitor physical size, standing in for whatever a
    /// Remote UI Scale transform already baked into `width_mm`/`height_mm`
    /// upstream (the macOS Deck's `ui::app::apply_remote_ui_scale_to_requested_topology`,
    /// applied once at connect time before `options.multi_monitor_topology`
    /// is ever frozen) -- this module's own responsibility is only to prove
    /// that whatever already-final topology `options` carries survives
    /// `send_resume_auth` byte-for-byte, not to re-test the scale transform's
    /// own math (already covered where it is applied, in `ui::app`'s tests).
    fn multi_monitor_test_topology_rotated_with_mm(
        count: usize,
        rotation: arcen_media::Rotation,
        width_mm: f32,
        height_mm: f32,
    ) -> arcen_media::RequestedMonitorTopology {
        use arcen_media::{Monitor, MonitorIdentity, RequestedMonitor};
        let monitors = (0..count)
            .map(|index| {
                let monitor = Monitor {
                    identity: MonitorIdentity {
                        id: (2000 + index).to_string(),
                        name: format!("Display {index}"),
                        vendor: 1,
                        model: 2,
                        serial: index as u32,
                    },
                    x: index as i32 * 960,
                    y: 0,
                    width_px: 1920,
                    height_px: 1080,
                    scale: 2.0,
                    refresh_hz: 60,
                    rotation,
                    primary: index == 0,
                    width_mm,
                    height_mm,
                    color: None,
                };
                RequestedMonitor::new(monitor, 960, 540).expect("valid requested monitor")
            })
            .collect();
        arcen_media::RequestedMonitorTopology::new(monitors).expect("valid topology")
    }

    impl crate::runtime::lanes::SecretSink
        for Pin<Box<dyn Sink<Message, Error = tokio_tungstenite::tungstenite::Error>>>
    {
        async fn send_secret(
            &mut self,
            text: Zeroizing<String>,
        ) -> Result<(), tokio_tungstenite::tungstenite::Error> {
            futures_util::SinkExt::send(self, Message::Text(String::clone(&text))).await
        }
    }

    /// Collects every message written through a mock `Sink<Message>` so
    /// `send_resume_auth`/`send_auth`'s actual wire output can be inspected
    /// directly, without a real socket.
    fn collecting_sink() -> (
        Pin<Box<dyn Sink<Message, Error = tokio_tungstenite::tungstenite::Error>>>,
        Arc<std::sync::Mutex<Vec<Message>>>,
    ) {
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sent_for_sink = Arc::clone(&sent);
        let sink = futures_util::sink::unfold(sent_for_sink, |sent, message: Message| async move {
            sent.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message);
            Ok::<_, tokio_tungstenite::tungstenite::Error>(sent)
        });
        (Box::pin(sink), sent)
    }

    /// Asserts exactly one text `AuthResponse` was written to `sent` and
    /// deserializes it.
    fn sole_sent_auth_response(sent: &Arc<std::sync::Mutex<Vec<Message>>>) -> AuthResponse {
        let messages = sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(messages.len(), 1, "exactly one setup message must be sent");
        let Message::Text(text) = &messages[0] else {
            panic!("expected a text auth response message");
        };
        serde_json::from_str(text).expect("valid AuthResponse JSON")
    }

    fn resume_test_attempt() -> ResumeAttempt {
        ResumeAttempt {
            holder_nonce: "test-holder-nonce".to_string(),
            grant: "test-resume-grant".to_string(),
            previous_sid: "sid-prev".to_string(),
            generation: 1,
            identity: crate::reconnect::ConnectionIdentity {
                endpoint: "quic://pier:18444".to_string(),
                security: "pin".to_string(),
                topology: "direct".to_string(),
            },
            attempt: 1,
            gap: Duration::from_millis(0),
        }
    }

    #[tokio::test]
    async fn quic_setup_failure_on_every_candidate_returns_the_setup_error_not_a_timeout() {
        let options = ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "127.0.0.1".to_string(),
            port: 9,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(30),
            tls: TlsTrustConfig::private_ca(std::path::PathBuf::from(
                "/nonexistent/arcen-test/missing-ca-bundle.pem",
            )),
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: false,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        };
        let started = Instant::now();
        let error = match open_quic_socket(&options, None, None).await {
            Ok(_) => panic!("a missing CA bundle cannot produce a connection"),
            Err(error) => error,
        };
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "setup failure must not wait for the connect deadline"
        );
        assert!(
            !matches!(
                error,
                ConnectSmokeError::Timeout | ConnectSmokeError::NetworkReachability(_)
            ),
            "expected the TLS setup error, got {error:?}"
        );
    }

    #[tokio::test]
    async fn send_resume_auth_reproduces_the_exact_multi_monitor_v1_request_sent_on_the_initial_attach()
     {
        // Ultimate/gate-readiness cross-client resume fix: whenever
        // `options.multi_monitor_topology` is negotiated, the resume
        // `AuthResponse` must carry a byte-equivalent `multi_monitor_v1`
        // sidecar to the one `send_auth` sent on the original attach --
        // including rotation and the already-UI-scaled physical mm size --
        // never a bare/legacy resume response that would desync the host's
        // committed multi-monitor roster expectations.
        let mut options = transport_test_options();
        let topology = multi_monitor_test_topology_rotated_with_mm(
            3,
            arcen_media::Rotation::Degrees90,
            111.5,
            222.25,
        );
        options.multi_monitor_topology = Some(
            crate::runtime::multi_monitor::RequestedMultiMonitorSelection {
                topology,
                safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
                full_color_display_ids: Vec::new(),
            },
        );
        let auth_request = multi_monitor_test_auth_request()
            .with_multi_monitor_v1_offer(
                arcen_protocol::messages::AuthMultiMonitorOfferMsg::new(
                    4,
                    vec![
                        arcen_protocol::messages::RotationMsg::Degrees0,
                        arcen_protocol::messages::RotationMsg::Degrees90,
                    ],
                    vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
                )
                .expect("valid offer"),
            )
            .expect("offer attaches");

        // What `send_auth` itself would produce on the *initial* attach,
        // using the identical shared `apply_multi_monitor_negotiation` core.
        let (initial, _) = apply_multi_monitor_negotiation(
            AuthResponse::password("user", "pass"),
            &options,
            &auth_request,
        )
        .expect("initial attach negotiation must succeed");

        // What `send_resume_auth` produces on a later resume, given the
        // exact same frozen `options` (as `drive_reconnect`'s own
        // `credential_free_clone` always threads through unchanged) and a
        // fresh -- but still sufficient -- resume-time offer.
        let session_auth = SessionAuth::Resume(resume_test_attempt());
        let (mut sink, sent) = collecting_sink();
        let session_log_id = CorrelationId::from_uuid_v4_bytes([3; 16]);
        send_resume_auth(
            &mut sink,
            &options,
            &session_auth,
            &auth_request,
            &session_log_id,
            None,
            None,
        )
        .await
        .expect("resume negotiation with a sufficient offer must succeed");
        let resumed = sole_sent_auth_response(&sent);

        assert_eq!(
            serde_json::to_string(&resumed.multi_monitor_v1).unwrap(),
            serde_json::to_string(&initial.multi_monitor_v1).unwrap(),
            "resume must carry a byte-equivalent multi_monitor_v1 sidecar to the initial attach",
        );
        assert_eq!(resumed.multi_monitor_v1, initial.multi_monitor_v1);
        assert_eq!(resumed.monitors, initial.monitors);
        assert_eq!(resumed.displays_mode, initial.displays_mode);
        assert_eq!(resumed.screen_width, initial.screen_width);
        assert_eq!(resumed.screen_height, initial.screen_height);
        assert_eq!(
            resumed
                .multi_monitor_v1
                .as_ref()
                .expect("negotiated")
                .carriers(),
            initial
                .multi_monitor_v1
                .as_ref()
                .expect("negotiated")
                .carriers(),
        );
        // Still a genuine credential-free resume response, not the password
        // path it was derived alongside.
        assert_eq!(resumed.method, "resume");
        assert_eq!(
            resumed.resume_holder_nonce.as_deref(),
            Some("test-holder-nonce")
        );
    }

    #[tokio::test]
    async fn send_resume_auth_fails_closed_and_sends_nothing_when_the_resume_offer_is_missing() {
        // A host that no longer advertises multi-monitor-v1 at all by the
        // time the resume attempt's own `AuthRequest` arrives (an old/
        // rolled-back host, or a config change while disconnected) must
        // never cause a bare/legacy (`multi_monitor_v1: None`) resume
        // response to go out -- that would silently desync the host's own
        // still-committed multi-monitor roster. `send_resume_auth` must fail
        // cleanly instead, letting the caller fall back to full
        // authentication.
        let mut options = transport_test_options();
        options.multi_monitor_topology = Some(
            crate::runtime::multi_monitor::RequestedMultiMonitorSelection {
                topology: multi_monitor_test_topology(2),
                safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
                full_color_display_ids: Vec::new(),
            },
        );
        let auth_request = multi_monitor_test_auth_request();
        let session_auth = SessionAuth::Resume(resume_test_attempt());
        let (mut sink, sent) = collecting_sink();
        let session_log_id = CorrelationId::from_uuid_v4_bytes([4; 16]);

        let error = send_resume_auth(
            &mut sink,
            &options,
            &session_auth,
            &auth_request,
            &session_log_id,
            None,
            None,
        )
        .await
        .expect_err("a missing resume-time offer must fail the resume cleanly");

        assert!(matches!(
            error,
            ConnectSmokeError::MultiMonitorUnsupported(_)
        ));
        assert!(
            sent.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "no resume auth message -- legacy or otherwise -- may ever be sent once the \
             negotiated multi-monitor-v1 sidecar cannot be reproduced",
        );
    }

    #[tokio::test]
    async fn a_resume_against_a_smaller_offer_asks_for_a_request_its_grant_does_not_cover() {
        // The resume-time offer has shrunk below the originally negotiated
        // monitor count. The Deck asks for the monitors it offers, but that
        // is a different request from the one the grant was bound to, so
        // the host refuses the resume and the Deck signs in afresh: never a
        // resumed session quietly reduced to a subset.
        let mut options = transport_test_options();
        options.multi_monitor_topology = Some(
            crate::runtime::multi_monitor::RequestedMultiMonitorSelection {
                topology: multi_monitor_test_topology(4),
                safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
                full_color_display_ids: Vec::new(),
            },
        );
        let offering = |max_monitors| {
            multi_monitor_test_auth_request()
                .with_multi_monitor_v1_offer(
                    arcen_protocol::messages::AuthMultiMonitorOfferMsg::new(
                        max_monitors,
                        vec![arcen_protocol::messages::RotationMsg::Degrees0],
                        vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
                    )
                    .expect("valid offer"),
                )
                .expect("offer attaches")
        };
        let session_auth = SessionAuth::Resume(resume_test_attempt());
        let session_log_id = CorrelationId::from_uuid_v4_bytes([5; 16]);
        let mut asked = Vec::new();
        for max_monitors in [4, 2] {
            let (mut sink, sent) = collecting_sink();
            let layout = send_resume_auth(
                &mut sink,
                &options,
                &session_auth,
                &offering(max_monitors),
                &session_log_id,
                None,
                None,
            )
            .await
            .expect("the resume asks for the monitors the offer allows");
            assert_eq!(layout.map(|layout| layout.display_count()), Some(4));
            asked.push(sole_sent_auth_response(&sent));
        }

        let count = |response: &AuthResponse| {
            response
                .multi_monitor_v1
                .as_ref()
                .expect("negotiated")
                .requested_topology()
                .monitors()
                .len()
        };
        assert_eq!((count(&asked[0]), count(&asked[1])), (4, 2));
        assert_ne!(
            arcen_protocol::served_layout::resume_request_digest(&asked[1]).unwrap(),
            arcen_protocol::served_layout::resume_request_digest(&asked[0]).unwrap(),
            "the host must see a request other than the one its grant was bound to",
        );
    }

    #[tokio::test]
    async fn send_resume_auth_is_unaffected_by_multi_monitor_negotiation_for_a_legacy_session() {
        // Primary-only/windowed/single-display sessions never populate
        // `multi_monitor_topology`, so resume must stay exactly as it was
        // before this fix -- a plain credential-free resume response with
        // no `multi_monitor_v1` sidecar at all, regardless of whatever the
        // host's resume-time offer happens to be.
        let options = transport_test_options();
        assert!(options.multi_monitor_topology.is_none());
        let auth_request = multi_monitor_test_auth_request();
        let session_auth = SessionAuth::Resume(resume_test_attempt());
        let (mut sink, sent) = collecting_sink();
        let session_log_id = CorrelationId::from_uuid_v4_bytes([6; 16]);

        send_resume_auth(
            &mut sink,
            &options,
            &session_auth,
            &auth_request,
            &session_log_id,
            None,
            None,
        )
        .await
        .expect("legacy/single-monitor resume must be entirely unaffected");

        let resumed = sole_sent_auth_response(&sent);
        assert!(resumed.multi_monitor_v1.is_none());
        assert_eq!(resumed.method, "resume");
        assert_eq!(
            resumed.resume_holder_nonce.as_deref(),
            Some("test-holder-nonce")
        );
    }

    fn multi_monitor_test_auth_request() -> AuthRequest {
        AuthRequest {
            msg_type: arcen_protocol::messages::AUTH_REQUEST.to_string(),
            auth_methods: vec!["password".to_string()],
            challenge: "challenge".to_string(),
            salt: String::new(),
            auth_mode: None,
            disclaimer: None,
            sign_in_disclaimer: None,
            multi_monitor_v1: None,
        }
    }

    #[test]
    fn multi_monitor_negotiation_is_a_no_op_when_not_requested() {
        // Primary-only/windowed/single-display Match Layout never populate
        // `multi_monitor_topology`, so this must be an exact passthrough —
        // legacy compatibility is unaffected by this tranche's wiring.
        let options = transport_test_options();
        assert!(options.multi_monitor_topology.is_none());
        let auth_request = multi_monitor_test_auth_request();
        let response = AuthResponse::password("user", "pass");
        let (unchanged, layout) =
            apply_multi_monitor_negotiation(response.clone(), &options, &auth_request)
                .expect("no-op negotiation cannot fail");
        assert_eq!(layout, None);
        assert_eq!(unchanged.displays_mode, response.displays_mode);
        assert_eq!(unchanged.monitors, response.monitors);
        assert!(unchanged.multi_monitor_v1.is_none());
    }

    #[test]
    fn multi_monitor_negotiation_fails_closed_when_the_host_never_offered_it() {
        // Match My Layout with more than one local display, but the host's
        // `AuthRequest` carries no `multi_monitor_v1` offer: `send_auth` must
        // fail the connection with a typed unsupported-host error rather than
        // silently sending only the primary display.
        let mut options = transport_test_options();
        options.multi_monitor_topology = Some(
            crate::runtime::multi_monitor::RequestedMultiMonitorSelection {
                topology: multi_monitor_test_topology(2),
                safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
                full_color_display_ids: Vec::new(),
            },
        );
        let auth_request = multi_monitor_test_auth_request();
        let response = AuthResponse::password("user", "pass");

        let error = apply_multi_monitor_negotiation(response, &options, &auth_request)
            .expect_err("a legacy host with no offer must fail the connection");
        assert!(matches!(
            error,
            ConnectSmokeError::MultiMonitorUnsupported(_)
        ));
    }

    #[test]
    fn a_smaller_offer_is_asked_for_what_it_offers_and_compared_with_the_whole_layout() {
        // The host offers two of the Deck's four monitors: the Deck asks for
        // its primary and the next one in its roster, never above the offer,
        // and compares the served layout with all four, so the two left out
        // are named in its display note rather than served silently.
        let mut options = transport_test_options();
        options.multi_monitor_topology = Some(
            crate::runtime::multi_monitor::RequestedMultiMonitorSelection {
                topology: multi_monitor_test_topology(4),
                safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
                full_color_display_ids: Vec::new(),
            },
        );
        let auth_request = multi_monitor_test_auth_request()
            .with_multi_monitor_v1_offer(
                arcen_protocol::messages::AuthMultiMonitorOfferMsg::new(
                    2,
                    vec![arcen_protocol::messages::RotationMsg::Degrees0],
                    vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
                )
                .expect("valid offer"),
            )
            .expect("offer attaches");
        let response = AuthResponse::password("user", "pass");

        let (negotiated, layout) =
            apply_multi_monitor_negotiation(response, &options, &auth_request)
                .expect("an offer below the local display count asks for what it offers");
        let asked = negotiated.multi_monitor_v1.as_ref().expect("a sidecar");
        assert_eq!(asked.requested_topology().monitors().len(), 2);
        assert!(asked.requested_topology().primary().is_primary);
        assert_eq!(
            negotiated.monitors.len(),
            2,
            "the legacy roster follows the sidecar"
        );
        assert_eq!(layout.map(|layout| layout.display_count()), Some(4));
    }

    #[test]
    fn multi_monitor_negotiation_attaches_the_sidecar_when_the_host_offer_covers_it() {
        let mut options = transport_test_options();
        options.multi_monitor_topology = Some(
            crate::runtime::multi_monitor::RequestedMultiMonitorSelection {
                topology: multi_monitor_test_topology(4),
                safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
                full_color_display_ids: Vec::new(),
            },
        );
        let auth_request = multi_monitor_test_auth_request()
            .with_multi_monitor_v1_offer(
                arcen_protocol::messages::AuthMultiMonitorOfferMsg::new(
                    4,
                    vec![arcen_protocol::messages::RotationMsg::Degrees0],
                    vec![arcen_protocol::messages::MultiMonitorCarrierMsg::MuxedReliableStream],
                )
                .expect("valid offer"),
            )
            .expect("offer attaches");
        let response = AuthResponse::password("user", "pass");

        let (negotiated, layout) =
            apply_multi_monitor_negotiation(response, &options, &auth_request)
                .expect("a sufficient host offer must succeed");
        assert_eq!(
            layout,
            LayoutRequest::from_auth_response(&negotiated),
            "an offer that covers the layout is compared with exactly what was sent",
        );
        assert_eq!(negotiated.displays_mode, "match_layout");
        assert_eq!(negotiated.monitors.len(), 4);
        assert!(negotiated.multi_monitor_v1.is_some());
    }

    #[test]
    fn quic_tofu_capture_remains_a_typed_certificate_event() {
        let info = untrusted_cert_info();
        let mut options = transport_test_options();
        options.tls = TlsTrustConfig::tofu_probe("probe.test:18444");
        options.tls.set_captured_certificate_for_test(info.clone());

        let mapped = map_captured_certificate_error(
            &options,
            ConnectSmokeError::TlsIdentity(TOFU_CAPTURE_REJECT_ERROR.to_string()),
        );
        let (tx, mut events) = mpsc::unbounded_channel();
        publish_session_result(Err(mapped), &tx);

        assert!(matches!(
            events.try_recv(),
            Ok(SessionEvent::CertificateUntrusted(captured)) if captured == info
        ));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn tofu_reject_without_a_capture_stays_a_tls_error() {
        let options = transport_test_options();
        let mapped = map_captured_certificate_error(
            &options,
            ConnectSmokeError::TlsIdentity(TOFU_CAPTURE_REJECT_ERROR.to_string()),
        );

        assert!(matches!(mapped, ConnectSmokeError::TlsIdentity(_)));
    }

    #[test]
    fn client_hello_advertises_quic_only() {
        let sid = CorrelationId::from_uuid_v4_bytes([9; 16]);
        let hello = client_hello_with_metadata(&transport_test_options(), &sid);
        assert_eq!(
            hello.transport_capabilities,
            vec![arcen_protocol::CAPABILITY_TRANSPORT_QUIC.to_string()]
        );
        assert_eq!(
            hello.input_capabilities.region_input,
            InputCapabilityAvailability::Available
        );
    }

    /// #461: the Pier's first answer refusing the offered tablet by name is
    /// remembered, and the next connection to that Pier version keeps the
    /// ticked tablet here; an update of the Pier, an answer that does not
    /// name it, or "the first tablet" asks again.
    #[cfg(feature = "native-tablet")]
    #[test]
    fn a_tablet_the_pier_refused_by_name_is_not_offered_to_it_again() {
        use crate::hid_devices::ForwardChoice;
        let folder = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("arcen-refused-tablet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let config = Some(folder.as_path());
        let host = "203.0.113.10:18444";
        let tablet = arcen_protocol::messages::UsbHardDeviceMsg {
            vendor_id: 0x056a,
            product_id: 0x0315,
            bcd_device: 0x0100,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: Vec::new(),
            serial_number: None,
        };
        let ticked = ForwardChoice::device(0x056a, 0x0315, None, true);
        let refused = |reason: &str| arcen_protocol::messages::TabletModeResultMsg {
            requested: TabletModeMsg::UsbTabletBridge,
            active: TabletModeMsg::DisabledMouseCompat,
            accepted: false,
            reason: arcen_protocol::messages::TabletModeReason::try_from(reason.to_owned())
                .unwrap(),
            reconnect_required: true,
            ..arcen_protocol::messages::TabletModeResultMsg::default()
        };
        let no_reader = "Native tablet (USB bridged) refused: this tablet (056a:0315) sends \
                         its pen in a vendor format this Pier has no reader for yet";

        assert_eq!(
            remembered_tablet_refusal(config, host, "0.22.2", &ticked),
            None
        );
        remember_tablet_refusal(
            config,
            host,
            "0.22.2",
            &tablet,
            &refused("Native tablet (USB bridged) unavailable: no Windows Ink pen device"),
        );
        assert_eq!(
            remembered_tablet_refusal(config, host, "0.22.2", &ticked),
            None
        );
        remember_tablet_refusal(config, host, "0.22.2", &tablet, &refused(no_reader));
        let (tick, reason) = remembered_tablet_refusal(config, host, "0.22.2", &ticked).unwrap();
        assert_eq!(Some(&tick), ticked.tablet());
        assert_eq!(reason, no_reader);
        assert_eq!(
            remembered_tablet_refusal(config, host, "0.22.3", &ticked),
            None
        );
        assert_eq!(
            remembered_tablet_refusal(config, host, "0.22.2", &ForwardChoice::first_tablet()),
            None
        );
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_forwarded_tablet_that_was_not_captured_asks_for_tablet_support() {
        let sid = CorrelationId::from_uuid_v4_bytes([7; 16]);
        let mut options = transport_test_options();
        options.tablet_mode_requested = TabletModeMsg::UsbTabletBridge;
        options.tablet_input_enabled = false;
        options.usb_forward = crate::hid_devices::ForwardChoice::first_tablet();
        // Not captured (the Pier offered no bridge, or the component did
        // not take it): Tablet support, with its typed pen offered.
        let asked = asked_tablet_mode(&options, None);
        assert_eq!(asked, TabletModeMsg::LocalTermination);
        let hello = client_hello_with_usb_device(&options, &sid, asked, None);
        assert_eq!(hello.tablet_mode_requested, TabletModeMsg::LocalTermination);
        assert_eq!(
            hello.input_capabilities,
            deck_input_capabilities(true, options.services.captures_typed_pen())
        );
        assert_eq!(
            hello.supports_pen,
            hello.input_capabilities.pen == InputCapabilityAvailability::Available
        );
        let mut disabled_options = options.clone();
        disabled_options.tablet_input_enabled = false;
        disabled_options.tablet_mode_requested = TabletModeMsg::DisabledMouseCompat;
        let disabled = client_hello_with_metadata(&disabled_options, &sid);
        assert!(!disabled.supports_pen);
        assert_eq!(
            disabled.input_capabilities.pen,
            InputCapabilityAvailability::Unavailable
        );
        // A command line asking for the bridge forwards the first tablet,
        // where the system may use the component; nothing elsewhere.
        options.usb_forward = crate::hid_devices::ForwardChoice::nothing();
        assert!(!options.services.native_tablet_supported());
        assert!(forwarded_choice(&options).is_empty());
        #[cfg(feature = "native-tablet")]
        {
            options.services = Arc::new(UsbSystemServices {
                system: arcen_usb_bridge::NativeUsbSystem::Supported,
                captures: std::sync::atomic::AtomicUsize::new(0),
            });
            assert_eq!(
                options.forwarded_choice(),
                crate::hid_devices::ForwardChoice::first_tablet()
            );
        }
        // Another device leaves the pen on Tablet support.
        options.tablet_mode_requested = TabletModeMsg::LocalTermination;
        options.usb_forward = crate::hid_devices::ForwardChoice::device(0x1234, 1, None, false);
        assert_eq!(
            asked_tablet_mode(&options, None),
            TabletModeMsg::LocalTermination
        );
    }

    #[test]
    fn client_hello_capability_flags_come_from_the_probe_not_the_requested_profile() {
        // Pure-logic mapping test (no real `VTDecompressionSession` needed):
        // a fabricated probe result stands in for what a real macOS probe
        // would return, and every flag `apply_decode_capabilities` sets must
        // come from it verbatim.
        let capabilities = DecodeCapabilities {
            backend: crate::decode::DecoderBackendFamily::VideoToolbox,
            h264: true,
            h265: true,
            av1: false,
            yuv444: true,
            main10: true,
            main12: false,
            full_range: true,
            identity_matrix: false,
            bt601_matrix: true,
            bt2020_ncl_matrix: true,
            hardware_accelerated: Some(true),
        };
        let hello = apply_decode_capabilities(ClientHelloMsg::default(), capabilities);
        assert!(hello.supports_h264);
        assert!(hello.supports_h265);
        assert!(!hello.supports_av1);
        assert!(hello.supports_yuv444);
        assert!(hello.supports_main10);
        assert!(!hello.supports_main12);
        assert!(hello.supports_full_range);
        assert!(!hello.supports_identity_matrix);
        assert!(hello.supports_bt601_matrix);
        assert!(hello.supports_bt2020_ncl_matrix);
        assert!(
            hello.supports_srgb_transfer,
            "every SDR transfer is presented as sRGB, so the Deck claims srgb"
        );
        assert_eq!(hello.decoder_backend, "videotoolbox-hw");
    }

    #[test]
    fn client_hello_conservatively_reports_no_capability_when_the_probe_finds_none() {
        // The honest fallback: a probe result where nothing decoded must
        // never leave any capability flag `true`, and must say so in
        // `decoder_backend` rather than the old hardcoded empty string.
        let hello =
            apply_decode_capabilities(ClientHelloMsg::default(), DecodeCapabilities::default());
        assert!(!hello.supports_h264);
        assert!(!hello.supports_h265);
        assert!(!hello.supports_av1);
        assert!(!hello.supports_yuv444);
        assert!(!hello.supports_main10);
        assert!(!hello.supports_main12);
        assert!(!hello.supports_full_range);
        assert!(!hello.supports_identity_matrix);
        assert!(!hello.supports_bt601_matrix);
        assert!(!hello.supports_bt2020_ncl_matrix);
        assert_eq!(hello.decoder_backend, "unsupported");
    }

    #[test]
    fn client_hello_capability_flags_do_not_vary_with_the_requested_profile() {
        // This is the bug `w3-real-caps` fixes: `supports_main10` etc. used
        // to read `options.profile` directly, so two connections requesting
        // different depths would advertise different capabilities even
        // though both route through the exact same, process-cached probe of
        // this one Mac. Whatever this build's real probe finds, it must not
        // depend on what THIS connection happens to request -- the actual
        // request rides `quality_settings`, sent right after `client_hello`.
        // `ConnectOptions` implements `Drop` (it zeroizes `password`), so its
        // fields are set individually here rather than via `..` update
        // syntax, which cannot move out of a `Drop` type.
        let sid = CorrelationId::from_uuid_v4_bytes([9; 16]);
        let mut ten_bit = transport_test_options();
        ten_bit.profile = StreamProfile {
            bit_depth: "10".to_string(),
            ..StreamProfile::default()
        };
        let eight_bit = transport_test_options(); // default profile: 8-bit/limited/bt709

        let ten_bit_hello = client_hello_with_metadata(&ten_bit, &sid);
        let eight_bit_hello = client_hello_with_metadata(&eight_bit, &sid);

        assert_eq!(ten_bit_hello.supports_h264, eight_bit_hello.supports_h264);
        assert_eq!(ten_bit_hello.supports_h265, eight_bit_hello.supports_h265);
        assert_eq!(ten_bit_hello.supports_av1, eight_bit_hello.supports_av1);
        assert_eq!(
            ten_bit_hello.supports_yuv444,
            eight_bit_hello.supports_yuv444
        );
        assert_eq!(
            ten_bit_hello.supports_main10,
            eight_bit_hello.supports_main10
        );
        assert_eq!(
            ten_bit_hello.supports_main12,
            eight_bit_hello.supports_main12
        );
        assert_eq!(
            ten_bit_hello.supports_full_range,
            eight_bit_hello.supports_full_range
        );
        assert_eq!(
            ten_bit_hello.supports_identity_matrix,
            eight_bit_hello.supports_identity_matrix
        );
        assert_eq!(
            ten_bit_hello.supports_bt601_matrix,
            eight_bit_hello.supports_bt601_matrix
        );
        assert_eq!(
            ten_bit_hello.supports_bt2020_ncl_matrix,
            eight_bit_hello.supports_bt2020_ncl_matrix
        );
        assert_eq!(
            ten_bit_hello.decoder_backend,
            eight_bit_hello.decoder_backend
        );
    }

    #[test]
    fn server_transport_requires_explicit_quic_negotiation() {
        let mut hello: ServerHelloMsg =
            serde_json::from_value(serde_json::json!({"type": SERVER_HELLO})).unwrap();
        let refused = validate_server_transport(&transport_test_options(), &hello)
            .expect_err("a hello without a transport is refused");
        assert!(refused.to_string().contains("received none"), "{refused}");
        hello.negotiated_transport = Some("transport:wss-v1".to_string());
        assert!(validate_server_transport(&transport_test_options(), &hello).is_err());
        hello.negotiated_transport = Some(arcen_protocol::CAPABILITY_TRANSPORT_QUIC.to_string());
        assert!(validate_server_transport(&transport_test_options(), &hello).is_ok());
    }

    /// The two failures a user can actually act on must say so, and the one
    /// that is *not* a permission problem must not be advertised as one.
    #[cfg(feature = "experimental-raw-hid")]
    #[test]
    fn hid_failures_carry_a_remedy_only_where_one_is_known() {
        let exclusive = hid_error_remedy("exclusive_access").expect("owned device has a remedy");
        assert!(
            exclusive.contains("restart") || exclusive.contains("replug"),
            "exclusive access is a transient ownership state, so the remedy is to make \
             the current holder let go, not to uninstall anything: {exclusive}",
        );
        assert!(
            !exclusive.contains("Input Monitoring"),
            "exclusive access is not a permission problem and must not send the reader \
             to re-grant a permission they already have: {exclusive}",
        );

        for denial in ["permission_denied", "not_permitted"] {
            let remedy = hid_error_remedy(denial).expect("a denial has a remedy");
            assert!(
                remedy.contains("Input Monitoring"),
                "{denial} is the permission gate: {remedy}",
            );
        }

        // No invented advice for failures whose cause is not established.
        assert_eq!(hid_error_remedy("open_failed"), None);
        assert_eq!(hid_error_remedy("open_failed_despite_grant"), None);
        assert_eq!(hid_error_remedy("matching_dictionary"), None);
    }

    #[cfg(feature = "experimental-raw-hid")]
    #[test]
    fn tcc_permission_lifecycle_is_deduplicated_per_process() {
        let deduper = PermissionEventDeduper::new();
        assert!(deduper.claim(LifecycleEventKind::PermissionDenied));
        assert!(!deduper.claim(LifecycleEventKind::PermissionDenied));
        assert!(deduper.claim(LifecycleEventKind::PermissionGranted));
        assert!(!deduper.claim(LifecycleEventKind::PermissionGranted));
    }

    #[test]
    fn match_layout_requires_server_region_input_v1_capability() {
        let mut options = transport_test_options();
        options.multi_monitor_topology = Some(
            crate::runtime::multi_monitor::RequestedMultiMonitorSelection {
                topology: multi_monitor_test_topology(2),
                safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
                full_color_display_ids: Vec::new(),
            },
        );
        let mut hello: ServerHelloMsg =
            serde_json::from_value(serde_json::json!({"type": SERVER_HELLO})).unwrap();
        assert!(validate_server_region_input(&options, &hello).is_err());

        hello.input_protocol_version = INPUT_PROTOCOL_VERSION;
        hello.input_capabilities.region_input = InputCapabilityAvailability::Available;
        assert!(validate_server_region_input(&options, &hello).is_ok());

        let legacy_options = transport_test_options();
        hello.input_protocol_version = 0;
        hello.input_capabilities.region_input = InputCapabilityAvailability::Unknown;
        assert!(validate_server_region_input(&legacy_options, &hello).is_ok());
    }

    #[test]
    fn a_single_display_also_refuses_an_incompatible_input_revision() {
        let mut hello: ServerHelloMsg =
            serde_json::from_value(serde_json::json!({"type": SERVER_HELLO})).unwrap();
        for revision in [0, 4, 6] {
            hello.input_protocol_version = revision;
            let refusal = validate_server_input_protocol(&hello).unwrap_err();
            assert!(matches!(
                refusal,
                ConnectSmokeError::InputProtocolMismatch(_)
            ));
            assert!(refusal.to_string().contains("update both peers"));
        }
        hello.input_protocol_version = arcen_protocol::messages::INPUT_PROTOCOL_VERSION;
        assert!(validate_server_input_protocol(&hello).is_ok());
    }

    #[test]
    fn reconnect_lifecycle_uses_controller_attempt_and_gap() {
        let attempt = ResumeAttempt {
            holder_nonce: "nonce".to_string(),
            grant: "grant".to_string(),
            previous_sid: "sid-1".to_string(),
            generation: 7,
            identity: crate::reconnect::ConnectionIdentity {
                endpoint: "quic://pier:18444".to_string(),
                security: "pin".to_string(),
                topology: "direct".to_string(),
            },
            attempt: 2,
            gap: Duration::from_millis(875),
        };
        let fields = reconnect_lifecycle_fields(&attempt);
        assert_eq!(
            fields.as_map().get("attempt"),
            Some(&FieldValue::Integer(2))
        );
        assert_eq!(
            fields.as_map().get("gap_ms"),
            Some(&FieldValue::Integer(875))
        );
    }

    #[test]
    fn heartbeat_transition_uses_real_value_and_recovery_duration() {
        let mut tracker = HealthTracker::default();
        let mut degraded_since_ms = None;
        let critical_sample = arcen_telemetry::QosSample {
            timestamp_ms: 1_000,
            heartbeat_misses: Some(3),
            ..arcen_telemetry::QosSample::default()
        };
        let critical = arcen_telemetry::assess_health(
            &critical_sample,
            &arcen_telemetry::QosTargets::default(),
        );
        assert!(
            health_transition_fields(
                &mut tracker,
                &mut degraded_since_ms,
                1_000,
                &critical,
                &critical_sample,
            )
            .is_none()
        );
        let (kind, fields, _) = health_transition_fields(
            &mut tracker,
            &mut degraded_since_ms,
            2_000,
            &critical,
            &critical_sample,
        )
        .unwrap();
        assert_eq!(kind, LifecycleEventKind::HealthCritical);
        assert_eq!(
            fields.as_map().get("dominant_cause"),
            Some(&FieldValue::String("heartbeat".to_owned()))
        );
        assert_eq!(fields.as_map().get("value"), Some(&FieldValue::Integer(3)));
        assert_eq!(
            fields.as_map().get("threshold"),
            Some(&FieldValue::Integer(3))
        );

        let healthy_sample = arcen_telemetry::QosSample {
            timestamp_ms: 3_000,
            fps_actual: Some(60),
            fps_target: Some(60),
            frames_decoded: Some(300),
            frames_presented: Some(300),
            heartbeat_misses: Some(0),
            ..arcen_telemetry::QosSample::default()
        };
        let healthy = arcen_telemetry::assess_health(
            &healthy_sample,
            &arcen_telemetry::QosTargets::default(),
        );
        assert!(
            health_transition_fields(
                &mut tracker,
                &mut degraded_since_ms,
                3_000,
                &healthy,
                &healthy_sample,
            )
            .is_none()
        );
        let (kind, fields, _) = health_transition_fields(
            &mut tracker,
            &mut degraded_since_ms,
            4_000,
            &healthy,
            &healthy_sample,
        )
        .unwrap();
        assert_eq!(kind, LifecycleEventKind::HealthOk);
        assert_eq!(
            fields.as_map().get("degraded_duration_ms"),
            Some(&FieldValue::Integer(2_000))
        );
    }

    #[test]
    fn client_session_end_contains_complete_aggregate_summary() {
        let telemetry = ClientTelemetry::default();
        let mut window = telemetry.window(0);
        telemetry.record_media(120, 120, 4, 0, Duration::from_millis(2));
        for _ in 0..120 {
            telemetry.record_presented(Duration::from_millis(1));
        }
        telemetry.record_rtt(Duration::from_millis(20));
        telemetry.record_rtt(Duration::from_millis(40));
        telemetry.record_reconnect();
        let _ = telemetry.snapshot(&mut window, None, 2_000, 60, 3);
        telemetry.record_committed_health(Some(HealthState::Critical));

        let fields = client_session_end_fields(&telemetry, Duration::from_secs(2), "user_quit");
        assert_eq!(
            fields.as_map().get("avg_fps"),
            Some(&FieldValue::Integer(60))
        );
        assert_eq!(
            fields.as_map().get("avg_rtt_ms"),
            Some(&FieldValue::Integer(30))
        );
        assert_eq!(
            fields.as_map().get("worst_health"),
            Some(&FieldValue::String("critical".to_owned()))
        );
        assert_eq!(
            fields.as_map().get("reconnects"),
            Some(&FieldValue::Integer(1))
        );
    }

    #[test]
    fn a_disabled_result_is_the_pier_stopping_the_microphone_not_a_renegotiation() {
        // Every Pier stops a microphone mid-session with a disabled result;
        // the Deck records it as the Pier's stop, as it does a legacy
        // `microphone_stream_stop`.
        let stop = arcen_protocol::messages::PierMicrophoneStop::Discontinuity.deck_message();
        assert_eq!(microphone_result_stop_reason(stop.enabled), "host_stopped");
        assert_eq!(microphone_result_stop_reason(true), "renegotiated");
    }

    #[test]
    fn a_pier_stop_ends_only_the_microphone_it_names() {
        let stop = MicrophoneStreamStopMsg::new(17, MicrophoneStreamReason::CaptureFailure);
        assert!(host_microphone_stop_applies(&stop, Some(17), None));
        assert!(host_microphone_stop_applies(&stop, None, Some(17)));
        assert!(!host_microphone_stop_applies(&stop, Some(18), Some(19)));
        assert!(!host_microphone_stop_applies(&stop, None, None));
        let not_a_stop = MicrophoneStreamStopMsg::new(17, MicrophoneStreamReason::Enabled);
        assert!(!host_microphone_stop_applies(&not_a_stop, Some(17), None));
    }

    #[test]
    fn microphone_failure_control_is_typed_and_generation_bound() {
        let message = microphone_stop_message(17, MicrophoneStreamReason::CaptureFailure).unwrap();
        let Message::Text(text) = message else {
            panic!("microphone stop must be text");
        };
        let stop: MicrophoneStreamStopMsg = serde_json::from_str(text.as_ref()).unwrap();
        assert!(stop.is_valid());
        assert_eq!(stop.generation, 17);
        assert_eq!(stop.reason, MicrophoneStreamReason::CaptureFailure);
    }

    #[test]
    fn close_command_cancels_capture_before_transport_observes_command() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (cancellation, _) = SessionCancellation::new();
        cancellation.capture.lock().unwrap().generation = Some(Arc::clone(&cancel));
        let commands = SessionCommandSender {
            sender,
            input: None,
            cancellation: Arc::clone(&cancellation),
        };

        commands.send(SessionCommand::Close).unwrap();
        let deadline = cancellation.close_deadline();
        commands.send(SessionCommand::Close).unwrap();

        assert!(cancel.load(Ordering::Acquire));
        assert!(commands.session_closed());
        assert_eq!(deadline, cancellation.close_deadline());
        assert!(
            cancellation
                .capture
                .lock()
                .unwrap()
                .session_closed
                .load(Ordering::Acquire)
        );
        assert!(matches!(receiver.try_recv(), Ok(SessionCommand::Close)));
    }

    #[tokio::test]
    async fn quic_socket_runs_the_session_on_the_authorized_control_lane() {
        let key_pair = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let certificate = params.self_signed(&key_pair).unwrap();
        let certificate_der: CertificateDer<'static> = certificate.der().clone();
        let private_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
        let mut rustls_config = arcen_transport::tls::server_config_builder()
            .expect("tls13 builder")
            .with_no_client_auth()
            .with_single_cert(vec![certificate_der.clone()], private_key)
            .unwrap();
        rustls_config.alpn_protocols = vec![DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
        let quic_crypto = arcen_transport::quic::server_crypto(rustls_config).unwrap();
        let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
        server_config.transport_config(lane_transport_config_arc(
            &BoundedTransportPolicy::default(),
            arcen_protocol::lanes::LaneEndpoint::Pier,
        ));
        arcen_transport::quic::apply_direct_server_limits(&mut server_config);
        let server_endpoint =
            quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = server_endpoint.local_addr().unwrap().port();
        let server_endpoint_for_task = server_endpoint.clone();
        let server = tokio::spawn(async move {
            let incoming = server_endpoint_for_task.accept().await.unwrap();
            let connection = incoming.await.unwrap();
            let (lanes, control) = arcen_transport::quic::accept_session_lanes(
                connection,
                LaneRuntimeConfig::new(arcen_protocol::lanes::LaneEndpoint::Pier),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            let grant = arcen_transport::quic::grant_attachment(
                &lanes,
                std::num::NonZeroU64::new(1).unwrap(),
                arcen_protocol::lanes::LaneRoleSet::all(),
            )
            .unwrap();
            let mut ws = SessionLaneSocket::new(lanes.clone(), control);
            ws.send(arcen_protocol::lanes::SessionRecord::Text(
                serde_json::to_string(&grant).unwrap(),
            ))
            .await
            .unwrap();
            ws.send(arcen_protocol::lanes::SessionRecord::Text(
                "pier-quic".into(),
            ))
            .await
            .unwrap();
            assert_eq!(
                ws.next().await.unwrap().unwrap(),
                arcen_protocol::lanes::SessionRecord::Text("deck-quic".into())
            );
            // The Deck authorized the attachment from the grant, so its
            // input lane is admitted.
            let input = tokio::time::timeout(
                Duration::from_secs(5),
                lanes.next_peer_lane(arcen_protocol::lanes::LaneRole::InputCursor),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(input.role(), arcen_protocol::lanes::LaneRole::InputCursor);
            let _ = ws.next().await;
        });

        let mut options = ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "localhost".to_string(),
            port,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(5),
            tls: TlsTrustConfig::pinned_certificate(crate::runtime::tls::fingerprint_sha256(
                certificate_der.as_ref(),
            )),
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: false,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        };
        let mut ws = open_quic_socket(&options, None, None).await.unwrap();
        // `lane_attachment` is consumed by the socket, never seen here.
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            Message::Text("pier-quic".into())
        );
        ws.send(Message::Text("deck-quic".into())).await.unwrap();
        let input = ws
            .lanes()
            .open_lane(arcen_protocol::lanes::LaneRole::InputCursor)
            .await;
        assert!(input.is_ok());
        SinkExt::close(&mut ws).await.unwrap();
        options.password.zeroize();
        server.await.unwrap();
        server_endpoint.close(0_u32.into(), b"test complete");
        server_endpoint.wait_idle().await;
    }

    /// A Pier that answers once, `after` the Deck's credentials, then stays
    /// connected and silent.
    fn answering_pier(
        after: Duration,
        answer: Value,
    ) -> Pin<Box<dyn Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Send>>
    {
        Box::pin(
            futures_util::stream::once(async move {
                tokio::time::sleep(after).await;
                Ok(Message::Text(answer.to_string()))
            })
            .chain(futures_util::stream::pending()),
        )
    }

    fn signed_in() -> Value {
        serde_json::json!({"type": AUTH_RESULT, "success": true, "message": "OK"})
    }

    /// A host signing in slower than the connection's network deadline is
    /// still signing in (#445: a Windows first sign-in after a restart took
    /// 33 s against a 30 s deadline). Scaled down: the answer comes after
    /// four connection deadlines.
    #[tokio::test]
    async fn a_sign_in_answer_slower_than_the_connection_deadline_is_accepted() {
        let connection_timeout = Duration::from_millis(50);
        for auth in [
            SessionAuth::Legacy,
            SessionAuth::InitialOptIn {
                holder_nonce: "test-holder-nonce".to_string(),
            },
        ] {
            let mut pier = answering_pier(connection_timeout * 4, signed_in());
            let answer = recv_auth_answer(&mut pier, &auth, connection_timeout)
                .await
                .expect("the host's late sign-in answer");
            assert_eq!(answer, signed_in());
        }
    }

    /// A resume is answered from a session the host already holds: it keeps
    /// the connection's deadline, so a reconnect schedule is never held.
    #[tokio::test]
    async fn a_resume_answer_keeps_the_connection_deadline() {
        let connection_timeout = Duration::from_millis(50);
        let mut pier = answering_pier(connection_timeout * 4, signed_in());
        let auth = SessionAuth::Resume(resume_test_attempt());
        let error = recv_auth_answer(&mut pier, &auth, connection_timeout)
            .await
            .expect_err("a slow resume answer");
        assert!(matches!(error, ConnectSmokeError::Timeout), "{error:?}");
    }

    /// The sign-in wait is longer than the network deadline and still
    /// bounded; a longer configured deadline is never shortened.
    #[test]
    fn the_sign_in_wait_is_bounded() {
        let network = Duration::from_secs(30);
        assert_eq!(
            auth_answer_wait(&SessionAuth::Legacy, network),
            Duration::from_secs(120)
        );
        assert_eq!(
            auth_answer_wait(&SessionAuth::Resume(resume_test_attempt()), network),
            network
        );
        let long = Duration::from_secs(180);
        assert_eq!(auth_answer_wait(&SessionAuth::Legacy, long), long);
    }

    #[tokio::test]
    async fn queued_data_is_rejected_after_synchronous_close_latch() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let commands = SessionCommandSender::for_test(sender);
        let mut close_receiver = commands.cancellation.close_signal.subscribe();

        commands
            .send(SessionCommand::Json(serde_json::json!({"queued": true})))
            .unwrap();
        commands.send(SessionCommand::Close).unwrap();
        let SessionCommand::Json(value) = receiver.recv().await.unwrap() else {
            panic!("data command must remain first in the queue");
        };
        let mut sink = futures_util::sink::drain().sink_map_err(
            |never: std::convert::Infallible| -> tokio_tungstenite::tungstenite::Error {
                match never {}
            },
        );
        let result = send_bounded(
            &mut sink,
            Message::Text(value.to_string()),
            &commands.cancellation,
            &mut close_receiver,
        )
        .await;
        assert!(matches!(result, Err(ConnectSmokeError::SessionClosed)));
    }

    #[tokio::test]
    async fn close_latch_preempts_pending_setup_io() {
        let (cancellation, mut close_receiver) = SessionCancellation::new();
        cancellation.close();
        let result = cancellable_setup(
            std::future::pending::<Result<(), ConnectSmokeError>>(),
            &cancellation,
            &mut close_receiver,
        )
        .await;
        assert!(matches!(result, Err(ConnectSmokeError::SessionClosed)));
    }

    #[tokio::test]
    async fn pending_microphone_start_survives_losing_a_select_iteration() {
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = release_rx.await;
            Err(MicrophoneStartFailure::Channel(
                MicrophoneStreamReason::CaptureFailure,
                "synthetic startup failure",
            ))
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_slot = Arc::new(Mutex::new(CaptureCancelState {
            session_closed: Arc::new(AtomicBool::new(false)),
            generation: Some(Arc::clone(&cancel)),
        }));
        let lifecycle = Arc::new(AtomicBool::new(true));
        let mut pending = Some(PendingMicrophoneStart {
            cancel,
            cancel_slot,
            lifecycle: Arc::clone(&lifecycle),
            codec: arcen_protocol::AudioCodec::Pcm,
            generation: 17,
            session_log_id: CorrelationId::from_uuid_v4_bytes([0; 16]),
            started_at: std::time::Instant::now(),
            task: Some(task),
            armed: true,
        });

        tokio::select! {
            biased;
            _ = next_microphone_start(&mut pending) => {
                panic!("blocked startup completed before the synthetic release")
            }
            () = async {} => {}
        }
        assert!(pending.as_ref().is_some_and(|start| start.task.is_some()));

        release_tx.send(()).unwrap();
        assert!(matches!(
            next_microphone_start(&mut pending).await,
            Some(Err(MicrophoneStartFailure::Channel(
                MicrophoneStreamReason::CaptureFailure,
                "synthetic startup failure"
            )))
        ));
        assert!(!lifecycle.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn close_racing_successful_spawn_blocking_startup_joins_runtime() {
        let cancel = Arc::new(AtomicBool::new(false));
        let joined = Arc::new(AtomicBool::new(false));
        let capture_cancel = Arc::clone(&cancel);
        let capture_joined = Arc::clone(&joined);
        let capture_thread = std::thread::spawn(move || {
            while !capture_cancel.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            capture_joined.store(true, Ordering::Release);
        });
        let capture: Box<dyn crate::microphone::MicrophoneStream> =
            Box::new(TestMicrophoneStream {
                stop: Arc::clone(&cancel),
                thread: Some(capture_thread),
            });
        let receiver = crate::runtime::MicrophoneQueue::new();
        let (session_cancellation, _) = SessionCancellation::new();
        session_cancellation
            .microphone_lifecycle
            .store(true, Ordering::Release);
        session_cancellation.capture.lock().unwrap().generation = Some(Arc::clone(&cancel));
        let cancel_slot = Arc::clone(&session_cancellation.capture);
        let task_cancel = Arc::clone(&cancel);
        let task_slot = Arc::clone(&cancel_slot);
        let task_lifecycle = Arc::clone(&session_cancellation.microphone_lifecycle);
        #[allow(clippy::disallowed_methods)]
        let task = tokio::task::spawn_blocking(move || {
            Ok(UpstreamMicrophone {
                capture,
                receiver,
                cancel: task_cancel,
                cancel_slot: task_slot,
                lifecycle: task_lifecycle,
                encoder: None,
                codec: arcen_protocol::AudioCodec::Pcm,
                generation: 23,
                opus: [0; arcen_media::audio::MAX_OPUS_PACKET_BYTES],
                pcm: [0; arcen_protocol::MICROPHONE_PCM_BYTES],
                session_log_id: CorrelationId::from_uuid_v4_bytes([0; 16]),
                stats: arcen_media::audio::MicrophoneStatsTracker::default(),
                started_at: std::time::Instant::now(),
                armed: true,
            })
        });
        let pending = PendingMicrophoneStart {
            cancel,
            cancel_slot,
            lifecycle: Arc::clone(&session_cancellation.microphone_lifecycle),
            codec: arcen_protocol::AudioCodec::Pcm,
            generation: 23,
            session_log_id: CorrelationId::from_uuid_v4_bytes([0; 16]),
            started_at: std::time::Instant::now(),
            task: Some(task),
            armed: true,
        };
        let (sender, mut commands_rx) = mpsc::unbounded_channel();
        let commands = SessionCommandSender {
            sender,
            input: None,
            cancellation: session_cancellation,
        };

        commands.send(SessionCommand::Close).unwrap();
        pending
            .cancel_and_join(Some(commands.cancellation.close_deadline()), "manual")
            .await;

        assert!(joined.load(Ordering::Acquire));
        assert!(!commands.microphone_lifecycle_active());
        assert!(matches!(commands_rx.try_recv(), Ok(SessionCommand::Close)));
    }

    #[test]
    fn a_refused_sign_in_reads_once_in_the_host_s_words() {
        assert_eq!(
            ConnectSmokeError::AuthFailed(
                "Authentication failed: wrong user name or password".to_owned()
            )
            .to_string(),
            "Authentication failed: wrong user name or password"
        );
        assert_eq!(
            ConnectSmokeError::AuthFailed(String::new()).to_string(),
            "the host refused the sign-in"
        );
    }

    #[test]
    fn only_typed_capture_result_becomes_certificate_event() {
        let (tx, mut events) = mpsc::unbounded_channel();
        let info = untrusted_cert_info();
        publish_session_result(
            Err(ConnectSmokeError::CertificateUntrusted(info.clone())),
            &tx,
        );
        assert!(matches!(
            events.try_recv(),
            Ok(SessionEvent::CertificateUntrusted(captured)) if captured == info
        ));
        assert!(events.try_recv().is_err());

        // A pinned host's other certificate reaches the Deck to show next to
        // the remembered one, not as a plain TLS failure.
        publish_session_result(
            Err(ConnectSmokeError::CertificateChanged(info.clone())),
            &tx,
        );
        assert!(matches!(
            events.try_recv(),
            Ok(SessionEvent::CertificateChanged(presented)) if presented == info
        ));
        assert!(events.try_recv().is_err());

        publish_session_result(
            Err(ConnectSmokeError::Tls(
                TlsTrustError::InsecureDoubleGateMissing,
            )),
            &tx,
        );
        assert!(matches!(
            events.try_recv(),
            Ok(SessionEvent::Ended(SessionEnd {
                reason: DisconnectReason::Terminal(TerminalDisconnect::TlsIdentity),
                ..
            }))
        ));
    }

    #[tokio::test]
    async fn a_message_queued_before_sign_in_completes_does_not_decline_it() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        sender
            .send(SessionCommand::Json(
                serde_json::json!({"type": "health_ping", "sequence": 1}),
            ))
            .unwrap();
        sender.send(SessionCommand::Binary(vec![1, 2, 3])).unwrap();
        sender.send(SessionCommand::AcceptAuthentication).unwrap();
        assert!(matches!(
            next_sign_in_answer(&mut receiver).await,
            Ok(SessionCommand::AcceptAuthentication)
        ));
        drop(sender);
        assert!(matches!(
            next_sign_in_answer(&mut receiver).await,
            Err(ConnectSmokeError::AuthDeclined)
        ));
    }

    /// A 0.16 Deck runs tungstenite over the raw pre-lane stream; the lane
    /// Pier's refusal must be a close frame it reads, with the reason it
    /// prints ("host closed the connection during setup: …").
    #[tokio::test]
    async fn a_pre_lane_deck_reads_the_lane_piers_refusal_as_a_close_reason() {
        use tokio::io::AsyncWriteExt;
        use tokio_tungstenite::tungstenite::protocol::{Role, frame::coding::CloseCode};

        let (deck_io, mut pier_io) = tokio::io::duplex(1024);
        pier_io
            .write_all(&arcen_protocol::lanes::legacy_direct_stream_refusal_frame())
            .await
            .unwrap();
        let mut deck =
            tokio_tungstenite::WebSocketStream::from_raw_socket(deck_io, Role::Client, None).await;
        let Some(Ok(Message::Close(Some(frame)))) = deck.next().await else {
            panic!("a close frame with a reason expected");
        };
        assert_eq!(frame.code, CloseCode::Policy);
        assert_eq!(
            frame.reason.as_ref(),
            arcen_protocol::lanes::legacy_deck_refusal_reason()
        );
    }

    #[test]
    fn a_host_close_keeps_the_reason_the_host_gave() {
        use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
        let frame = CloseFrame {
            code: CloseCode::Policy,
            reason: "allow System Audio Recording".into(),
        };
        let end = SessionEnd::host_closed(Some(&frame));
        assert_eq!(
            end.message,
            "Host closed the session: allow System Audio Recording"
        );
        assert!(matches!(
            end.reason,
            DisconnectReason::Terminal(TerminalDisconnect::GracefulHostClose)
        ));
        assert_eq!(
            SessionEnd::host_closed(None).message,
            "Host closed the session"
        );
    }

    #[test]
    fn microphone_teardown_reason_is_typed_by_terminal_outcome() {
        assert_eq!(
            microphone_teardown_reason(&Ok(SessionEnd::manual())),
            "manual"
        );
        assert_eq!(
            microphone_teardown_reason(&Ok(SessionEnd::host_closed(None))),
            "host_closed"
        );
        assert_eq!(
            microphone_teardown_reason(&Err(ConnectSmokeError::Timeout)),
            "timeout"
        );
        assert_eq!(
            microphone_teardown_reason(&Err(ConnectSmokeError::UnexpectedEof)),
            "unexpected_eof"
        );
        assert_eq!(
            microphone_teardown_reason(&Err(ConnectSmokeError::Microphone(
                "invalid microphone startup"
            ))),
            "protocol_failure"
        );
    }

    #[test]
    fn microphone_activation_and_close_are_one_serialized_transition() {
        let (cancellation, _) = SessionCancellation::new();
        let capture = Arc::clone(&cancellation.capture);
        let (active_entered, active_entered_rx) = std::sync::mpsc::channel();
        let (release_active, release_active_rx) = std::sync::mpsc::channel();
        let activation = std::thread::spawn(move || {
            let mut active = None;
            let result = activate_microphone_if_open(&capture, &mut active, 7_u8, || {
                active_entered.send(()).unwrap();
                release_active_rx.recv().unwrap();
            });
            (result, active)
        });
        active_entered_rx.recv().unwrap();
        let close = {
            let cancellation = Arc::clone(&cancellation);
            std::thread::spawn(move || cancellation.close())
        };
        std::thread::yield_now();
        assert!(!cancellation.is_closed());
        release_active.send(()).unwrap();
        assert_eq!(activation.join().unwrap(), (Ok(()), Some(7)));
        close.join().unwrap();
        assert!(cancellation.is_closed());

        let mut active = None;
        let callback_called = AtomicBool::new(false);
        assert_eq!(
            activate_microphone_if_open(&cancellation.capture, &mut active, 8_u8, || {
                callback_called.store(true, Ordering::Release);
            }),
            Err(8)
        );
        assert_eq!(active, None);
        assert!(!callback_called.load(Ordering::Acquire));
    }

    #[test]
    fn local_auth_hash_matches_python_contract() {
        assert_eq!(
            hash_password("secret", "challenge"),
            "ada2c96fa6369f7e33b8f4ec728133c80468ab52d21827349fed8bc89a15ff55"
        );
    }

    fn auth_request(methods: &[&str]) -> AuthRequest {
        AuthRequest {
            msg_type: AUTH_REQUEST.to_string(),
            auth_methods: methods.iter().map(|method| (*method).to_string()).collect(),
            challenge: "challenge".to_string(),
            salt: String::new(),
            auth_mode: Some("pam".to_string()),
            disclaimer: None,
            sign_in_disclaimer: None,
            multi_monitor_v1: None,
        }
    }

    fn auth_result(grant: Option<&str>, window: Option<u32>, resumed: bool) -> AuthResult {
        AuthResult {
            msg_type: arcen_protocol::messages::AUTH_RESULT.to_string(),
            success: true,
            message: String::new(),
            resume_grant: grant.map(str::to_string),
            resume_window_secs: window,
            resumed,
            error_code: None,
            session_setup_failed: false,
            status_token: None,
        }
    }

    /// b1 re-review R3-11: the Deck reads the host's answer to the
    /// sign-in as a relaying Pier service does: only an `auth_result` is
    /// one, and another message with a `success` field is the wrong frame.
    #[test]
    fn only_an_auth_result_answers_the_sign_in() {
        let accepted = read_auth_answer(serde_json::json!({"type": AUTH_RESULT, "success": true}))
            .expect("an auth_result");
        assert!(accepted.success);
        for (other, kind) in [
            (
                serde_json::json!({"type": "health_stats", "success": true}),
                "health_stats",
            ),
            (serde_json::json!({"success": true}), "<missing>"),
        ] {
            assert!(matches!(
                read_auth_answer(other),
                Err(ConnectSmokeError::UnexpectedFirstMessage(read)) if read == kind
            ));
        }
        assert!(matches!(
            read_auth_answer(serde_json::json!({"type": AUTH_RESULT, "success": "true"})),
            Err(ConnectSmokeError::Json(_))
        ));
    }

    /// #986: the Linux Pier refuses a sign-in whose console layout does not
    /// settle with a close frame before the challenge. The Deck reads it as
    /// the host's words, not as a protocol error or a wrong password.
    #[tokio::test]
    async fn a_pre_challenge_retry_close_is_shown_and_is_not_a_credentials_failure() {
        use crate::sign_in::{SignInFailure, SignInStage};
        use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
        let reason = "the console's layout kept changing while its outputs were read; retry";
        let mut first = futures_util::stream::iter([Ok(Message::Close(Some(CloseFrame {
            code: CloseCode::Error,
            reason: reason.into(),
        })))]);
        let error = recv_json(&mut first, Duration::from_secs(1))
            .await
            .expect_err("a close is not a JSON message");
        assert!(matches!(&error, ConnectSmokeError::ClosedByHost(read) if read.contains(reason)));
        assert!(error.to_string().ends_with(reason), "{error}");
        assert_ne!(connect_error_class(&error), "auth");
        let end = classify_disconnect(&error);
        assert!(end.message.contains("retry"), "{}", end.message);
        assert_eq!(
            SignInFailure::from_end(&end, SignInStage::Attempt),
            Some(SignInFailure::HostClosedConnection)
        );
    }

    #[test]
    fn devices_wait_only_after_a_transient_loss_never_after_a_close() {
        let lost = SessionEnd {
            reason: DisconnectReason::Transient(TransientTransportError::ConnectionReset),
            message: "reset".to_owned(),
            observed_at: Instant::now(),
        };
        assert!(devices_wait_after(&Ok(lost.clone()), false));
        // The user disconnected, gave up or quit: every device goes back,
        // whatever the transport said last.
        assert!(!devices_wait_after(&Ok(lost), true));
        assert!(!devices_wait_after(&Ok(SessionEnd::manual()), false));
        assert!(!devices_wait_after(
            &Err(ConnectSmokeError::SessionClosed),
            false
        ));
    }

    #[test]
    fn a_host_that_signed_you_in_but_failed_is_not_a_wrong_password() {
        let mut result = auth_result(None, None, false);
        result.success = false;
        result.message = "capenc READY failed".to_string();
        assert!(matches!(
            auth_refusal(&result),
            ConnectSmokeError::AuthFailed(_)
        ));
        result.session_setup_failed = true;
        let error = auth_refusal(&result);
        assert!(matches!(error, ConnectSmokeError::SessionSetupFailed(_)));
        assert!(
            error
                .to_string()
                .starts_with("the host signed you in but could not start")
        );
        assert_eq!(
            classify_disconnect(&error).reason,
            DisconnectReason::Terminal(TerminalDisconnect::Configuration)
        );
    }

    #[test]
    fn a_host_refusing_for_its_own_state_is_never_an_authentication_failure() {
        use crate::sign_in::{HostRefusal, SignInFailure, SignInStage};
        use arcen_session::console_session::ConsoleRefusal;
        use arcen_session::session_admission::DesktopBusyRefusal;

        let refused = |message: &str, setup: bool| {
            let mut result = auth_result(None, None, false);
            result.success = false;
            result.session_setup_failed = setup;
            result.message = message.to_owned();
            auth_refusal(&result)
        };
        // The Windows Deck's field log (`reason_class: "auth"` and a
        // `SESSION_AUTH_FAIL`, which is emitted only for the "auth" class).
        let busy = refused("another session is already using this Mac", false);
        assert!(matches!(
            busy,
            ConnectSmokeError::HostRefused {
                refusal: HostRefusal::Busy,
                ..
            }
        ));
        assert_eq!(
            busy.to_string(),
            "another session is already using this Mac"
        );
        assert_eq!(connect_error_class(&busy), "host_busy");
        let end = classify_disconnect(&busy);
        assert_eq!(
            end.reason,
            DisconnectReason::Terminal(TerminalDisconnect::HostRefused(HostRefusal::Busy))
        );
        assert!(!end.transient());
        assert_eq!(disconnect_reason_class(end.reason), "host_busy");
        assert_eq!(microphone_teardown_reason(&Err(busy)), "host_refused");
        assert_eq!(
            SignInFailure::from_end(&end, SignInStage::Attempt),
            Some(SignInFailure::HostBusy)
        );

        // Every console refusal, before or after the host signed the user in.
        for refusal in ConsoleRefusal::ALL {
            for setup in [false, true] {
                let error = refused(refusal.deck_reason(), setup);
                assert_eq!(connect_error_class(&error), refusal.token(), "{refusal:?}");
                assert_eq!(
                    classify_disconnect(&error).reason,
                    DisconnectReason::Terminal(TerminalDisconnect::HostRefused(
                        HostRefusal::Console(refusal)
                    )),
                    "{refusal:?}"
                );
            }
        }
        let named = refused(
            "console_other_user: flame_db is signed in at this Mac; sign in as flame_db, or \
             switch to your account at the Mac first",
            false,
        );
        assert_eq!(connect_error_class(&named), "console_other_user");
        assert_eq!(
            SignInFailure::from_end(&classify_disconnect(&named), SignInStage::Attempt),
            Some(SignInFailure::ConsoleRefused {
                refusal: ConsoleRefusal::OtherUser,
                ended: false,
            })
        );

        // The Linux Pier's occupied X11 seat arrives as a close during setup.
        for reason in [
            arcen_session::x11_seat::DECK_REASON_SEAT_OCCUPIED.to_owned(),
            arcen_session::x11_seat::DECK_REASON_SEAT_OTHER_PRODUCT.to_owned(),
            arcen_session::x11_seat::deck_reason_other_product(Some(
                &arcen_session::console_session::ForeignService::new(
                    "labrdp-session",
                    Some("labrdp.service"),
                    None,
                ),
            )),
        ] {
            let closed = ConnectSmokeError::ClosedByHost(format!(": {reason}"));
            assert_eq!(connect_error_class(&closed), "seat_occupied", "{reason}");
            let end = classify_disconnect(&closed);
            assert_eq!(
                end.reason,
                DisconnectReason::Terminal(TerminalDisconnect::HostRefused(
                    HostRefusal::SeatOccupied
                ))
            );
            assert_eq!(end.message, closed.to_string(), "the host's words are kept");
        }
        // A close with another reason is still a close.
        let closed = ConnectSmokeError::ClosedByHost(": too many connections".to_owned());
        assert_eq!(connect_error_class(&closed), "tcp");

        // The Linux Pier's busy desktop arrives as a close during setup
        // (field: `reason_class: "tcp"` and "closed the connection before
        // your session started"); the Windows Pier's in a failed setup.
        for refusal in DesktopBusyRefusal::ALL {
            let reason = refusal.deck_reason();
            for error in [
                ConnectSmokeError::ClosedByHost(format!(": {reason}")),
                refused(reason, true),
                refused(reason, false),
            ] {
                assert_eq!(connect_error_class(&error), "host_busy", "{error}");
                let end = classify_disconnect(&error);
                assert_eq!(
                    end.reason,
                    DisconnectReason::Terminal(TerminalDisconnect::HostRefused(HostRefusal::Busy)),
                    "{error}"
                );
                assert!(!end.transient(), "{error}");
                assert!(end.message.contains(reason), "the host's words are kept");
                let failure = SignInFailure::from_end(&end, SignInStage::Attempt);
                assert_eq!(failure, Some(SignInFailure::HostBusy), "{error}");
                assert_eq!(
                    failure.unwrap().message("studio"),
                    "Another session is already using studio."
                );
            }
        }

        // A wrong password stays one.
        for message in ["", "Authentication failed", "Invalid credentials"] {
            let error = refused(message, false);
            assert!(
                matches!(error, ConnectSmokeError::AuthFailed(_)),
                "{message:?}"
            );
            assert_eq!(connect_error_class(&error), "auth");
        }
    }

    #[test]
    fn a_refused_video_request_is_not_an_authentication_failure() {
        let mut result = auth_result(None, None, false);
        result.success = false;
        // As every Pier now answers: signed in, then the plan refused.
        result.session_setup_failed = true;
        result.message = arcen_session::session_setup::SetupRefusal::video_request(
            "initial video request selects yuv444 without client decode support",
        )
        .message();
        let error = auth_refusal(&result);
        assert_eq!(
            error.to_string(),
            "the host refused the requested video: initial video request selects yuv444 \
             without client decode support"
        );
        let end = classify_disconnect(&error);
        assert_eq!(
            end.reason,
            DisconnectReason::Terminal(TerminalDisconnect::Configuration)
        );
        assert!(!end.message.contains("authentication"), "{}", end.message);

        // As Piers before it answered: no flag, the old wording. Same text.
        result.session_setup_failed = false;
        result.message = "Video request rejected: initial video request selects yuv444 \
                          without client decode support"
            .to_owned();
        assert_eq!(auth_refusal(&result).to_string(), error.to_string());

        // A wrong password stays a wrong password.
        result.message = "Authentication failed".to_owned();
        assert!(matches!(
            auth_refusal(&result),
            ConnectSmokeError::AuthFailed(_)
        ));
    }

    #[test]
    fn a_refused_multi_monitor_request_offers_primary_display_only() {
        let mut result = auth_result(None, None, false);
        result.success = false;
        result.session_setup_failed = true;
        result.message = arcen_session::session_setup::SetupRefusal::multi_monitor(
            "2 display(s) require full-color 4:4:4",
        )
        .message();
        let error = auth_refusal(&result);
        assert!(matches!(
            error,
            ConnectSmokeError::MultiMonitorUnsupported(_)
        ));
        assert!(
            error
                .to_string()
                .starts_with(MULTI_MONITOR_UNSUPPORTED_PREFIX)
        );
        assert_ne!(connect_error_class(&error), "auth");
    }

    #[test]
    fn initial_auth_opts_in_only_when_host_advertises_resume() {
        let auth = SessionAuth::InitialOptIn {
            holder_nonce: "nonce".to_string(),
        };
        let supported = apply_resume_opt_in(
            AuthResponse::pam("artist", "secret"),
            &auth_request(&["pam", "resume"]),
            &auth,
        );
        assert!(supported.resume_requested);
        assert_eq!(supported.resume_holder_nonce.as_deref(), Some("nonce"));

        let old_host = apply_resume_opt_in(
            AuthResponse::pam("artist", "secret"),
            &auth_request(&["pam"]),
            &auth,
        );
        assert!(!old_host.resume_requested);
        assert!(old_host.resume_holder_nonce.is_none());
    }

    #[test]
    fn validates_initial_and_resume_result_shapes() {
        let sid = CorrelationId::from_uuid_v4_bytes([7; 16]);
        let initial = validate_authentication_result(
            &SessionAuth::InitialOptIn {
                holder_nonce: "nonce".to_string(),
            },
            auth_result(Some("grant-1"), Some(30), false),
            &sid,
        )
        .unwrap()
        .unwrap();
        assert_eq!(initial.kind, AuthenticationKind::InitialOptIn);
        assert_eq!(initial.resume_window, Some(Duration::from_secs(30)));
        assert!(!format!("{initial:?}").contains("grant-1"));

        let attempt = ResumeAttempt {
            holder_nonce: "nonce".to_string(),
            grant: "grant-1".to_string(),
            previous_sid: "sid-1".to_string(),
            generation: 1,
            identity: crate::reconnect::ConnectionIdentity {
                endpoint: "quic://pier:18444".to_string(),
                security: "pin".to_string(),
                topology: "direct".to_string(),
            },
            attempt: 2,
            gap: Duration::from_millis(875),
        };
        let resumed = validate_authentication_result(
            &SessionAuth::Resume(attempt),
            auth_result(Some("grant-2"), Some(60), true),
            &sid,
        )
        .unwrap()
        .unwrap();
        assert_eq!(resumed.kind, AuthenticationKind::Resume);

        let missing_successor = validate_authentication_result(
            &SessionAuth::Resume(ResumeAttempt {
                holder_nonce: "nonce".to_string(),
                grant: "grant-1".to_string(),
                previous_sid: "sid-1".to_string(),
                generation: 1,
                identity: crate::reconnect::ConnectionIdentity {
                    endpoint: "quic://pier:18444".to_string(),
                    security: "pin".to_string(),
                    topology: "direct".to_string(),
                },
                attempt: 2,
                gap: Duration::from_millis(875),
            }),
            auth_result(None, Some(60), true),
            &sid,
        );
        assert!(matches!(
            missing_successor,
            Err(ConnectSmokeError::ResumeProtocol(_))
        ));

        let empty_initial_grant = validate_authentication_result(
            &SessionAuth::InitialOptIn {
                holder_nonce: "nonce".to_string(),
            },
            auth_result(Some(""), Some(30), false),
            &sid,
        );
        assert!(matches!(
            empty_initial_grant,
            Err(ConnectSmokeError::ResumeProtocol(_))
        ));
    }

    #[test]
    fn validates_and_redacts_only_the_exact_refresh_shape() {
        let sid = CorrelationId::from_uuid_v4_bytes([8; 16]);
        let refresh = validate_authentication_refresh(
            auth_result(Some("grant-refresh"), Some(7_200), false),
            &sid,
        )
        .unwrap();
        assert_eq!(refresh.kind, AuthenticationKind::Refresh);
        assert_eq!(refresh.resume_window, Some(Duration::from_secs(7_200)));
        let debug = format!("{refresh:?}");
        assert!(!debug.contains("grant-refresh"));
        assert!(debug.contains("<redacted>"));

        let mut failure = auth_result(Some("grant"), Some(60), false);
        failure.success = false;
        let mut resumed = auth_result(Some("grant"), Some(60), true);
        resumed.resumed = true;
        let mut coded = auth_result(Some("grant"), Some(60), false);
        coded.error_code = Some(ResumeErrorCode::InternalFailure);
        let mut overlong_message = auth_result(Some("grant"), Some(60), false);
        overlong_message.message = "x".repeat(241);
        for malformed in [
            failure,
            resumed,
            coded,
            overlong_message,
            auth_result(None, Some(60), false),
            auth_result(Some(""), Some(60), false),
            auth_result(Some("grant"), None, false),
            auth_result(Some("grant"), Some(0), false),
            auth_result(Some("grant"), Some(7_201), false),
            auth_result(
                Some(&"x".repeat(MAX_RESUME_GRANT_BYTES + 1)),
                Some(60),
                false,
            ),
        ] {
            assert!(matches!(
                validate_authentication_refresh(malformed, &sid),
                Err(ConnectSmokeError::ResumeProtocol(_))
            ));
        }
    }

    #[test]
    fn classifies_only_transient_transport_io_for_retry() {
        use std::io::{Error as IoError, ErrorKind};
        use tokio_tungstenite::tungstenite::Error as WebSocketError;

        for error in [
            ConnectSmokeError::Timeout,
            ConnectSmokeError::UnexpectedEof,
            ConnectSmokeError::WebSocket(WebSocketError::Io(IoError::from(
                ErrorKind::ConnectionReset,
            ))),
            ConnectSmokeError::WebSocket(WebSocketError::Io(IoError::from(
                ErrorKind::ConnectionRefused,
            ))),
        ] {
            assert!(classify_disconnect(&error).transient(), "{error}");
        }

        for error in [
            ConnectSmokeError::AuthFailed("denied".to_string()),
            ConnectSmokeError::ResumeRejected {
                message: "expired".to_string(),
                error_code: Some(ResumeErrorCode::Expired),
            },
            ConnectSmokeError::ResumeProtocol("invalid shape"),
            ConnectSmokeError::ClosedByHost(String::new()),
            ConnectSmokeError::Tls(TlsTrustError::InsecureDoubleGateMissing),
        ] {
            assert!(!classify_disconnect(&error).transient(), "{error}");
        }
    }

    fn failure_for(address: &str) -> ReachabilityFailure {
        synthetic_reachability_error(
            std::io::ErrorKind::HostUnreachable,
            None,
            SocketAddr::new(address.parse().unwrap(), 18_444),
        )
        .and_then(|error| match error {
            ConnectSmokeError::NetworkReachability(failure) => Some(failure),
            _ => None,
        })
        .expect("classified failure")
    }

    #[test]
    fn probe_book_excludes_public_and_loopback_addresses() {
        let local = SocketAddr::new("192.168.1.44".parse().unwrap(), 18_444);
        let public = SocketAddr::new("203.0.113.44".parse().unwrap(), 18_444);
        let loopback = SocketAddr::new("127.0.0.1".parse().unwrap(), 18_444);

        let book = AdvisoryProbeBook::new(&[local, public, loopback]);

        assert_eq!(book.probed_addresses(), vec![local]);
        assert_eq!(book.next_delay(local, Duration::ZERO), Some(Duration::ZERO));
        assert_eq!(book.next_delay(public, Duration::ZERO), None);
        assert_eq!(book.next_delay(loopback, Duration::ZERO), None);
    }

    #[test]
    fn diagnostic_hint_appears_and_clears_from_lan_probe_evidence() {
        let address = SocketAddr::new("192.168.1.44".parse().unwrap(), 18_444);
        let mut book = AdvisoryProbeBook::new(&[address]);

        book.record_probe(address, Some(failure_for("192.168.1.44")));
        let hint = book.status_hint().expect("unreachable LAN hint");
        assert!(hint.contains("Local Network"));

        book.record_probe(address, None);
        assert!(book.status_hint().is_none());
        assert!(book.timeout_failure().is_none());
    }

    #[test]
    fn final_timeout_uses_lan_probe_evidence_when_present() {
        let address = SocketAddr::new("192.168.1.44".parse().unwrap(), 18_444);
        let mut book = AdvisoryProbeBook::new(&[address]);

        book.record_probe(address, Some(failure_for("192.168.1.44")));

        let error = ConnectSmokeError::NetworkReachability(
            book.timeout_failure()
                .expect("timeout should use probe evidence"),
        );
        assert_eq!(connect_error_class(&error), "local_network_unreachable");
        assert!(error.to_string().contains("Local Network"));
    }

    #[test]
    fn final_timeout_without_lan_evidence_stays_generic() {
        let public = SocketAddr::new("203.0.113.44".parse().unwrap(), 18_444);
        let book = AdvisoryProbeBook::new(&[public]);

        let error = book.timeout_failure().map_or(
            ConnectSmokeError::Timeout,
            ConnectSmokeError::NetworkReachability,
        );

        assert!(matches!(error, ConnectSmokeError::Timeout));
        assert_eq!(connect_error_class(&error), "timeout");
    }

    #[test]
    fn preflight_unreachable_errors_map_to_specific_user_messages() {
        use std::io::ErrorKind;

        let local = SocketAddr::new("192.168.1.44".parse().unwrap(), 18_444);
        let public = SocketAddr::new("203.0.113.44".parse().unwrap(), 18_444);
        let local = synthetic_reachability_error(ErrorKind::HostUnreachable, None, local)
            .expect("classified local failure");
        let public = synthetic_reachability_error(ErrorKind::HostUnreachable, None, public)
            .expect("classified public failure");

        assert_eq!(connect_error_class(&local), "local_network_unreachable");
        assert!(local.to_string().contains("Local Network"));
        assert!(local.to_string().contains("host may also be offline"));
        assert_eq!(connect_error_class(&public), "host_unreachable");
        assert!(!public.to_string().contains("Local Network"));
        assert_eq!(
            classify_disconnect(&local).reason,
            DisconnectReason::Transient(TransientTransportError::HostUnreachable)
        );
    }

    #[test]
    fn connect_fail_fields_include_errno_for_reachability_failures() {
        use std::io::ErrorKind;

        // The platform's own "host unreachable" code: EHOSTUNREACH on macOS
        // and Linux, WSAEHOSTUNREACH on Windows.
        let errno = if cfg!(windows) {
            10_065
        } else if cfg!(target_os = "linux") {
            113
        } else {
            65
        };
        let local = SocketAddr::new("192.168.1.44".parse().unwrap(), 18_444);
        let error = synthetic_reachability_error(ErrorKind::HostUnreachable, Some(errno), local)
            .expect("classified local failure");
        let fields = connect_fail_fields(&error);

        assert_eq!(
            fields.as_map().get("reason_class"),
            Some(&FieldValue::String("local_network_unreachable".to_string()))
        );
        assert_eq!(
            fields.as_map().get("errno"),
            Some(&FieldValue::Integer(i64::from(errno)))
        );
        assert_eq!(
            fields.as_map().get("network_scope"),
            Some(&FieldValue::String("local_network".to_string()))
        );
    }

    #[test]
    fn quic_connection_failures_preserve_resume_and_tls_classification() {
        for connection_error in [
            quinn::ConnectionError::TimedOut,
            quinn::ConnectionError::Reset,
        ] {
            let error = quic_connect_error(QuicTransportError::Connection(connection_error));
            assert!(classify_disconnect(&error).transient(), "{error}");
        }

        assert!(quic_transport_code_is_tls(
            quinn::TransportErrorCode::crypto(42)
        ));
        assert!(!quic_transport_code_is_tls(
            quinn::TransportErrorCode::NO_ERROR
        ));
        let tls_error = quic_tls_identity_error("certificate validation failed".to_string());
        assert_eq!(
            classify_disconnect(&tls_error).reason,
            DisconnectReason::Terminal(TerminalDisconnect::TlsIdentity)
        );
    }

    #[test]
    fn high_security_refuses_an_unknown_issuer_in_plain_words() {
        use crate::runtime::tls::TlsTrustMode;
        let alert = || {
            quic_tls_identity_error(
                "quic connection failure: the cryptographic handshake failed: error 48: \
                 invalid peer certificate: UnknownIssuer"
                    .to_owned(),
            )
        };
        let refused = explain_untrusted_issuer(alert(), &TlsTrustMode::SystemCa, "pier.example");
        let text = refused.to_string();
        assert!(text.starts_with("Security mode is High"), "{text}");
        assert!(text.contains("pier.example presented a certificate no trusted authority issued"));
        assert!(text.contains("set Security mode to Medium"));
        assert_eq!(
            classify_disconnect(&refused).reason,
            DisconnectReason::Terminal(TerminalDisconnect::TlsIdentity)
        );
        // Medium's own trust paths keep their errors.
        assert!(matches!(
            explain_untrusted_issuer(alert(), &TlsTrustMode::TofuPending, "pier.example"),
            ConnectSmokeError::TlsIdentity(_)
        ));
    }

    #[test]
    fn quic_connect_error_maps_monitor_stream_timeout_like_establishment_timeout() {
        // The direct-monitor stream preface's own bounded deadline
        // (`MonitorStreamTimedOut`) must surface exactly like the primary
        // connection's `EstablishmentTimedOut`: a typed, transient
        // `ConnectSmokeError::Timeout`, never a generic protocol failure.
        for quic_error in [
            QuicTransportError::EstablishmentTimedOut,
            QuicTransportError::MonitorStreamTimedOut,
        ] {
            let mapped = quic_connect_error(quic_error);
            assert!(matches!(mapped, ConnectSmokeError::Timeout), "{mapped}");
            let end = classify_disconnect(&mapped);
            assert_eq!(
                end.reason,
                DisconnectReason::Transient(TransientTransportError::TimedOut)
            );
        }
    }

    #[test]
    fn quic_connect_error_maps_monitor_preface_rejection_like_direct_preface() {
        // The peer's direct-monitor stream preface (Carrier B) being
        // rejected as malformed or carrying an invalid session id must
        // classify identically to the primary connection's `DirectPreface`
        // rejection: a terminal protocol failure, never mistaken for a
        // transient network condition or a TLS/auth failure.
        for quic_error in [
            QuicTransportError::DirectPreface,
            QuicTransportError::MonitorPreface(MonitorStreamPrefaceError::Malformed),
            QuicTransportError::MonitorPreface(MonitorStreamPrefaceError::InvalidSessionId),
        ] {
            let message = quic_error.to_string();
            let mapped = quic_connect_error(quic_error);
            assert!(
                matches!(&mapped, ConnectSmokeError::WebSocket(WebSocketError::Io(_))),
                "{mapped}"
            );
            // The specific rejection reason must survive into the user-safe
            // message unchanged (only wrapped in the WebSocket/IO envelope),
            // never swallowed by a generic bucket string.
            assert!(
                mapped.to_string().contains(&message),
                "mapped message {:?} should contain original reason {:?}",
                mapped.to_string(),
                message
            );
            let end = classify_disconnect(&mapped);
            assert_eq!(
                end.reason,
                DisconnectReason::Terminal(TerminalDisconnect::Protocol)
            );
        }
    }

    #[test]
    fn quic_connect_error_exhaustive_mapping_never_confuses_monitor_and_primary_variants() {
        // A direct-monitor-stream failure must never be classified as a
        // primary-connection TLS, auth, or resume failure, and vice versa --
        // guarding the exhaustive match's grouping against future variant
        // additions being merged into the wrong bucket.
        let monitor_timeout = quic_connect_error(QuicTransportError::MonitorStreamTimedOut);
        assert_ne!(
            classify_disconnect(&monitor_timeout).reason,
            DisconnectReason::Terminal(TerminalDisconnect::TlsIdentity)
        );
        assert_ne!(
            classify_disconnect(&monitor_timeout).reason,
            DisconnectReason::Terminal(TerminalDisconnect::Authentication)
        );

        let monitor_preface = quic_connect_error(QuicTransportError::MonitorPreface(
            MonitorStreamPrefaceError::Malformed,
        ));
        assert_ne!(
            classify_disconnect(&monitor_preface).reason,
            DisconnectReason::Transient(TransientTransportError::TimedOut)
        );
        assert_ne!(
            classify_disconnect(&monitor_preface).reason,
            DisconnectReason::Terminal(TerminalDisconnect::TlsIdentity)
        );
    }

    #[test]
    fn raw_tcp_reset_without_close_handshake_is_transient_unexpected_eof() {
        use tokio_tungstenite::tungstenite::{Error as WebSocketError, error::ProtocolError};

        let observed_at = Instant::now();
        let end = classify_disconnect_at(
            &ConnectSmokeError::WebSocket(WebSocketError::Protocol(
                ProtocolError::ResetWithoutClosingHandshake,
            )),
            observed_at,
        );
        assert_eq!(
            end.reason,
            DisconnectReason::Transient(TransientTransportError::UnexpectedEof)
        );
        assert_eq!(end.observed_at, observed_at);
    }

    #[test]
    fn a_sign_in_screen_closing_is_the_hand_over_not_a_lost_connection() {
        let end = sign_in_screen_end(Err(ConnectSmokeError::UnexpectedEof), true)
            .expect("the sign-in screen's end is the hand-over");
        assert_eq!(
            end.reason,
            DisconnectReason::Transient(TransientTransportError::SignInScreenClosed)
        );
        assert_eq!(end.message, SIGN_IN_SCREEN_CLOSED_TEXT);
        assert_eq!(disconnect_reason_class(end.reason), "sign_in_handover");
        assert!(crate::reconnect_flow::follows_login_window(&end));

        // A signed-in desktop's lost connection, and a sign-in screen's
        // network failure, stay what they were.
        assert!(matches!(
            sign_in_screen_end(Err(ConnectSmokeError::UnexpectedEof), false),
            Err(ConnectSmokeError::UnexpectedEof)
        ));
        assert!(matches!(
            sign_in_screen_end(Err(ConnectSmokeError::Timeout), true),
            Err(ConnectSmokeError::Timeout)
        ));
        let manual = sign_in_screen_end(Ok(SessionEnd::manual()), true).expect("manual end");
        assert_eq!(
            manual.reason,
            DisconnectReason::Terminal(TerminalDisconnect::Manual)
        );
    }

    #[test]
    fn connect_options_debug_redacts_password() {
        let options = ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "example.test".to_string(),
            port: 4443,
            use_tls: true,
            username: "automation".to_string(),
            password: "dummy-password".to_string(),
            timeout: Duration::from_secs(1),
            tls: TlsTrustConfig::default(),
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        };
        let debug = format!("{options:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("dummy-password"));
    }

    /// The reviewed regression: on a Mac whose HID registry describes no pen
    /// tablet (this test uses no physical tablet) and before any pen sample,
    /// the hello still offers typed pen, so a tablet used later in the
    /// session gets pressure without a reconnect.
    #[test]
    fn typed_pen_is_advertised_without_tablet_presence() {
        let expected = if cfg!(target_os = "macos") {
            InputCapabilityAvailability::Available
        } else {
            InputCapabilityAvailability::Unavailable
        };
        let input = deck_input_capabilities(true, cfg!(target_os = "macos"));
        assert_eq!(input.pen, expected);
        assert_eq!(input.pen_pressure, expected);
        assert!((1..=5).all(|button| input.mouse_buttons.accepts(button)));
        assert!(!input.mouse_buttons.accepts(6));
        assert_eq!(
            input.pixel_scroll,
            arcen_protocol::messages::GestureRouteMsg::Unknown
        );
        assert_eq!(
            input.gesture_routes.magnify,
            arcen_protocol::messages::GestureRouteMsg::Unknown
        );
        assert_eq!(
            deck_tablet_mode_capabilities(true, cfg!(target_os = "macos"), false).local_termination,
            expected
        );
        assert_eq!(
            deck_input_capabilities(false, cfg!(target_os = "macos")).pen,
            InputCapabilityAvailability::Unavailable
        );
        assert_eq!(
            deck_tablet_mode_capabilities(false, cfg!(target_os = "macos"), false)
                .local_termination,
            InputCapabilityAvailability::Unavailable
        );
    }

    /// A 0.15 host resolves the advertised capability with the same shared
    /// rule as before: typed pen is accepted when the host can inject it.
    #[test]
    fn a_0_15_host_accepts_the_advertised_typed_pen_capability() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let client = deck_tablet_mode_capabilities(true, cfg!(target_os = "macos"), false);
        let resolved = arcen_input::resolve_tablet_mode(
            arcen_input::TabletMode::LocalTermination,
            arcen_input::CapabilityAvailability::Available,
            arcen_input::CapabilityAvailability::Available,
            match client.usb_tablet_bridge {
                InputCapabilityAvailability::Available => {
                    arcen_input::CapabilityAvailability::Available
                }
                _ => arcen_input::CapabilityAvailability::Unavailable,
            },
            arcen_input::CapabilityAvailability::Unavailable,
        );
        assert_eq!(
            client.local_termination,
            InputCapabilityAvailability::Available
        );
        assert!(resolved.accepted);
        assert_eq!(resolved.active, arcen_input::TabletMode::LocalTermination);
        // The 0.15 wire shape is unchanged.
        let json = serde_json::to_value(client).unwrap();
        assert_eq!(json["local_termination"], "available");
        assert!(json.get("wacom_usb_bridge").is_some());
    }

    fn transfer_failed(sequence: u64) -> Value {
        serde_json::to_value(arcen_protocol::messages::ClipboardTransferFailedMsg::new(
            sequence,
            arcen_protocol::messages::ClipboardTransferFailure::BulkLaneFull,
        ))
        .unwrap()
    }

    #[test]
    fn a_late_clipboard_failure_notice_leaves_a_newer_transfer_alone() {
        let mut reassembler = arcen_protocol::clipboard::ClipboardReassembler::new(1024).unwrap();
        reassembler
            .begin(ClipboardDataMsg::new(
                6,
                ClipboardContentKind::TextUtf8,
                4,
                false,
            ))
            .unwrap();
        let (_, events, mut hints) = crate::runtime::session_events::session_events();
        handle_clipboard_transfer_failed(&transfer_failed(5), Some(&mut reassembler), &events);
        assert_eq!(reassembler.in_flight_sequence(), Some(6));
        // Copy 5 was superseded before it began here: nothing was lost now.
        assert!(hints.try_recv().is_err());
    }

    #[test]
    fn a_flood_of_clipboard_failure_notices_leaves_at_most_one_hint_waiting() {
        let mut reassembler = arcen_protocol::clipboard::ClipboardReassembler::new(1024).unwrap();
        let (_, events, mut hints) = crate::runtime::session_events::session_events();
        // The same notice again and again, then ever newer ones.
        for _ in 0..10_000 {
            handle_clipboard_transfer_failed(&transfer_failed(3), Some(&mut reassembler), &events);
        }
        for sequence in 4..10_000 {
            handle_clipboard_transfer_failed(
                &transfer_failed(sequence),
                Some(&mut reassembler),
                &events,
            );
        }
        assert!(matches!(
            hints.try_recv(),
            Ok(SessionEvent::ConnectionStatusHint(Some(_)))
        ));
        assert!(
            hints.try_recv().is_err(),
            "one hint waited, however many notices"
        );
    }

    #[test]
    fn a_clipboard_failure_notice_ahead_of_its_offer_refuses_the_offer() {
        let mut reassembler = arcen_protocol::clipboard::ClipboardReassembler::new(1024).unwrap();
        let (_, events, mut hints) = crate::runtime::session_events::session_events();
        handle_clipboard_transfer_failed(&transfer_failed(7), Some(&mut reassembler), &events);
        // The copy will be refused when its offer arrives: say so now.
        assert!(matches!(
            hints.try_recv(),
            Ok(SessionEvent::ConnectionStatusHint(Some(_)))
        ));
        assert_eq!(
            reassembler.begin(ClipboardDataMsg::new(
                7,
                ClipboardContentKind::TextUtf8,
                4,
                false
            )),
            Err(arcen_protocol::clipboard::ClipboardReassemblyError::StaleSequence)
        );
        reassembler
            .begin(ClipboardDataMsg::new(
                8,
                ClipboardContentKind::TextUtf8,
                4,
                false,
            ))
            .unwrap();
    }

    #[test]
    fn hard_usb_capability_does_not_depend_on_local_typed_pen_setting() {
        assert_eq!(
            deck_tablet_mode_capabilities(
                false,
                cfg!(target_os = "macos"),
                cfg!(feature = "native-tablet")
            )
            .usb_tablet_bridge,
            if cfg!(feature = "native-tablet") {
                InputCapabilityAvailability::Available
            } else {
                InputCapabilityAvailability::Unavailable
            }
        );
    }

    #[test]
    fn auth_and_hello_use_the_same_captured_timezone() {
        let options = ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "example.test".to_string(),
            port: 4443,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(1),
            tls: TlsTrustConfig::default(),
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: Some("Europe/Oslo".to_string()),
            cursor_preference: CursorMode::Host,
            clipboard_enabled: true,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        };
        let auth = auth_response_with_metadata(AuthResponse::none(), &options);
        let hello =
            client_hello_with_metadata(&options, &CorrelationId::from_uuid_v4_bytes([0; 16]));

        assert_eq!(auth.timezone, options.timezone);
        assert_eq!(hello.timezone, auth.timezone);
        assert_eq!(auth.cursor_preference, CursorMode::Host);
        // The automatic cursor is always asked for; the stored preference
        // goes with it unchanged, for hosts older than the automatic cursor.
        assert!(auth.cursor_automatic_v1 && hello.cursor_automatic_v1);
        assert_eq!(hello.cursor_preference, CursorMode::Host);
        let mut local = options.clone();
        local.cursor_preference = CursorMode::Local;
        let local_auth = auth_response_with_metadata(AuthResponse::none(), &local);
        let local_hello =
            client_hello_with_metadata(&local, &CorrelationId::from_uuid_v4_bytes([0; 16]));
        assert!(local_auth.cursor_automatic_v1 && local_hello.cursor_automatic_v1);
        assert_eq!(local_auth.cursor_preference, CursorMode::Local);
        let initial_video = auth
            .initial_video
            .as_ref()
            .expect("auth-time video request");
        assert_eq!(
            initial_video.quality,
            rust_viewer_quality_settings(&options.profile)
        );
        assert_eq!(
            initial_video.capabilities.av1, hello.supports_av1,
            "auth-time and ClientHello codec claims come from the same cached probe"
        );
        assert!(
            initial_video.capabilities.srgb_transfer && hello.supports_srgb_transfer,
            "the host decides the transfer before ServerHello, so the claim rides auth too"
        );
        assert_eq!(hello.cursor_preference, auth.cursor_preference);
    }

    #[test]
    fn clipboard_capability_requires_local_opt_in_and_exact_host_v1() {
        let options = ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "example.test".to_string(),
            port: 4443,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(1),
            tls: TlsTrustConfig::default(),
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: true,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        };
        let hello =
            client_hello_with_metadata(&options, &CorrelationId::from_uuid_v4_bytes([0; 16]));
        assert_eq!(hello.clipboard_protocol_version, CLIPBOARD_PROTOCOL_VERSION);
        assert!(hello.clipboard_text_c2s && hello.clipboard_image_s2c);

        let mut server: ServerHelloMsg = serde_json::from_value(serde_json::json!({
            "type": SERVER_HELLO,
            "clipboard": {
                "protocol_version": CLIPBOARD_PROTOCOL_VERSION,
                "direction": "both",
                "content": "all",
                "max_bytes": 1024
            }
        }))
        .unwrap();
        assert!(negotiate_clipboard(&server, true).is_some());
        assert!(negotiate_clipboard(&server, false).is_none());
        server.clipboard.as_mut().unwrap().protocol_version = 0;
        assert!(negotiate_clipboard(&server, true).is_none());
    }

    /// The 0.23.2 Windows Pier sent host text above the cap as a UTF-8
    /// prefix marked truncated. Piers no longer do, but a Deck still takes
    /// it from one.
    #[test]
    fn a_truncated_host_copy_from_a_0_23_2_pier_reaches_the_deck_clipboard() {
        let policy = ClipboardPolicyMsg {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            direction: arcen_protocol::messages::ClipboardDirectionMsg::Both,
            content: arcen_protocol::messages::ClipboardContentMsg::All,
            max_bytes: 10,
        };
        let session = ClipboardSession::new();
        session.set_policy(Some(policy));
        let mut reassembler = arcen_protocol::clipboard::ClipboardReassembler::new(10).unwrap();
        // Three of four CJK characters: the prefix that fits ten bytes.
        let prefix = "\u{6f22}\u{5b57}\u{6f22}".as_bytes().to_vec();
        let transfer = arcen_protocol::clipboard::ClipboardTransfer::new(
            7,
            arcen_protocol::messages::ClipboardContentKind::TextUtf8,
            prefix.clone(),
        )
        .unwrap()
        .with_truncated(true);
        handle_clipboard_offer(
            serde_json::to_value(transfer.offer()).unwrap(),
            Some(policy),
            Some(&mut reassembler),
        );
        for chunk in transfer.chunks().unwrap() {
            handle_clipboard_chunk(&chunk, Some(policy), Some(&mut reassembler), &session);
        }
        let item = session.take_inbound().expect("the prefix reaches the Deck");
        assert_eq!(item.sequence(), 7);
        assert_eq!(item.bytes(), prefix.as_slice());
        assert!(item.truncated());
    }

    /// #716: a host image is only admitted on the session loop; its PNG
    /// decode runs on the session's image checker, and the clipboard's
    /// thread collects the checked item. On main the loop decoded it and the
    /// item was in the inbound slot at once.
    #[test]
    fn a_host_image_is_decoded_on_the_checker_not_the_session_loop() {
        use crate::runtime::clipboard_session::tests::PNG_1X1;
        let policy = ClipboardPolicyMsg {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            direction: arcen_protocol::messages::ClipboardDirectionMsg::Both,
            content: arcen_protocol::messages::ClipboardContentMsg::All,
            max_bytes: 1024,
        };
        let session = ClipboardSession::new();
        session.set_policy(Some(policy));
        let deliver = |sequence: u64, bytes: &[u8]| {
            let mut reassembler =
                arcen_protocol::clipboard::ClipboardReassembler::new(1024).unwrap();
            let transfer = arcen_protocol::clipboard::ClipboardTransfer::new(
                sequence,
                arcen_protocol::messages::ClipboardContentKind::ImagePng,
                bytes.to_vec(),
            )
            .unwrap();
            handle_clipboard_offer(
                serde_json::to_value(transfer.offer()).unwrap(),
                Some(policy),
                Some(&mut reassembler),
            );
            for chunk in transfer.chunks().unwrap() {
                handle_clipboard_chunk(&chunk, Some(policy), Some(&mut reassembler), &session);
            }
        };
        let collected = |session: &ClipboardSession| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                session.collect_checked_inbound();
                if let Some(item) = session.take_inbound() {
                    return Some(item);
                }
                if std::time::Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        deliver(4, b"not a png at all");
        deliver(5, PNG_1X1);
        assert!(
            session.take_inbound().is_none(),
            "decoded on the session loop"
        );
        let item = collected(&session).expect("checked off the loop");
        assert_eq!((item.sequence(), item.bytes()), (5, PNG_1X1));
        // The malformed image was refused by the checker, or replaced by
        // the newer one before it was checked: never written.
        session.collect_checked_inbound();
        assert!(session.take_inbound().is_none());
    }

    #[test]
    fn outbound_clipboard_schedules_offer_then_one_chunk_per_turn() {
        let session = ClipboardSession::new();
        session.set_policy(Some(ClipboardPolicyMsg {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            direction: arcen_protocol::messages::ClipboardDirectionMsg::Both,
            content: arcen_protocol::messages::ClipboardContentMsg::All,
            max_bytes: u32::try_from(CLIPBOARD_CHUNK_PAYLOAD_BYTES + 1).unwrap(),
        }));
        let item = ClipboardItem::checked(
            session.negotiation().unwrap(),
            arcen_media::clipboard::ClipboardFlow::ClientToHost,
            4,
            arcen_media::clipboard::ClipboardKind::TextUtf8,
            vec![b'x'; CLIPBOARD_CHUNK_PAYLOAD_BYTES + 1],
            false,
        )
        .unwrap();
        assert!(session.queue_outbound(item));
        let turn = || match session.step_outbound().unwrap() {
            arcen_media::clipboard::relay::Step::Ready { message, .. } => {
                clipboard_wire_message(message).unwrap()
            }
            other => panic!("expected a message, got {other:?}"),
        };
        assert!(matches!(turn(), Message::Text(_)));
        let Message::Binary(first) = turn() else {
            panic!("first payload turn must be binary");
        };
        assert_eq!(
            first.len(),
            arcen_protocol::CLIPBOARD_HEADER_SIZE + CLIPBOARD_CHUNK_PAYLOAD_BYTES
        );
        // One whole bulk-lane record, which the lane refuses above 1 MiB.
        assert_eq!(
            arcen_protocol::lanes::SessionRecord::Binary(first.clone())
                .encode()
                .len(),
            arcen_protocol::CHUNK_BYTES
        );
        assert!(session.has_outbound_work());
        let Message::Binary(second) = turn() else {
            panic!("second payload turn must be binary");
        };
        assert_eq!(second.len(), arcen_protocol::CLIPBOARD_HEADER_SIZE + 1);
        assert!(!session.has_outbound_work());
    }

    #[tokio::test]
    async fn clipboard_waits_for_a_real_permit_then_sends_the_newest_copy() {
        let session = ClipboardSession::new();
        session.set_policy(Some(ClipboardPolicyMsg {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            direction: arcen_protocol::messages::ClipboardDirectionMsg::Both,
            content: arcen_protocol::messages::ClipboardContentMsg::All,
            max_bytes: 64,
        }));
        let offer = |sequence| {
            ClipboardItem::checked(
                session.negotiation().unwrap(),
                arcen_media::clipboard::ClipboardFlow::ClientToHost,
                sequence,
                arcen_media::clipboard::ClipboardKind::TextUtf8,
                b"replacement".to_vec(),
                false,
            )
            .unwrap()
        };
        assert!(session.queue_outbound(offer(1)));
        let (bulk, mut drained) = mpsc::channel(1);
        let (cancellation, _) = SessionCancellation::new();
        bulk.try_send(Message::Ping(vec![])).unwrap();
        let mut turn = Box::pin(clipboard_send_turn(&session, &bulk, &cancellation));
        assert!(matches!(futures_util::poll!(turn.as_mut()), Poll::Pending));
        assert!(session.queue_outbound(offer(2)));
        assert!(
            session.has_outbound_work(),
            "a full lane must not advance the transfer"
        );
        assert!(matches!(drained.recv().await, Some(Message::Ping(_))));
        turn.await.unwrap();
        let Message::Text(text) = drained.recv().await.unwrap() else {
            panic!("expected replacement's offer");
        };
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["sequence"], 2);
    }

    #[tokio::test]
    async fn cancelling_a_full_clipboard_turn_leaves_the_copy_pending() {
        let session = ClipboardSession::new();
        session.set_policy(Some(ClipboardPolicyMsg {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            direction: arcen_protocol::messages::ClipboardDirectionMsg::Both,
            content: arcen_protocol::messages::ClipboardContentMsg::All,
            max_bytes: 64,
        }));
        let item = ClipboardItem::checked(
            session.negotiation().unwrap(),
            arcen_media::clipboard::ClipboardFlow::ClientToHost,
            3,
            arcen_media::clipboard::ClipboardKind::TextUtf8,
            b"copy".to_vec(),
            false,
        )
        .unwrap();
        assert!(session.queue_outbound(item));
        let (bulk, mut drained) = mpsc::channel(1);
        let (cancellation, _) = SessionCancellation::new();
        bulk.try_send(Message::Ping(vec![])).unwrap();
        let mut turn = Box::pin(clipboard_send_turn(&session, &bulk, &cancellation));
        assert!(matches!(futures_util::poll!(turn.as_mut()), Poll::Pending));
        drop(turn);
        assert!(session.has_outbound_work());
        assert!(matches!(drained.recv().await, Some(Message::Ping(_))));
        clipboard_send_turn(&session, &bulk, &cancellation)
            .await
            .unwrap();
        assert!(matches!(drained.recv().await, Some(Message::Text(_))));
    }

    #[tokio::test]
    async fn cancellation_wins_when_clipboard_capacity_returns_at_the_same_time() {
        let session = ClipboardSession::new();
        session.set_policy(Some(ClipboardPolicyMsg {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            direction: arcen_protocol::messages::ClipboardDirectionMsg::Both,
            content: arcen_protocol::messages::ClipboardContentMsg::All,
            max_bytes: 64,
        }));
        assert!(
            session.queue_outbound(
                ClipboardItem::checked(
                    session.negotiation().unwrap(),
                    arcen_media::clipboard::ClipboardFlow::ClientToHost,
                    7,
                    arcen_media::clipboard::ClipboardKind::TextUtf8,
                    b"cancelled".to_vec(),
                    false,
                )
                .unwrap(),
            )
        );
        let (bulk, mut receiver) = mpsc::channel(1);
        bulk.try_send(Message::Ping(vec![])).unwrap();
        let (cancellation, _) = SessionCancellation::new();
        let mut turn = Box::pin(clipboard_send_turn(&session, &bulk, &cancellation));
        assert!(matches!(futures_util::poll!(turn.as_mut()), Poll::Pending));
        cancellation.close();
        assert!(matches!(receiver.recv().await, Some(Message::Ping(_))));
        assert!(matches!(turn.await, Err(ConnectSmokeError::SessionClosed)));
        assert!(session.has_outbound_work());
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn policy_withdrawal_cancels_a_waiting_clipboard_turn() {
        let session = ClipboardSession::new();
        session.set_policy(Some(ClipboardPolicyMsg {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            direction: arcen_protocol::messages::ClipboardDirectionMsg::Both,
            content: arcen_protocol::messages::ClipboardContentMsg::All,
            max_bytes: 64,
        }));
        assert!(
            session.queue_outbound(
                ClipboardItem::checked(
                    session.negotiation().unwrap(),
                    arcen_media::clipboard::ClipboardFlow::ClientToHost,
                    1,
                    arcen_media::clipboard::ClipboardKind::TextUtf8,
                    b"withdrawn".to_vec(),
                    false,
                )
                .unwrap(),
            )
        );
        let (bulk, mut receiver) = mpsc::channel(1);
        let (cancellation, _) = SessionCancellation::new();
        bulk.try_send(Message::Ping(vec![])).unwrap();
        let mut turn = Box::pin(clipboard_send_turn(&session, &bulk, &cancellation));
        assert!(matches!(futures_util::poll!(turn.as_mut()), Poll::Pending));
        session.clear();
        assert!(matches!(receiver.recv().await, Some(Message::Ping(_))));
        turn.await.unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(!session.has_outbound_work());
    }

    #[tokio::test]
    async fn full_bulk_stops_only_the_optional_usb_device_and_releases_it() {
        use arcen_usb_bridge::{AttachmentGeneration, UrbId, UsbSpeed};
        use std::num::NonZeroU64;

        struct Device {
            released: Arc<AtomicBool>,
        }
        impl crate::runtime::usb::UsbTabletResponder for Device {
            fn device(&self) -> arcen_protocol::messages::UsbHardDeviceMsg {
                arcen_protocol::messages::UsbHardDeviceMsg {
                    vendor_id: 0x1234,
                    product_id: 1,
                    bcd_device: 1,
                    device_class: 0,
                    speed: UsbSpeed::Full,
                    hid_report_descriptors: Vec::new(),
                    serial_number: None,
                }
            }
            fn update_pen(&mut self, _: arcen_input::PenEvent) {}
            fn submit<'a>(
                &'a mut self,
                _: arcen_protocol::UsbUrbSubmitHeader,
                _: &'a [u8],
            ) -> crate::runtime::usb::BoxFuture<
                'a,
                Result<crate::runtime::usb::UsbSubmitResult, String>,
            > {
                Box::pin(async { Ok(crate::runtime::usb::UsbSubmitResult::Pending) })
            }
            fn cancel(
                &mut self,
                _: AttachmentGeneration,
                _: UrbId,
            ) -> crate::runtime::usb::BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
                Box::pin(async { Ok(None) })
            }
            fn has_async_completions(&self) -> bool {
                false
            }
            fn next_completion(
                &mut self,
            ) -> crate::runtime::usb::BoxFuture<'_, Result<Vec<u8>, String>> {
                Box::pin(std::future::pending())
            }
            fn shutdown(self: Box<Self>) -> crate::runtime::usb::BoxFuture<'static, ()> {
                Box::pin(async move {
                    self.released.store(true, Ordering::Release);
                })
            }
        }

        let released = Arc::new(AtomicBool::new(false));
        let mut devices = crate::runtime::usb::UsbDevices::new(true);
        let responder = || {
            Box::new(Device {
                released: Arc::clone(&released),
            })
        };
        let record = devices.attach(responder(), "test").ok().unwrap();
        let generation = NonZeroU64::new(7).unwrap();
        assert!(
            devices
                .on_result(&arcen_protocol::messages::UsbDeviceResultMsg::attached(
                    record.device,
                    &record.usb_device,
                    generation,
                ))
                .is_none()
        );
        let (bulk, _rx) = mpsc::channel(1);
        bulk.try_send(Message::Ping(vec![])).unwrap();
        let mut pending = BulkPending {
            messages: VecDeque::from(vec![Message::Ping(vec![]); BULK_PENDING_LIMIT]),
            ..BulkPending::default()
        };
        let (cancellation, _) = SessionCancellation::new();
        let mut jobs = UsbShutdownJobs::default();
        send_usb_completion(
            &bulk,
            &mut pending,
            vec![1],
            Some(record.device),
            &mut devices,
            &mut jobs,
            &cancellation,
        )
        .unwrap();
        assert!(devices.handles().is_empty());
        assert_eq!(pending.len(), BULK_PENDING_LIMIT + 1);
        assert!(matches!(pending.back(), Some(Message::Text(_))));
        jobs.finish(tokio::time::Instant::now() + CLOSE_TIMEOUT)
            .await;
        assert!(released.load(Ordering::Acquire));

        devices.insert_hello(responder());
        let mut pending = BulkPending {
            messages: VecDeque::from(vec![Message::Ping(vec![]); BULK_PENDING_LIMIT]),
            ..BulkPending::default()
        };
        let mut jobs = UsbShutdownJobs::default();
        assert!(matches!(
            send_usb_completion(
                &bulk,
                &mut pending,
                vec![1],
                Some(arcen_protocol::messages::HELLO_USB_DEVICE),
                &mut devices,
                &mut jobs,
                &cancellation,
            ),
            Err(ConnectSmokeError::TransportUnavailable(_))
        ));
        assert_eq!(
            devices.handles(),
            [arcen_protocol::messages::HELLO_USB_DEVICE]
        );
        devices.take_all().pop().unwrap().shutdown().await;
    }

    #[tokio::test]
    async fn hung_optional_shutdown_cannot_hold_session_close_or_escape_the_job_bound() {
        use arcen_usb_bridge::{AttachmentGeneration, UrbId, UsbSpeed};

        struct Hung {
            dropped: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl Drop for Hung {
            fn drop(&mut self) {
                self.dropped.fetch_add(1, Ordering::AcqRel);
            }
        }
        impl crate::runtime::usb::UsbTabletResponder for Hung {
            fn device(&self) -> arcen_protocol::messages::UsbHardDeviceMsg {
                arcen_protocol::messages::UsbHardDeviceMsg {
                    vendor_id: 0x1234,
                    product_id: 1,
                    bcd_device: 1,
                    device_class: 0,
                    speed: UsbSpeed::Full,
                    hid_report_descriptors: Vec::new(),
                    serial_number: None,
                }
            }
            fn update_pen(&mut self, _: arcen_input::PenEvent) {}
            fn submit<'a>(
                &'a mut self,
                _: arcen_protocol::UsbUrbSubmitHeader,
                _: &'a [u8],
            ) -> crate::runtime::usb::BoxFuture<
                'a,
                Result<crate::runtime::usb::UsbSubmitResult, String>,
            > {
                Box::pin(std::future::pending())
            }
            fn cancel(
                &mut self,
                _: AttachmentGeneration,
                _: UrbId,
            ) -> crate::runtime::usb::BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
                Box::pin(std::future::pending())
            }
            fn has_async_completions(&self) -> bool {
                false
            }
            fn next_completion(
                &mut self,
            ) -> crate::runtime::usb::BoxFuture<'_, Result<Vec<u8>, String>> {
                Box::pin(std::future::pending())
            }
            fn shutdown(self: Box<Self>) -> crate::runtime::usb::BoxFuture<'static, ()> {
                Box::pin(async move {
                    let _owned = self;
                    std::future::pending::<()>().await;
                })
            }
        }

        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut jobs = UsbShutdownJobs::default();
        let count = usize::from(arcen_usb_bridge::MAX_HID_FORWARD_DEVICES) + 1;
        for _ in 0..count {
            jobs.schedule(Box::new(Hung {
                dropped: Arc::clone(&dropped),
            }));
        }
        assert!(jobs.saturated);
        assert_eq!(jobs.deferred.len(), 1);
        tokio::time::timeout(
            Duration::from_secs(2),
            jobs.finish(tokio::time::Instant::now()),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while dropped.load(Ordering::Acquire) != count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn session_command_sender_refuses_input_overload_without_signing_out() {
        let (sender, _receiver) = mpsc::unbounded_channel();
        let (cancellation, _) = SessionCancellation::new();
        let input = Arc::new(crate::runtime::lanes::InputAttachment::default());
        let commands = SessionCommandSender {
            sender,
            input: Some(input),
            cancellation,
        };
        for sequence in 0..arcen_input::INPUT_BACKLOG_CAP {
            commands
                .send(SessionCommand::Json(serde_json::json!({
                    "type": "key_event", "pressed": sequence % 2 == 0,
                    "scan_code": 4, "sequence": sequence,
                })))
                .unwrap();
        }
        assert!(
            commands
                .send(SessionCommand::Json(serde_json::json!({
                    "type": "key_event", "pressed": true, "scan_code": 4,
                })))
                .is_err()
        );
        assert!(!commands.session_closed());
    }

    #[test]
    fn input_overload_is_visible_without_masking_a_real_quic_loss() {
        let input = crate::runtime::lanes::InputAttachment::default();
        for sequence in 0..arcen_input::INPUT_BACKLOG_CAP {
            input
                .offer(serde_json::json!({
                    "type": "key_event", "pressed": true, "sequence": sequence
                }))
                .unwrap();
        }
        assert!(
            input
                .offer(serde_json::json!({"type": "key_event", "sequence": 513}))
                .is_err()
        );
        let end = session_lane_end(
            Some(arcen_transport::quic::LaneTerminal::Ended(
                arcen_transport::lanes::LaneEndReason::LaneExhausted(
                    arcen_protocol::lanes::LaneRole::InputCursor,
                ),
            )),
            &input,
        )
        .unwrap();
        assert!(end.message.contains("Input backlog full"));
        assert!(matches!(end.reason, DisconnectReason::Transient(_)));
        assert!(matches!(
            session_lane_end(
                Some(arcen_transport::quic::LaneTerminal::ConnectionLost(None)),
                &input,
            ),
            Err(ConnectSmokeError::UnexpectedEof)
        ));
    }

    #[test]
    fn a_session_future_dropped_before_first_poll_cannot_keep_accepting_input() {
        let input = Arc::new(crate::runtime::lanes::InputAttachment::default());
        let lifetime = InputSessionLifetime(Arc::clone(&input));
        let never_polled = async move {
            let _lifetime = lifetime;
            std::future::pending::<()>().await;
        };
        drop(never_polled);
        assert!(
            input
                .offer(serde_json::json!({"type": "key_event", "pressed": true}))
                .is_err()
        );
    }

    #[test]
    fn disabled_bulk_refuses_new_binary_and_json_without_refusing_control() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let (cancellation, _) = SessionCancellation::new();
        let commands = SessionCommandSender {
            sender,
            input: None,
            cancellation: Arc::clone(&cancellation),
        };
        cancellation.bulk_disabled.store(true, Ordering::Release);
        assert!(
            commands
                .send(SessionCommand::Json(
                    serde_json::json!({"type": "clipboard_data"})
                ))
                .is_err()
        );
        assert!(
            commands
                .send(SessionCommand::Binary(vec![
                    arcen_protocol::FrameType::Clipboard as u8,
                ]))
                .is_err()
        );
        commands
            .send(SessionCommand::Json(
                serde_json::json!({"type": "health_ping"}),
            ))
            .unwrap();
        assert!(matches!(receiver.try_recv(), Ok(SessionCommand::Json(_))));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(!commands.session_closed());
    }

    #[tokio::test]
    async fn bulk_pending_is_finite_and_uses_returned_capacity_before_refusing() {
        let (bulk, mut receiver) = mpsc::channel(1);
        bulk.try_send(Message::Ping(vec![255])).unwrap();
        let (cancellation, _) = SessionCancellation::new();
        let mut pending = VecDeque::new();
        for id in 0..BULK_PENDING_LIMIT {
            send_bulk(
                &bulk,
                &mut pending,
                Message::Ping(vec![u8::try_from(id).unwrap()]),
                &cancellation,
            )
            .unwrap();
        }
        assert_eq!(pending.len(), BULK_PENDING_LIMIT);
        assert!(matches!(
            send_bulk(&bulk, &mut pending, Message::Ping(vec![200]), &cancellation,),
            Err(ConnectSmokeError::Timeout)
        ));
        assert!(matches!(receiver.recv().await, Some(Message::Ping(bytes)) if bytes == [255]));
        send_bulk(&bulk, &mut pending, Message::Ping(vec![200]), &cancellation).unwrap();
        assert_eq!(pending.len(), BULK_PENDING_LIMIT);
        assert!(matches!(receiver.recv().await, Some(Message::Ping(bytes)) if bytes == [0]));
        cancellation.close();
        assert!(matches!(
            send_bulk(&bulk, &mut pending, Message::Ping(vec![201]), &cancellation,),
            Err(ConnectSmokeError::SessionClosed)
        ));

        let (closed_bulk, receiver) = mpsc::channel(1);
        drop(receiver);
        let (active, _) = SessionCancellation::new();
        assert!(matches!(
            send_bulk(
                &closed_bulk,
                &mut VecDeque::new(),
                Message::Ping(vec![]),
                &active,
            ),
            Err(ConnectSmokeError::Timeout)
        ));
    }

    #[test]
    fn terminal_backlog_over_sixty_four_never_accepts_generic_bulk_or_grows() {
        let mut pending = BulkPending::default();
        for id in 0..BULK_TERMINAL_LIMIT {
            queue_usb_terminal(&mut pending, Message::Ping(vec![u8::try_from(id).unwrap()]));
        }
        assert_eq!(pending.len(), BULK_TERMINAL_LIMIT);
        assert!(!pending.terminal_overflow);
        queue_usb_terminal(&mut pending, Message::Ping(vec![255]));
        assert_eq!(pending.len(), BULK_TERMINAL_LIMIT);
        assert!(
            pending.terminal_overflow,
            "the loop must disable the bulk lane"
        );

        let (bulk, _receiver) = mpsc::channel(1);
        bulk.try_send(Message::Ping(vec![254])).unwrap();
        let (cancellation, _) = SessionCancellation::new();
        assert!(matches!(
            send_bulk(&bulk, &mut pending, Message::Ping(vec![253]), &cancellation,),
            Err(ConnectSmokeError::Timeout)
        ));
        assert_eq!(pending.len(), BULK_TERMINAL_LIMIT);
    }

    #[test]
    fn disabling_bulk_discards_already_buffered_host_device_commands() {
        let (sender, mut incoming) = mpsc::channel(crate::runtime::lanes::BULK_CHANNEL);
        for _ in 0..crate::runtime::lanes::BULK_CHANNEL {
            sender.try_send(Message::Binary(vec![1])).unwrap();
        }
        assert_eq!(
            discard_disabled_bulk(&mut incoming),
            crate::runtime::lanes::BULK_CHANNEL
        );
        assert!(matches!(
            incoming.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn auth_submission_explicitly_clears_password_storage() {
        let mut submission = AuthSubmission {
            username: "operator".to_string(),
            password: "dummy-password".to_string(),
        };
        submission.clear_sensitive();
        assert!(submission.password.is_empty());
    }

    #[test]
    fn rust_viewer_quality_caps_native_stream_for_websocket_mvp() {
        let quality = rust_viewer_quality_settings(&StreamProfile::default());
        assert_eq!(quality.max_fps, 30);
        assert_eq!(quality.chroma, "yuv420");
        assert_eq!(quality.codec, "h264");
        assert_eq!(quality.bit_depth, "8");
        assert_eq!(quality.color_range, "limited");
        assert_eq!(quality.color_matrix, "bt709");
        assert_eq!(
            quality.encode_intent,
            arcen_media::EncodeIntent::Interactive.token(),
            "the MVP profile must stay latency-first; grading intent is only ever opt-in"
        );
        assert!(quality.enable_audio);
    }

    #[test]
    fn stream_profile_reaches_quality_settings() {
        let quality = rust_viewer_quality_settings(&StreamProfile {
            codec: "h265".to_string(),
            chroma: "yuv444".to_string(),
            video_selection: VideoSelectionIntent::ColorFidelity,
            max_fps: 60,
            bit_depth: "10".to_string(),
            color_range: "full".to_string(),
            color_matrix: "bt709".to_string(),
            transfer: "bt709".to_string(),
            color_primaries: "bt709".to_string(),
            encode_intent: "quality".to_string(),
            motion_priority: "motion".to_string(),
            pipeline: Some(arcen_protocol::messages::StreamPipeline::Grading),
        });
        assert_eq!(quality.codec, "h265");
        assert_eq!(quality.chroma, "yuv444");
        assert_eq!(quality.max_fps, 60);
        assert_eq!(quality.bit_depth, "10");
        assert_eq!(quality.color_range, "full");
        assert_eq!(quality.color_matrix, "bt709");
        assert_eq!(quality.video_selection, VideoSelectionIntent::ColorFidelity);
        assert_eq!(
            quality.encode_intent, "quality",
            "the requested intent must reach the wire verbatim -- the host reads this token to \
             choose its encoder preset and buffering"
        );
        assert_eq!(
            quality.motion_priority, "motion",
            "the requested motion/detail priority must reach the wire verbatim"
        );
    }

    #[test]
    fn full_frame_gate_retries_without_storming_until_keyframe_ack() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let commands = SessionCommandSender::for_test(sender);
        let mut gate = FullFrameRequestGate::with_interval(Duration::from_millis(10));
        gate.request();
        assert!(gate.send_due(&commands));
        assert!(!gate.send_due(&commands));
        assert!(gate.is_pending());
        std::thread::sleep(Duration::from_millis(15));
        assert!(gate.send_due(&commands));
        assert!(!gate.send_due(&commands));
        assert!(gate.is_pending());
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_err());

        gate.cancel_pending();
        std::thread::sleep(Duration::from_millis(15));
        assert!(!gate.send_due(&commands));
        assert!(!gate.is_pending());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn client_retry_interval_exceeds_host_throttle() {
        assert!(FULL_FRAME_RETRY_INTERVAL > Duration::from_millis(500));
    }

    #[test]
    fn rejects_oversized_control_before_json_allocation() {
        assert!(control_size_allowed(MAX_INCOMING_CONTROL_SIZE));
        assert!(!control_size_allowed(MAX_INCOMING_CONTROL_SIZE + 1));
    }

    /// A host holding a session a Deck may resume sends its disclaimer for
    /// a sign-in only (#625): a sign-in shows and acknowledges it, a resume
    /// is not refused for it, and it is validated like `disclaimer`.
    #[test]
    fn a_sign_in_disclaimer_is_shown_to_a_sign_in_and_ignored_by_a_resume() {
        let held: AuthRequest = serde_json::from_value(serde_json::json!({
            "type": AUTH_REQUEST,
            "auth_methods": ["pam", "resume"],
            "challenge": "",
            "salt": "",
            "auth_mode": "pam",
            "sign_in_disclaimer": "Authorized use only."
        }))
        .unwrap();
        assert!(validate_disclaimer(&held).is_ok());
        assert!(validate_resume_request(&held).is_ok());

        let sign_in = sign_in_challenge(held);
        assert_eq!(sign_in.disclaimer.as_deref(), Some("Authorized use only."));
        assert!(sign_in.sign_in_disclaimer.is_none());

        let shown = AuthRequest {
            disclaimer: Some("Shown".to_owned()),
            sign_in_disclaimer: Some("Other".to_owned()),
            ..sign_in.clone()
        };
        assert_eq!(
            sign_in_challenge(shown).disclaimer.as_deref(),
            Some("Shown")
        );

        let invalid = AuthRequest {
            disclaimer: None,
            sign_in_disclaimer: Some("Authorized use only.\n".to_owned()),
            ..sign_in
        };
        assert!(matches!(
            validate_disclaimer(&invalid),
            Err(ConnectSmokeError::InvalidDisclaimer(
                "text contains control characters"
            ))
        ));
    }

    #[test]
    fn rejects_disclaimer_control_characters() {
        let request: AuthRequest = serde_json::from_value(serde_json::json!({
            "type": AUTH_REQUEST,
            "auth_methods": ["pam"],
            "challenge": "",
            "salt": "",
            "auth_mode": "pam",
            "disclaimer": "Authorized use only.\n"
        }))
        .unwrap();
        assert!(matches!(
            validate_disclaimer(&request),
            Err(ConnectSmokeError::InvalidDisclaimer(
                "text contains control characters"
            ))
        ));
    }

    /// A loopback QUIC Pier for the session engine tests: it accepts one
    /// Deck, completes the Pier's half of the lane handshake and grants the
    /// attachment, then speaks the control lane in the Deck's own [`Message`]
    /// terms.
    /// The next session event, past the QUIC dial's connection-status hints.
    async fn next_session_event(handle: &mut SessionHandle) -> SessionEvent {
        loop {
            match timeout(Duration::from_secs(5), handle.events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                SessionEvent::ConnectionStatusHint(_) => {}
                event => return event,
            }
        }
    }

    struct LoopbackPier {
        endpoint: quinn::Endpoint,
        certificate_sha256: [u8; 32],
    }

    struct LoopbackPierControl {
        socket: SessionLaneSocket,
        _lanes: arcen_transport::quic::LaneConnection,
    }

    impl LoopbackPier {
        fn bind() -> Self {
            let key_pair = KeyPair::generate().unwrap();
            let mut params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            let certificate = params.self_signed(&key_pair).unwrap();
            let certificate_der: CertificateDer<'static> = certificate.der().clone();
            let private_key =
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
            let mut rustls_config = arcen_transport::tls::server_config_builder()
                .expect("tls13 builder")
                .with_no_client_auth()
                .with_single_cert(vec![certificate_der.clone()], private_key)
                .unwrap();
            rustls_config.alpn_protocols = vec![DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
            let quic_crypto = arcen_transport::quic::server_crypto(rustls_config).unwrap();
            let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
            server_config.transport_config(lane_transport_config_arc(
                &BoundedTransportPolicy::default(),
                arcen_protocol::lanes::LaneEndpoint::Pier,
            ));
            arcen_transport::quic::apply_direct_server_limits(&mut server_config);
            let endpoint =
                quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
            Self {
                endpoint,
                certificate_sha256: crate::runtime::tls::fingerprint_sha256(
                    certificate_der.as_ref(),
                ),
            }
        }

        fn port(&self) -> u16 {
            self.endpoint.local_addr().unwrap().port()
        }

        /// The Deck's trust: this Pier's certificate, pinned.
        fn tls(&self) -> TlsTrustConfig {
            TlsTrustConfig::pinned_certificate(self.certificate_sha256)
        }

        async fn accept(&self) -> LoopbackPierControl {
            let connection = self.endpoint.accept().await.unwrap().await.unwrap();
            let (lanes, control) = arcen_transport::quic::accept_session_lanes(
                connection,
                LaneRuntimeConfig::new(arcen_protocol::lanes::LaneEndpoint::Pier),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            let grant = arcen_transport::quic::grant_attachment(
                &lanes,
                std::num::NonZeroU64::new(1).unwrap(),
                arcen_protocol::lanes::LaneRoleSet::all(),
            )
            .unwrap();
            let mut socket = SessionLaneSocket::new(lanes.clone(), control);
            socket
                .send(arcen_protocol::lanes::SessionRecord::Text(
                    serde_json::to_string(&grant).unwrap(),
                ))
                .await
                .unwrap();
            LoopbackPierControl {
                socket,
                _lanes: lanes,
            }
        }
    }

    impl LoopbackPierControl {
        async fn send(
            &mut self,
            message: Message,
        ) -> Result<(), arcen_transport::quic::LaneSendError> {
            let record = crate::runtime::lanes::message_to_record(message)
                .expect("the test sends session records only");
            self.socket.send(record).await
        }

        async fn next(&mut self) -> Option<Result<Message, arcen_transport::quic::LaneExit>> {
            self.socket
                .next()
                .await
                .map(|record| record.map(crate::runtime::lanes::record_to_message))
        }
    }

    #[tokio::test]
    async fn connect_smoke_receives_server_hello_and_sends_client_hello() {
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());

        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            ws.send(Message::Text(
                serde_json::json!({
                    "type": SERVER_HELLO,
                    "server_name": "Mock Arcen",
                    "input_protocol_version": arcen_protocol::messages::INPUT_PROTOCOL_VERSION,
                    "version": "3.0.0",
                    "codec": "h264",
                    "negotiated_transport": arcen_protocol::CAPABILITY_TRANSPORT_QUIC
                })
                .to_string(),
            ))
            .await
            .unwrap();

            let Some(Ok(Message::Text(text))) = ws.next().await else {
                panic!("expected client_hello text frame");
            };
            let json: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(msg_type(&json), Some(CLIENT_HELLO));
            assert_eq!(json.get("capture_mode").unwrap(), "mirror_all");
            let sid = json
                .get("session_log_id")
                .and_then(Value::as_str)
                .expect("Deck sends a session log id");
            CorrelationId::parse_uuid(sid).expect("Deck sends a canonical UUID");
            // The network facts come from the platform's probe; a platform
            // without one sends none rather than a guess.
            assert!(json.get("network_snapshot").is_none());
            let Some(Ok(Message::Text(text))) = ws.next().await else {
                panic!("expected quality_settings text frame");
            };
            let json: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(json.get("type").unwrap(), "quality_settings");
            assert_eq!(json.get("max_fps").unwrap(), 30);
        });

        let result = connect_smoke(ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "127.0.0.1".to_string(),
            port: pier_port,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(5),
            tls: pier_tls,
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        })
        .await
        .unwrap();

        assert_eq!(result.fsm_state, "streaming");
        assert_eq!(result.server_hello.unwrap().server_name, "Mock Arcen");
        server.await.unwrap();
    }

    /// The test services with a USB component that may or may not be used
    /// on this system, counting every capture the session asks for.
    #[cfg(feature = "native-tablet")]
    struct UsbSystemServices {
        system: arcen_usb_bridge::NativeUsbSystem,
        captures: std::sync::atomic::AtomicUsize,
    }

    #[cfg(feature = "native-tablet")]
    impl crate::DeckServices for UsbSystemServices {
        fn build_identity(&self) -> arcen_protocol::messages::BuildIdentityMsg {
            crate::services::test_support::UnavailableServices.build_identity()
        }
        fn platform_summary(&self) -> String {
            "test".to_owned()
        }
        fn client_os(&self) -> crate::client_os::ClientOs {
            crate::client_os::ClientOs::Windows { build: 19_045 }
        }
        fn native_config_dir(&self) -> Option<std::path::PathBuf> {
            None
        }
        fn native_log_dir(&self) -> Option<std::path::PathBuf> {
            None
        }
        fn decode_capabilities(&self) -> DecodeCapabilities {
            DecodeCapabilities::default()
        }
        fn displays(&self) -> Vec<arcen_protocol::messages::ClientMonitor> {
            Vec::new()
        }
        fn display_color(
            &self,
            _display_id: u32,
        ) -> Option<arcen_protocol::messages::DisplayColorMsg> {
            None
        }
        fn captures_typed_pen(&self) -> bool {
            false
        }
        fn tablet_presence(&self) -> arcen_input::CapabilityAvailability {
            arcen_input::CapabilityAvailability::Unknown
        }
        fn open_clipboard(&self) -> Option<Box<dyn crate::clipboard::PlatformClipboard>> {
            None
        }
        fn start_microphone(
            &self,
            _sink: Arc<dyn crate::microphone::MicrophoneFrameSink>,
            _cancel: crate::microphone::MicrophoneCancel,
        ) -> Result<
            Box<dyn crate::microphone::MicrophoneStream>,
            crate::microphone::MicrophoneCaptureError,
        > {
            Err(crate::microphone::MicrophoneCaptureError::UnsupportedPlatform)
        }
        fn probe_network(&self, _host: &str, _port: u16) -> crate::network::NetworkProbeResult {
            crate::network::NetworkProbeResult {
                snapshot: None,
                permission: crate::network::NetworkIdentityPermission::NotRequested,
            }
        }
        fn outgoing_interface(&self, _peer: std::net::IpAddr) -> crate::network::OutgoingInterface {
            crate::network::OutgoingInterface::default()
        }
        fn timezone(&self) -> Option<String> {
            None
        }
        fn native_tablet_supported(&self) -> bool {
            self.system.is_supported()
        }
        fn forwards_usb_devices(&self) -> bool {
            self.system.is_supported()
        }
        fn start_usb_tablet_responder(
            &self,
            _request: arcen_usb_bridge::component_ipc::CaptureRequest,
        ) -> crate::runtime::usb::BoxFuture<
            'static,
            Result<Box<dyn crate::runtime::usb::UsbTabletResponder>, String>,
        > {
            self.captures
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err("no tablet in this test".to_owned()) })
        }
        fn start_usb_device_responder(
            &self,
            _vendor_id: u16,
            _product_id: u16,
            _serial: Option<String>,
        ) -> crate::runtime::usb::BoxFuture<
            'static,
            Result<Box<dyn crate::runtime::usb::UsbTabletResponder>, String>,
        > {
            self.captures
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err("no device in this test".to_owned()) })
        }
    }

    /// Connects to a Pier that offers the tablet bridge and device
    /// forwarding, with a tablet and another device ticked and Native
    /// tablet asked for; returns the client hello the Pier received and how
    /// many captures the session asked the services for.
    #[cfg(feature = "native-tablet")]
    async fn connect_with_saved_ticks(
        system: arcen_usb_bridge::NativeUsbSystem,
    ) -> (ClientHelloMsg, usize) {
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            ws.send(Message::Text(
                serde_json::json!({
                    "type": SERVER_HELLO,
                    "server_name": "Forwarding Pier",
                    "input_protocol_version": arcen_protocol::messages::INPUT_PROTOCOL_VERSION,
                    "version": "3.0.0",
                    "codec": "h264",
                    "negotiated_transport": arcen_protocol::CAPABILITY_TRANSPORT_QUIC,
                    "usb_hard_v1": true,
                    "device_capabilities": {
                        arcen_protocol::messages::USB_HID_FORWARD_CAPABILITY: true,
                        arcen_protocol::messages::USB_HARD_DEVICES_CAPABILITY: 4,
                    },
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let Some(Ok(Message::Text(text))) = ws.next().await else {
                panic!("expected client_hello text frame");
            };
            let _quality_settings = ws.next().await;
            serde_json::from_str::<ClientHelloMsg>(&text).unwrap()
        });
        let services = Arc::new(UsbSystemServices {
            system,
            captures: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut options = transport_test_options();
        options.services = Arc::clone(&services) as Arc<dyn crate::DeckServices>;
        options.port = pier_port;
        options.tls = pier_tls;
        options.timeout = Duration::from_secs(5);
        options.tablet_mode_requested = TabletModeMsg::UsbTabletBridge;
        options.usb_forward = crate::hid_devices::ForwardChoice::device(0x056a, 0x0317, None, true)
            .with(
                crate::hid_devices::ForwardChoice::device(0x1234, 0x0001, None, false).ticks()[0]
                    .clone(),
            );
        // The session engine, not the smoke check: only it captures.
        let handle = spawn_session(options);
        let hello = server.await.unwrap();
        // Every capture comes before the client hello that names it.
        let captures = services.captures.load(std::sync::atomic::Ordering::SeqCst);
        drop(handle);
        (hello, captures)
    }

    #[cfg(feature = "native-tablet")]
    #[tokio::test]
    async fn saved_ticks_where_the_component_may_not_run_capture_nothing_and_advertise_no_bridge() {
        // An ARM64 PC, and an unqualified release (Windows 10 while
        // arcen_usb_bridge::NATIVE_USB_QUALIFIED_ON_WINDOWS_10 is off).
        let arm64 = arcen_usb_bridge::windows_native_usb(Some(26_100), false);
        for system in [arm64, arcen_usb_bridge::NativeUsbSystem::NotQualified] {
            assert!(!system.is_supported());
            let (hello, captures) = connect_with_saved_ticks(system).await;
            assert_eq!(
                captures, 0,
                "no capture on a system that may not use the component: {system:?}"
            );
            assert_eq!(
                hello.tablet_mode_capabilities.usb_tablet_bridge,
                InputCapabilityAvailability::Unavailable
            );
            assert!(!hello.usb_hid_forward_v1());
            assert!(!hello.usb_hard_devices_v1());
            assert!(!hello.usb_hard_v1);
            assert_eq!(hello.tablet_mode_requested, TabletModeMsg::LocalTermination);
        }
    }

    #[cfg(feature = "native-tablet")]
    #[tokio::test]
    async fn saved_ticks_on_windows_10_22h2_and_windows_11_are_captured_and_the_bridge_offered() {
        for build in [19_045, 26_100] {
            let system = arcen_usb_bridge::windows_native_usb(Some(build), true);
            let (hello, captures) = connect_with_saved_ticks(system).await;
            assert!(captures >= 1, "build {build}");
            assert_eq!(
                hello.tablet_mode_capabilities.usb_tablet_bridge,
                InputCapabilityAvailability::Available,
                "build {build}"
            );
            assert!(
                hello.usb_hid_forward_v1() && hello.usb_hard_devices_v1(),
                "build {build}"
            );
        }
    }

    #[tokio::test]
    async fn spawn_session_emits_server_hello_event() {
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());

        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            ws.send(Message::Text(
                serde_json::json!({
                    "type": SERVER_HELLO,
                    "server_name": "Session Mock",
                    "input_protocol_version": arcen_protocol::messages::INPUT_PROTOCOL_VERSION,
                    "version": "3.0.0",
                    "codec": "h264",
                    "negotiated_transport": arcen_protocol::CAPABILITY_TRANSPORT_QUIC
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _client_hello = ws.next().await;
            let _quality_settings = ws.next().await;
        });

        let mut handle = spawn_session(ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "127.0.0.1".to_string(),
            port: pier_port,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(5),
            tls: pier_tls,
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        });

        let event = next_session_event(&mut handle).await;
        match event {
            SessionEvent::ServerHello(hello) => assert_eq!(hello.server_name, "Session Mock"),
            other => panic!("unexpected session event: {other:?}"),
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn streaming_refresh_is_typed_and_does_not_wait_for_acceptance() {
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());

        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            ws.send(Message::Text(
                serde_json::json!({
                    "type": AUTH_REQUEST,
                    "auth_methods": ["none", "resume"],
                    "challenge": "",
                    "salt": "",
                    "auth_mode": "none"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let Some(Ok(Message::Text(response))) = ws.next().await else {
                panic!("expected auth response");
            };
            let response: AuthResponse = serde_json::from_str(&response).unwrap();
            assert!(response.resume_requested);

            ws.send(Message::Text(
                serde_json::to_string(&auth_result(Some("grant-1"), Some(60), false)).unwrap(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                serde_json::json!({
                    "type": SERVER_HELLO,
                    "server_name": "Refresh Mock",
                    "input_protocol_version": arcen_protocol::messages::INPUT_PROTOCOL_VERSION,
                    "version": "3.0.0",
                    "codec": "h264",
                    "negotiated_transport": arcen_protocol::CAPABILITY_TRANSPORT_QUIC
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _client_hello = ws.next().await;
            let _quality_settings = ws.next().await;
            ws.send(Message::Text(
                serde_json::to_string(&auth_result(Some("grant-2"), Some(60), false)).unwrap(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                serde_json::json!({"type": "after_refresh"}).to_string(),
            ))
            .await
            .unwrap();
        });

        let mut handle = spawn_session_opt_in(
            ConnectOptions {
                display_refresh: None,
                services: crate::runtime::test_services(),
                host: "127.0.0.1".to_string(),
                port: pier_port,
                use_tls: true,
                username: String::new(),
                password: String::new(),
                timeout: Duration::from_secs(5),
                tls: pier_tls,
                profile: StreamProfile::default(),
                monitors: Vec::new(),
                displays_mode: String::new(),
                multi_monitor_topology: None,
                replace_incompatible_desktop: false,
                timezone: None,
                cursor_preference: CursorMode::Local,
                clipboard_enabled: false,
                microphone_enabled: false,
                tablet_input_enabled: true,
                tablet_mode_requested: TabletModeMsg::LocalTermination,
                telemetry: Arc::new(ClientTelemetry::default()),
                exact_still_image: false,
                keep_desk_private: true,
                canvas: crate::canvas::CanvasRequest::Unavailable,
                account_switch: crate::account_switch::AccountSwitchMode::Off,
                usb_forward: crate::hid_devices::ForwardChoice::nothing(),
                broker_route: None,
            },
            "03".repeat(32),
        );

        let initial = next_session_event(&mut handle).await;
        assert!(matches!(
            initial,
            SessionEvent::Authenticated(SessionAuthentication {
                kind: AuthenticationKind::InitialOptIn,
                ..
            })
        ));
        handle
            .commands
            .send(SessionCommand::AcceptAuthentication)
            .unwrap();
        assert!(matches!(
            next_session_event(&mut handle).await,
            SessionEvent::ServerHello(_)
        ));
        let refresh = next_session_event(&mut handle).await;
        assert!(matches!(
            refresh,
            SessionEvent::Authenticated(SessionAuthentication {
                kind: AuthenticationKind::Refresh,
                resume_window: Some(window),
                ..
            }) if window == Duration::from_secs(60)
        ));
        assert!(matches!(
            next_session_event(&mut handle).await,
            SessionEvent::Json(value) if msg_type(&value) == Some("after_refresh")
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn disclaimer_waits_for_decision_then_sends_exact_digest() {
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let (decision_ready_tx, decision_ready_rx) = tokio::sync::oneshot::channel();
        let disclaimer = "Authorized use only. Exact text.";
        let expected_digest = disclaimer_digest(disclaimer);

        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            ws.send(Message::Text(
                serde_json::json!({
                    "type": AUTH_REQUEST,
                    "auth_methods": ["pam"],
                    "challenge": "",
                    "salt": "",
                    "auth_mode": "pam",
                    "disclaimer": disclaimer
                })
                .to_string(),
            ))
            .await
            .unwrap();

            assert!(
                timeout(Duration::from_millis(100), ws.next())
                    .await
                    .is_err(),
                "Deck must not send an auth frame before the user decides"
            );
            decision_ready_tx.send(()).unwrap();

            let Some(Ok(Message::Text(text))) = ws.next().await else {
                panic!("expected auth_response");
            };
            let response: AuthResponse = serde_json::from_str(&text).unwrap();
            assert_eq!(
                response.disclaimer_acceptance_sha256.as_deref(),
                Some(expected_digest.as_str())
            );
            assert_eq!(response.username, "operator");
            assert_eq!(response.credential, "dummy-password");

            ws.send(Message::Text(
                serde_json::json!({
                    "type": "auth_result",
                    "success": true,
                    "message": "Authenticated"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                serde_json::json!({
                    "type": SERVER_HELLO,
                    "server_name": "Disclaimer Mock",
                    "input_protocol_version": arcen_protocol::messages::INPUT_PROTOCOL_VERSION,
                    "version": "3.0.0",
                    "codec": "h264",
                    "negotiated_transport": arcen_protocol::CAPABILITY_TRANSPORT_QUIC
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _client_hello = ws.next().await;
            let _quality = ws.next().await;
        });

        let mut handle = spawn_session(ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "127.0.0.1".to_string(),
            port: pier_port,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(5),
            tls: pier_tls,
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        });
        let auth_request = next_session_event(&mut handle).await;
        match auth_request {
            SessionEvent::AuthRequired(request) => {
                assert_eq!(request.disclaimer.as_deref(), Some(disclaimer));
            }
            other => panic!("unexpected session event: {other:?}"),
        }
        decision_ready_rx.await.unwrap();
        handle
            .commands
            .send(SessionCommand::SubmitAuth(AuthSubmission {
                username: "operator".to_string(),
                password: "dummy-password".to_string(),
            }))
            .unwrap();
        let hello = next_session_event(&mut handle).await;
        assert!(matches!(hello, SessionEvent::ServerHello(_)));
        assert_eq!(
            crate::runtime::lanes::SECRET_SENDS.with(std::cell::Cell::get),
            1,
            "the sign-in leaves through the wiped secret frame"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn declining_disclaimer_sends_no_auth_response() {
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let (decision_ready_tx, decision_ready_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            ws.send(Message::Text(
                serde_json::json!({
                    "type": AUTH_REQUEST,
                    "auth_methods": ["pam"],
                    "challenge": "",
                    "salt": "",
                    "auth_mode": "pam",
                    "disclaimer": "Authorized use only."
                })
                .to_string(),
            ))
            .await
            .unwrap();
            assert!(
                timeout(Duration::from_millis(100), ws.next())
                    .await
                    .is_err()
            );
            decision_ready_tx.send(()).unwrap();
            match ws.next().await {
                Some(Ok(Message::Close(_))) | None => {}
                Some(Ok(Message::Text(_))) => panic!("decline must not send auth_response"),
                other => panic!("unexpected frame after decline: {other:?}"),
            }
        });

        let mut handle = spawn_session(ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "127.0.0.1".to_string(),
            port: pier_port,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(5),
            tls: pier_tls,
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        });
        assert!(matches!(
            next_session_event(&mut handle).await,
            SessionEvent::AuthRequired(_)
        ));
        decision_ready_rx.await.unwrap();
        handle
            .commands
            .send(SessionCommand::DeclineDisclaimer)
            .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connect_smoke_fails_instead_of_accepting_disclaimer() {
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            ws.send(Message::Text(
                serde_json::json!({
                    "type": AUTH_REQUEST,
                    "auth_methods": ["pam"],
                    "challenge": "",
                    "salt": "",
                    "auth_mode": "pam",
                    "disclaimer": "Authorized use only."
                })
                .to_string(),
            ))
            .await
            .unwrap();
            assert!(
                !matches!(ws.next().await, Some(Ok(Message::Text(_)))),
                "smoke client must not auto-accept"
            );
        });

        let error = connect_smoke(ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "127.0.0.1".to_string(),
            port: pier_port,
            use_tls: true,
            username: "operator".to_string(),
            password: "dummy-password".to_string(),
            timeout: Duration::from_secs(5),
            tls: pier_tls,
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        })
        .await
        .unwrap_err();
        assert!(matches!(error, ConnectSmokeError::DisclaimerRequired));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn session_command_sends_json_to_server() {
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());

        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            ws.send(Message::Text(
                serde_json::json!({
                    "type": SERVER_HELLO,
                    "server_name": "Command Mock",
                    "input_protocol_version": arcen_protocol::messages::INPUT_PROTOCOL_VERSION,
                    "version": "3.0.0",
                    "codec": "h264",
                    "negotiated_transport": arcen_protocol::CAPABILITY_TRANSPORT_QUIC
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _client_hello = ws.next().await.unwrap().unwrap();
            let quality = ws.next().await.unwrap().unwrap();
            match quality {
                Message::Text(text) => {
                    let json: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(json.get("type").unwrap(), "quality_settings");
                }
                other => panic!("unexpected quality frame: {other:?}"),
            }
            let command = ws.next().await.unwrap().unwrap();
            match command {
                Message::Text(text) => {
                    let json: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(json.get("type").unwrap(), "request_full_frame");
                }
                other => panic!("unexpected command frame: {other:?}"),
            }
        });

        let mut handle = spawn_session(ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "127.0.0.1".to_string(),
            port: pier_port,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(5),
            tls: pier_tls,
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        });
        let _ = next_session_event(&mut handle).await;
        handle
            .commands
            .send(SessionCommand::Json(serde_json::json!({
                "type": "request_full_frame"
            })))
            .unwrap();
        server.await.unwrap();
    }

    #[derive(Clone, Default)]
    struct EndLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for EndLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for EndLog {
        type Writer = Self;

        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    // The close logs from spawned tasks, so the subscriber is global.
    fn shared_end_log() -> EndLog {
        static LOG: std::sync::OnceLock<EndLog> = std::sync::OnceLock::new();
        LOG.get_or_init(|| {
            let log = EndLog::default();
            tracing::subscriber::set_global_default(
                tracing_subscriber::fmt()
                    .with_writer(log.clone())
                    .with_ansi(false)
                    .finish(),
            )
            .unwrap();
            log
        })
        .clone()
    }

    /// What the Deck's session `sid` logged about its end after byte
    /// `from`, once its cause line has arrived and a moment more has shown
    /// no extra line.
    async fn deck_end_lines(log: &EndLog, from: usize, sid: &str) -> Vec<String> {
        let lines = || {
            let text = String::from_utf8(log.0.lock().unwrap()[from..].to_vec()).unwrap();
            text.lines()
                .filter(|line| line.contains(sid))
                .filter_map(|line| {
                    let what = line.split_once("arcen::transport: ")?.1;
                    let what = what.rsplit_once(" connection=")?.0;
                    (what.starts_with("control lane ended")
                        || what.starts_with("QUIC connection ended"))
                    .then(|| what.to_owned())
                })
                .collect::<Vec<_>>()
        };
        for _ in 0..80 {
            if lines().iter().any(|line| line.starts_with("QUIC")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        lines()
    }

    /// A Deck session at `port` past its hello exchange: the handle, the
    /// Pier's end, the Deck's session id and where its logging starts.
    async fn deck_in_streaming(
        pier: &LoopbackPier,
        port: u16,
        log: &EndLog,
    ) -> (SessionHandle, LoopbackPierControl, String, usize) {
        let from = log.0.lock().unwrap().len();
        let mut options = switch_options(port, pier.tls());
        options.account_switch = crate::account_switch::AccountSwitchMode::Off;
        let handle = spawn_session(options);
        let mut ws = pier.accept().await;
        ws.send(Message::Text(
            serde_json::json!({
                "type": SERVER_HELLO,
                "server_name": "Mock Arcen",
                "input_protocol_version": arcen_protocol::messages::INPUT_PROTOCOL_VERSION,
                "version": "3.0.0",
                "codec": "h264",
                "negotiated_transport": arcen_protocol::CAPABILITY_TRANSPORT_QUIC
            })
            .to_string(),
        ))
        .await
        .unwrap();
        let Some(Ok(Message::Text(hello))) = ws.next().await else {
            panic!("client_hello expected");
        };
        let sid = serde_json::from_str::<Value>(&hello).unwrap()["session_log_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let _quality = ws.next().await.unwrap().unwrap();
        (handle, ws, sid, from)
    }

    async fn deck_ends(handle: &mut SessionHandle) {
        loop {
            let event = timeout(Duration::from_secs(15), handle.events.recv())
                .await
                .unwrap()
                .unwrap();
            if matches!(event, SessionEvent::Ended(_)) {
                return;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deck_that_stalls_logs_the_stall_then_its_quic_cause() {
        let log = shared_end_log();
        let pier = LoopbackPier::bind();
        let (mut handle, _ws, sid, from) = deck_in_streaming(&pier, pier.port(), &log).await;
        // The Pier holds the session open and says nothing: the Deck's own
        // timer is the only thing that can end it.
        deck_ends(&mut handle).await;
        assert_eq!(
            deck_end_lines(&log, from, &sid).await,
            [
                "control lane ended: local_stall",
                "QUIC connection ended: local_close"
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pier_that_finishes_first_beats_the_decks_stall_timer() {
        let log = shared_end_log();
        let pier = LoopbackPier::bind();
        let (mut handle, ws, sid, from) = deck_in_streaming(&pier, pier.port(), &log).await;
        drop(ws);
        deck_ends(&mut handle).await;
        let lines = deck_end_lines(&log, from, &sid).await;
        let peer_code = format!(
            "QUIC connection ended: peer_closed({})",
            arcen_protocol::lanes::SESSION_CLOSED_CLOSE_CODE
        );
        assert!(
            matches!(lines.as_slice(), [first, cause]
                if first == "control lane ended: clean_eof"
                    && (cause == "QUIC connection ended: local_close" || *cause == peer_code)),
            "{lines:?}"
        );
    }

    const SWITCH_OFFER_ID: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn switch_options(port: u16, tls: TlsTrustConfig) -> ConnectOptions {
        ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: "127.0.0.1".to_string(),
            port,
            use_tls: true,
            username: String::new(),
            password: String::new(),
            timeout: Duration::from_secs(5),
            tls,
            profile: StreamProfile::default(),
            monitors: Vec::new(),
            displays_mode: String::new(),
            multi_monitor_topology: None,
            replace_incompatible_desktop: false,
            timezone: None,
            cursor_preference: CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            telemetry: Arc::new(ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Interactive,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        }
    }

    /// The Pier's half up to its offer: a PAM sign-in whose
    /// `auth_response` must ask for `account_switch_v1`, answered with an
    /// offer instead of `auth_result`.
    async fn pier_offers_switch(ws: &mut LoopbackPierControl, expires_in_secs: u32) {
        pier_offers_switch_to(ws, expires_in_secs, true).await;
    }

    /// [`pier_offers_switch`] to a Deck that `asked` for it, or not.
    async fn pier_offers_switch_to(
        ws: &mut LoopbackPierControl,
        expires_in_secs: u32,
        asked: bool,
    ) {
        ws.send(Message::Text(
            serde_json::json!({
                "type": AUTH_REQUEST,
                "auth_methods": ["pam"],
                "challenge": "",
                "salt": "",
                "auth_mode": "pam"
            })
            .to_string(),
        ))
        .await
        .unwrap();
        let Some(Ok(Message::Text(text))) = ws.next().await else {
            panic!("expected auth_response");
        };
        let response: AuthResponse = serde_json::from_str(&text).unwrap();
        assert_eq!(response.account_switch_v1, asked);
        let offer =
            arcen_protocol::messages::AccountSwitchOfferMsg::new(SWITCH_OFFER_ID, expires_in_secs)
                .unwrap();
        ws.send(Message::Text(serde_json::to_string(&offer).unwrap()))
            .await
            .unwrap();
    }

    async fn pier_reads_reply(
        ws: &mut LoopbackPierControl,
    ) -> arcen_protocol::messages::AccountSwitchReplyMsg {
        let Some(Ok(Message::Text(text))) = ws.next().await else {
            panic!("expected account_switch_reply");
        };
        let reply: arcen_protocol::messages::AccountSwitchReplyMsg =
            serde_json::from_str(&text).unwrap();
        reply.validate().unwrap();
        assert_eq!(reply.offer_id, SWITCH_OFFER_ID);
        reply
    }

    async fn pier_sends_result(
        ws: &mut LoopbackPierControl,
        outcome: arcen_protocol::messages::AccountSwitchOutcomeMsg,
    ) {
        let result =
            arcen_protocol::messages::AccountSwitchResultMsg::new(SWITCH_OFFER_ID, outcome);
        ws.send(Message::Text(serde_json::to_string(&result).unwrap()))
            .await
            .unwrap();
    }

    /// Signs in through the session engine until the offer reaches the UI.
    async fn deck_sees_offer(handle: &mut SessionHandle, expires_in_secs: u64) {
        assert!(matches!(
            next_session_event(handle).await,
            SessionEvent::AuthRequired(_)
        ));
        handle
            .commands
            .send(SessionCommand::SubmitAuth(AuthSubmission {
                username: "bob".to_string(),
                password: "dummy-password".to_string(),
            }))
            .unwrap();
        assert_eq!(
            match next_session_event(handle).await {
                SessionEvent::AccountSwitch(news) => news,
                other => panic!("expected the offer, got {other:?}"),
            },
            crate::account_switch::AccountSwitchNews::Offered {
                expires_in: Duration::from_secs(expires_in_secs)
            }
        );
    }

    async fn ended(handle: &mut SessionHandle) -> SessionEnd {
        loop {
            match next_session_event(handle).await {
                SessionEvent::Ended(end) => return end,
                SessionEvent::AccountSwitch(_) => {}
                other => panic!("expected the end, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_confirmed_switch_reports_its_progress_then_signs_in_on_the_same_connection() {
        use crate::account_switch::AccountSwitchNews;
        use arcen_protocol::messages::{AccountSwitchChoiceMsg, AccountSwitchOutcomeMsg};
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            pier_offers_switch(&mut ws, 120).await;
            assert!(
                timeout(Duration::from_millis(100), ws.next())
                    .await
                    .is_err(),
                "nothing is answered before the user chooses"
            );
            let reply = pier_reads_reply(&mut ws).await;
            assert_eq!(reply.choice, AccountSwitchChoiceMsg::Confirm);
            pier_sends_result(&mut ws, AccountSwitchOutcomeMsg::SignedOut).await;
            ws.send(Message::Text(
                serde_json::json!({"type": "auth_result", "success": true, "message": "ok"})
                    .to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                serde_json::json!({
                    "type": SERVER_HELLO,
                    "server_name": "Switched",
                    "input_protocol_version": arcen_protocol::messages::INPUT_PROTOCOL_VERSION,
                    "version": "3.0.0",
                    "codec": "h264",
                    "negotiated_transport": arcen_protocol::CAPABILITY_TRANSPORT_QUIC
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _client_hello = ws.next().await;
            let _quality = ws.next().await;
        });
        let mut handle = spawn_session(switch_options(pier_port, pier_tls));
        deck_sees_offer(&mut handle, 120).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        handle
            .commands
            .send(SessionCommand::AccountSwitch(
                AccountSwitchChoiceMsg::Confirm,
            ))
            .unwrap();
        for expected in [AccountSwitchNews::SigningOut, AccountSwitchNews::SignedOut] {
            assert!(matches!(
                next_session_event(&mut handle).await,
                SessionEvent::AccountSwitch(news) if news == expected
            ));
        }
        assert!(matches!(
            next_session_event(&mut handle).await,
            SessionEvent::ServerHello(hello) if hello.server_name == "Switched"
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn closing_the_deck_during_the_question_answers_cancel() {
        use arcen_protocol::messages::AccountSwitchChoiceMsg;
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            pier_offers_switch(&mut ws, 120).await;
            assert_eq!(
                pier_reads_reply(&mut ws).await.choice,
                AccountSwitchChoiceMsg::Cancel
            );
        });
        let mut handle = spawn_session(switch_options(pier_port, pier_tls));
        deck_sees_offer(&mut handle, 120).await;
        handle.commands.send(SessionCommand::Close).unwrap();
        assert_eq!(
            ended(&mut handle).await.reason,
            DisconnectReason::Terminal(TerminalDisconnect::Manual)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn an_unanswered_offer_cancels_when_it_expires() {
        use crate::account_switch::AccountSwitchStop;
        use arcen_protocol::messages::AccountSwitchChoiceMsg;
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            pier_offers_switch(&mut ws, 1).await;
            assert_eq!(
                pier_reads_reply(&mut ws).await.choice,
                AccountSwitchChoiceMsg::Cancel
            );
        });
        let mut handle = spawn_session(switch_options(pier_port, pier_tls));
        deck_sees_offer(&mut handle, 1).await;
        assert_eq!(
            ended(&mut handle).await.reason,
            DisconnectReason::Terminal(TerminalDisconnect::AccountSwitch(
                AccountSwitchStop::Expired
            ))
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_pier_that_withdraws_the_offer_ends_it_with_its_outcome() {
        use crate::account_switch::AccountSwitchStop;
        use arcen_protocol::messages::AccountSwitchOutcomeMsg;
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            pier_offers_switch(&mut ws, 120).await;
            pier_sends_result(&mut ws, AccountSwitchOutcomeMsg::Stale).await;
            let _ = ws.next().await;
        });
        let mut handle = spawn_session(switch_options(pier_port, pier_tls));
        deck_sees_offer(&mut handle, 120).await;
        assert_eq!(
            ended(&mut handle).await.reason,
            DisconnectReason::Terminal(TerminalDisconnect::AccountSwitch(AccountSwitchStop::Stale))
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_sign_in_after_the_sign_out_is_a_failed_new_login() {
        use crate::account_switch::AccountSwitchStop;
        use arcen_protocol::messages::{AccountSwitchChoiceMsg, AccountSwitchOutcomeMsg};
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            pier_offers_switch(&mut ws, 120).await;
            let _ = pier_reads_reply(&mut ws).await;
            pier_sends_result(&mut ws, AccountSwitchOutcomeMsg::SignedOut).await;
            ws.send(Message::Text(
                serde_json::json!({
                    "type": "auth_result",
                    "success": false,
                    "message": "console_sign_in_failed: the login screen did not start a session"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await;
        });
        let mut handle = spawn_session(switch_options(pier_port, pier_tls));
        deck_sees_offer(&mut handle, 120).await;
        handle
            .commands
            .send(SessionCommand::AccountSwitch(
                AccountSwitchChoiceMsg::Confirm,
            ))
            .unwrap();
        let end = ended(&mut handle).await;
        assert_eq!(
            end.reason,
            DisconnectReason::Terminal(TerminalDisconnect::AccountSwitch(
                AccountSwitchStop::NewLoginFailed
            ))
        );
        assert!(
            end.message.contains("console_sign_in_failed"),
            "{}",
            end.message
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_connection_that_did_not_opt_in_never_asks_and_refuses_an_offer() {
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            pier_offers_switch_to(&mut ws, 120, false).await;
            let _ = ws.next().await;
        });
        let mut options = switch_options(pier_port, pier_tls);
        options.account_switch = crate::account_switch::AccountSwitchMode::Off;
        let mut handle = spawn_session(options);
        assert!(matches!(
            next_session_event(&mut handle).await,
            SessionEvent::AuthRequired(_)
        ));
        handle
            .commands
            .send(SessionCommand::SubmitAuth(AuthSubmission {
                username: "bob".to_string(),
                password: "dummy-password".to_string(),
            }))
            .unwrap();
        // No question, no wait for one: the offer ends the attempt at once.
        assert_eq!(
            ended(&mut handle).await.reason,
            DisconnectReason::Terminal(TerminalDisconnect::Protocol)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_scripted_tool_answers_with_its_own_choice_without_a_window() {
        use crate::account_switch::{AccountSwitchMode, AccountSwitchStop};
        use arcen_protocol::messages::{AccountSwitchChoiceMsg, AccountSwitchOutcomeMsg};
        let pier = LoopbackPier::bind();
        let (pier_port, pier_tls) = (pier.port(), pier.tls());
        let server = tokio::spawn(async move {
            let mut ws = pier.accept().await;
            pier_offers_switch(&mut ws, 120).await;
            assert_eq!(
                pier_reads_reply(&mut ws).await.choice,
                AccountSwitchChoiceMsg::Confirm
            );
            pier_sends_result(&mut ws, AccountSwitchOutcomeMsg::LogoutVetoed).await;
            let _ = ws.next().await;
        });
        let mut options = switch_options(pier_port, pier_tls);
        options.account_switch = AccountSwitchMode::Scripted(AccountSwitchChoiceMsg::Confirm);
        let mut handle = spawn_session(options);
        deck_sees_offer(&mut handle, 120).await;
        assert_eq!(
            ended(&mut handle).await.reason,
            DisconnectReason::Terminal(TerminalDisconnect::AccountSwitch(
                AccountSwitchStop::LogoutVetoed
            ))
        );
        server.await.unwrap();
    }
}
