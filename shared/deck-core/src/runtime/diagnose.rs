// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The connection test behind `arcen-deck diagnose` and **Test connection**.
//!
//! Shared by both Decks: it resolves, probes, dials and reads, and hands what
//! it saw to [`arcen_session::connection_diagnostics`], which owns the steps,
//! findings and wording. The only platform fact it needs is the outgoing
//! interface, which comes from [`DeckServices`]. It never sends a user name
//! or password: the only thing written to the Pier is the QUIC/TLS handshake,
//! the control lane's opening, and one empty UDP datagram.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arcen_protocol::messages::{AUTH_REQUEST, AuthRequest, SERVER_HELLO, ServerHelloMsg, msg_type};
use arcen_session::connection_diagnostics::{
    AddressAttempt, DiagnosticReport, DiagnosticTarget, ExpectedIdentity, ExpectedPin,
    GreetingObservation, HandshakeOutcome, Observations, PathObservation, PinKind,
    PresentedCertificate, ResolutionObservation, RoundTripObservation, UdpProbe, assess,
    classify_udp_probe_error,
};
use arcen_telemetry::QosTargets;
use arcen_transport::BoundedTransportPolicy;
use arcen_transport::quic::{
    DIRECT_QUIC_ALPN_PROTOCOL, DirectQuicDialParams, LaneRuntimeConfig, MtuDiscovery,
    QuicTransportError, SessionLaneSetupError, SessionLaneSocket, connect_session_lanes,
    lane_transport_config_arc,
};
use arcen_transport::tls::TlsPin;
use tokio::time::timeout;

use crate::network::OutgoingInterface;
use crate::runtime::lanes::DeckLaneSocket;
use crate::runtime::session::{ConnectSmokeError, recv_json};
use crate::runtime::tls::{
    DiagnosticCapture, diagnostic_quic_rustls_config, format_fingerprint,
    is_tofu_pin_mismatch_message,
};
use crate::services::DeckServices;
use crate::trusted_pins::TrustedPinStore;

/// How long the resolver may take.
pub const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one address may take to complete the handshake.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);
/// How long the Pier may take to ask for sign-in.
pub const GREETING_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to listen for an ICMP refusal of the probe datagram.
const PROBE_WAIT: Duration = Duration::from_millis(600);
/// Most addresses tried for one name.
const MAX_ADDRESSES: usize = 4;
/// How long a connected test waits for path MTU discovery, when it is on.
const MTU_SEARCH_WAIT: Duration = Duration::from_millis(1_500);

/// How long each waited-on step may take.
#[derive(Debug, Clone, Copy)]
struct Budgets {
    resolve: Duration,
    handshake: Duration,
    greeting: Duration,
}

impl Budgets {
    const PRODUCTION: Self = Self {
        resolve: RESOLVE_TIMEOUT,
        handshake: HANDSHAKE_TIMEOUT,
        greeting: GREETING_TIMEOUT,
    };
}

/// Where an expected pin came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinOrigin {
    /// This Deck's `trusted_pins.json`.
    Remembered,
    /// Given for this run.
    Supplied,
}

/// What to test.
#[derive(Debug, Clone)]
pub struct DiagnoseRequest {
    pub target: DiagnosticTarget,
    pub pin: Option<(TlsPin, PinOrigin)>,
}

impl DiagnoseRequest {
    /// Tests `target`, expecting the identity this Deck remembers for it in
    /// `pins`.
    #[must_use]
    pub fn with_remembered_pin(target: DiagnosticTarget, pins: &TrustedPinStore) -> Self {
        let pin = remembered_pin(&target, pins).map(|pin| (pin, PinOrigin::Remembered));
        Self { target, pin }
    }
}

/// The identity `pins` remembers for `target`, keyed as the Deck keys it.
#[must_use]
pub fn remembered_pin(target: &DiagnosticTarget, pins: &TrustedPinStore) -> Option<TlsPin> {
    pins.resolved()
        .get(&format!("{}:{}", target.host, target.port))
        .copied()
}

/// One line naming this Deck build, for the report header.
#[must_use]
pub fn deck_label(services: &dyn DeckServices) -> String {
    let build = services.build_identity();
    format!(
        "Arcen Deck {} (build {}, {})",
        build.version, build.build_id, build.source_revision
    )
}

/// Runs every step and assesses the result.
pub async fn run(request: DiagnoseRequest, services: Arc<dyn DeckServices>) -> DiagnosticReport {
    let addresses = system_addresses(&request.target.host, request.target.port);
    let observations = observe(&request, Budgets::PRODUCTION, addresses, |peer| {
        services.outgoing_interface(peer)
    })
    .await;
    report(&request, &observations)
}

/// How a test started with [`spawn`] ended: its report, or a short
/// actionable reason it could not run (shown by the connection test's
/// panel, which then offers Run again).
pub type SpawnOutcome = Result<DiagnosticReport, String>;

/// Calls `done` once, with whichever outcome comes first.
type Finish = Arc<dyn Fn(SpawnOutcome) + Send + Sync>;

const COULD_NOT_RUN: &str = "The connection test could not run";

/// Runs the test off the caller's thread, on the session runtime when there
/// is one, else on a thread and runtime of its own, and hands `done` the
/// report (which wakes the UI), or why the test could not run: a thread or
/// runtime that cannot start, or a test that stops unexpectedly. `done` is
/// always called exactly once.
pub fn spawn(
    request: DiagnoseRequest,
    services: Arc<dyn DeckServices>,
    done: impl FnOnce(SpawnOutcome) + Send + 'static,
) {
    launch(
        run(request, services),
        Box::new(done),
        tokio::runtime::Handle::try_current().ok(),
        |work| {
            std::thread::Builder::new()
                .name("arcen-connection-test".to_owned())
                .spawn(work)
                .map(drop)
        },
        || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        },
    );
}

fn launch<F>(
    task: F,
    done: Box<dyn FnOnce(SpawnOutcome) + Send>,
    handle: Option<tokio::runtime::Handle>,
    spawn_thread: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    build_runtime: impl FnOnce() -> std::io::Result<tokio::runtime::Runtime> + Send + 'static,
) where
    F: std::future::Future<Output = DiagnosticReport> + Send + 'static,
{
    let done = std::sync::Mutex::new(Some(done));
    let finish: Finish = Arc::new(move |outcome| {
        let taken = done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(done) = taken {
            done(outcome);
        }
    });
    if let Some(handle) = handle {
        // The inner task's end tells a panic from a report.
        handle.spawn(async move {
            finish(
                tokio::spawn(task).await.map_err(|_| {
                    format!("{COULD_NOT_RUN}: it stopped unexpectedly. Run it again.")
                }),
            );
        });
        return;
    }
    let on_thread = Arc::clone(&finish);
    let work: Box<dyn FnOnce() + Send> = Box::new(move || {
        let outcome = match build_runtime() {
            Ok(runtime) => {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runtime.block_on(task)))
                    .map_err(|_| format!("{COULD_NOT_RUN}: it stopped unexpectedly. Run it again."))
            }
            Err(error) => Err(format!(
                "{COULD_NOT_RUN}: this computer could not start its network runtime ({error}). \
                 Close other programs and run it again."
            )),
        };
        on_thread(outcome);
    });
    if let Err(error) = spawn_thread(work) {
        finish(Err(format!(
            "{COULD_NOT_RUN}: this computer could not start a thread for it ({error}). Close \
             other programs and run it again."
        )));
    }
}

/// The system resolver's answer for `host`.
async fn system_addresses(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    tokio::net::lookup_host((host, port))
        .await
        .map(Iterator::collect)
}

fn report(request: &DiagnoseRequest, observations: &Observations) -> DiagnosticReport {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let report = assess(observations, now, QosTargets::default());
    tracing::info!(
        target: crate::log_target::TRANSPORT,
        endpoint = %request.target.display(),
        codes = %report
            .steps
            .iter()
            .map(|step| step.finding.code())
            .collect::<Vec<_>>()
            .join(","),
        "connection test finished",
    );
    report
}

/// Runs every step against `addresses`, the resolver's answer for the
/// request's host.
#[allow(
    clippy::too_many_lines,
    reason = "one sequential probe of the steps in the order the report lists them"
)]
async fn observe(
    request: &DiagnoseRequest,
    budgets: Budgets,
    addresses: impl std::future::Future<Output = std::io::Result<Vec<SocketAddr>>>,
    outgoing_interface: impl Fn(IpAddr) -> OutgoingInterface,
) -> Observations {
    let target = request.target.clone();
    let expected_identity = match request.pin {
        None => ExpectedIdentity::Unknown,
        Some((pin, origin)) => {
            let expected = ExpectedPin {
                kind: match pin.kind {
                    arcen_transport::tls::PinKind::CertificateSha256 => PinKind::Certificate,
                    arcen_transport::tls::PinKind::SubjectPublicKeyInfoSha256 => PinKind::Spki,
                },
                digest: format_fingerprint(&pin.digest),
            };
            match origin {
                PinOrigin::Remembered => ExpectedIdentity::Remembered(expected),
                PinOrigin::Supplied => ExpectedIdentity::Supplied(expected),
            }
        }
    };
    let mut observations = Observations {
        resolution: ResolutionObservation::NoAddresses,
        attempts: Vec::new(),
        expected_identity,
        certificate: None,
        greeting: None,
        path: PathObservation::default(),
        round_trip: RoundTripObservation::default(),
        target,
    };

    let started = Instant::now();
    let addresses = match timeout(budgets.resolve, addresses).await {
        Err(_) => {
            observations.resolution = ResolutionObservation::TimedOut {
                waited_ms: millis(budgets.resolve),
            };
            return observations;
        }
        Ok(Err(error)) => {
            observations.resolution = ResolutionObservation::Failed {
                detail: error.to_string(),
            };
            return observations;
        }
        Ok(Ok(addresses)) => {
            let mut unique = Vec::new();
            for address in addresses {
                if !unique.contains(&address) {
                    unique.push(address);
                }
            }
            unique
        }
    };
    if addresses.is_empty() {
        return observations;
    }
    observations.resolution = ResolutionObservation::Resolved {
        addresses: addresses.iter().map(SocketAddr::ip).collect(),
        elapsed_ms: millis(started.elapsed()),
    };

    let interface = outgoing_interface(addresses[0].ip());
    observations.path = PathObservation {
        interface_kind: interface.description,
        interface_mtu: interface.mtu,
        quic_mtu: None,
    };

    for address in addresses.into_iter().take(MAX_ADDRESSES) {
        let probe = udp_probe(address).await;
        if probe != UdpProbe::NoError {
            // The network already answered for this address: closed port or
            // no route. A handshake would only wait out its timeout.
            observations.attempts.push(AddressAttempt {
                address,
                outcome: HandshakeOutcome::Failed {
                    detail: String::new(),
                }
                .with_probe(probe),
            });
            continue;
        }
        let dial = dial(address, request, budgets.handshake).await;
        if let Some(capture) = dial.capture {
            observations.certificate = Some(presented(capture));
        }
        let outcome = dial.outcome.with_probe(probe);
        let stop = matches!(
            outcome,
            HandshakeOutcome::Completed { .. } | HandshakeOutcome::PinMismatch
        );
        observations
            .attempts
            .push(AddressAttempt { address, outcome });
        if let Some(mut socket) = dial.socket {
            observations.greeting = Some(read_greeting(&mut socket, budgets.greeting).await);
            if MtuDiscovery::from_env() == MtuDiscovery::On {
                // Discovery probes one size per round trip after the
                // handshake; give the search a moment to finish.
                tokio::time::sleep(MTU_SEARCH_WAIT).await;
            }
            observations.path.quic_mtu = Some(u32::from(
                socket.lanes().connection().stats().path.current_mtu,
            ));
            observations.round_trip = RoundTripObservation {
                smoothed_ms: Some(socket.lanes().connection().rtt().as_secs_f64() * 1_000.0),
            };
            // Leave with no session record (a Pier reads any record there as
            // the answer to its sign-in request), just the QUIC close that
            // tells the Pier this was a connection test, not a failed
            // sign-in.
            socket.lanes().connection().close(
                quinn::VarInt::from_u32(arcen_protocol::lanes::CONNECTION_TEST_CLOSE_CODE),
                arcen_protocol::lanes::CONNECTION_TEST_CLOSE_REASON,
            );
        }
        if stop {
            break;
        }
    }
    observations
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn presented(capture: DiagnosticCapture) -> PresentedCertificate {
    PresentedCertificate {
        certificate_sha256: capture.info.certificate_sha256_display,
        spki_sha256: capture.info.spki_sha256_display,
        not_before_epoch_secs: capture.info.not_before_epoch_secs,
        not_after_epoch_secs: capture.info.not_after_epoch_secs,
        system_trusted: capture.system_trusted,
        leaf_problem: capture.leaf_problem,
    }
}

/// Sends one empty datagram on a connected socket and listens briefly: a
/// closed port answers with ICMP port unreachable, which a connected socket
/// reports as a refusal.
async fn udp_probe(address: SocketAddr) -> UdpProbe {
    let bind = if address.is_ipv4() {
        SocketAddr::from(([0, 0, 0, 0], 0))
    } else {
        SocketAddr::from(([0_u16; 8], 0))
    };
    let Ok(socket) = tokio::net::UdpSocket::bind(bind).await else {
        return UdpProbe::NoError;
    };
    if let Err(error) = socket.connect(address).await {
        return classify_udp_probe_error(&error, address);
    }
    if let Err(error) = socket.send(&[]).await {
        return classify_udp_probe_error(&error, address);
    }
    let mut buffer = [0_u8; 64];
    match timeout(PROBE_WAIT, socket.recv(&mut buffer)).await {
        Ok(Err(error)) => classify_udp_probe_error(&error, address),
        Ok(Ok(_)) | Err(_) => UdpProbe::NoError,
    }
}

pub(crate) struct Dial {
    pub(crate) outcome: HandshakeOutcome,
    pub(crate) capture: Option<DiagnosticCapture>,
    pub(crate) socket: Option<DeckLaneSocket>,
}

pub(crate) async fn dial(address: SocketAddr, request: &DiagnoseRequest, budget: Duration) -> Dial {
    dial_for(
        address,
        request,
        budget,
        arcen_protocol::lanes::LanePurpose::Session,
    )
    .await
}

/// [`dial`] for a connection with `purpose`, stated in the control lane's
/// preface before anything else (ADR 0033, ADR 0036).
pub(crate) async fn dial_for(
    address: SocketAddr,
    request: &DiagnoseRequest,
    budget: Duration,
    purpose: arcen_protocol::lanes::LanePurpose,
) -> Dial {
    let failed = |detail: String| Dial {
        outcome: HandshakeOutcome::Failed { detail },
        capture: None,
        socket: None,
    };
    let (rustls_config, slot) = match diagnostic_quic_rustls_config(
        request.pin.map(|(pin, _)| pin),
        DIRECT_QUIC_ALPN_PROTOCOL,
    ) {
        Ok(config) => config,
        Err(error) => return failed(error.to_string()),
    };
    let crypto = match arcen_transport::quic::client_crypto(rustls_config) {
        Ok(crypto) => crypto,
        Err(error) => return failed(format!("QUIC TLS configuration is unavailable: {error}")),
    };
    let mut client_config = quinn::ClientConfig::new(Arc::new(crypto));
    client_config.transport_config(lane_transport_config_arc(
        &BoundedTransportPolicy::default(),
        arcen_protocol::lanes::LaneEndpoint::Deck,
    ));
    let bind = if address.is_ipv4() {
        SocketAddr::from(([0, 0, 0, 0], 0))
    } else {
        SocketAddr::from(([0_u16; 8], 0))
    };
    let endpoint = match quinn::Endpoint::client(bind) {
        Ok(endpoint) => endpoint,
        Err(error) => return failed(format!("could not open a UDP socket: {error}")),
    };
    let started = Instant::now();
    let result = timeout(
        budget,
        connect_session_lanes(
            DirectQuicDialParams {
                endpoint: endpoint.clone(),
                client_config,
                remote_addr: address,
                server_name: request.target.host.as_str(),
            },
            LaneRuntimeConfig::new(arcen_protocol::lanes::LaneEndpoint::Deck).with_purpose(purpose),
        ),
    )
    .await;
    let capture = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let (outcome, socket) = match result {
        Err(_) => (
            HandshakeOutcome::TimedOut {
                waited_ms: millis(budget),
            },
            None,
        ),
        Ok(Ok((lanes, control))) => (
            HandshakeOutcome::Completed {
                handshake_ms: millis(started.elapsed()),
            },
            Some(DeckLaneSocket::new(
                SessionLaneSocket::new(lanes, control),
                endpoint,
            )),
        ),
        Ok(Err(error)) => (handshake_failure(&error), None),
    };
    Dial {
        outcome,
        capture,
        socket,
    }
}

fn handshake_failure(error: &SessionLaneSetupError) -> HandshakeOutcome {
    let message = error.to_string();
    if is_tofu_pin_mismatch_message(&message) {
        return HandshakeOutcome::PinMismatch;
    }
    match error {
        SessionLaneSetupError::Mismatch(mismatch) => HandshakeOutcome::TransportMismatch {
            detail: mismatch.message(),
        },
        SessionLaneSetupError::Connect(
            QuicTransportError::EstablishmentTimedOut
            | QuicTransportError::Connection(quinn::ConnectionError::TimedOut),
        )
        | SessionLaneSetupError::Timeout => HandshakeOutcome::TimedOut {
            waited_ms: millis(HANDSHAKE_TIMEOUT),
        },
        SessionLaneSetupError::Connect(QuicTransportError::Endpoint(io)) => {
            io_outcome(io, &message)
        }
        _ => HandshakeOutcome::Failed { detail: message },
    }
}

fn io_outcome(error: &std::io::Error, message: &str) -> HandshakeOutcome {
    match error.kind() {
        std::io::ErrorKind::ConnectionRefused => HandshakeOutcome::Refused,
        _ => HandshakeOutcome::Failed {
            detail: message.to_owned(),
        },
    }
}

async fn read_greeting(socket: &mut DeckLaneSocket, budget: Duration) -> GreetingObservation {
    let first = match recv_json(socket, budget).await {
        Ok(first) => first,
        Err(ConnectSmokeError::Timeout) => {
            return GreetingObservation::TimedOut {
                waited_ms: millis(budget),
            };
        }
        Err(ConnectSmokeError::ClosedByHost(reason)) => {
            return GreetingObservation::Closed {
                detail: if reason.is_empty() {
                    "closed without a reason".to_owned()
                } else {
                    reason.trim_start_matches(": ").to_owned()
                },
            };
        }
        Err(other) => {
            return GreetingObservation::Closed {
                detail: other.to_string(),
            };
        }
    };
    match msg_type(&first).unwrap_or("<missing>") {
        AUTH_REQUEST => match serde_json::from_value::<AuthRequest>(first) {
            Ok(request) => GreetingObservation::SignIn {
                resume_supported: request.supports_resume(),
                max_monitors: request
                    .multi_monitor_v1_offer()
                    .map(arcen_protocol::messages::AuthMultiMonitorOfferMsg::max_monitors),
                disclaimer: request.disclaimer.is_some(),
                auth_mode: request.auth_mode,
                auth_methods: request.auth_methods,
            },
            Err(error) => GreetingObservation::Unexpected {
                message_type: format!("auth_request that could not be read ({error})"),
            },
        },
        SERVER_HELLO => match serde_json::from_value::<ServerHelloMsg>(first) {
            Ok(hello) => GreetingObservation::NoSignIn {
                server_name: hello.server_name,
                version: hello.version,
            },
            Err(error) => GreetingObservation::Unexpected {
                message_type: format!("server_hello that could not be read ({error})"),
            },
        },
        other => GreetingObservation::Unexpected {
            message_type: other.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_session::connection_diagnostics::Finding;
    use futures_util::{SinkExt, StreamExt};
    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    /// The production budgets are for real networks. On loopback the steps'
    /// outcome must not depend on how busy the machine is: only a stall of
    /// tens of seconds, a real fault, may change a finding.
    const LOOPBACK: Budgets = Budgets {
        resolve: Duration::from_secs(30),
        handshake: Duration::from_secs(30),
        greeting: Duration::from_secs(30),
    };

    /// Tests `localhost:{port}` (the name the fake Pier's certificate
    /// carries) with the name already resolved to the fake Pier's address:
    /// the system resolver can take longer than [`RESOLVE_TIMEOUT`] on a busy
    /// machine, and resolving is not what these tests are about.
    async fn run_on_loopback(port: u16, pin: Option<(TlsPin, PinOrigin)>) -> DiagnosticReport {
        let request = DiagnoseRequest {
            target: DiagnosticTarget::parse(&format!("localhost:{port}")).unwrap(),
            pin,
        };
        let resolved = std::future::ready(Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]));
        let observations = observe(&request, LOOPBACK, resolved, |_| {
            OutgoingInterface::default()
        })
        .await;
        report(&request, &observations)
    }

    /// A Pier that grants the attachment, sends `greeting` and reports the
    /// first record the Deck sends afterwards (`None` when it only closes)
    /// and how a Pier classes the end.
    #[expect(
        clippy::type_complexity,
        reason = "The fake returns its port, certificate and task reporting the observed record and end"
    )]
    fn fake_pier(
        greeting: &'static str,
    ) -> (
        u16,
        CertificateDer<'static>,
        tokio::task::JoinHandle<
            Option<(
                Option<arcen_protocol::lanes::SessionRecord>,
                arcen_telemetry::lifecycle_fields::PreauthEnd,
            )>,
        >,
    ) {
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
        let crypto = arcen_transport::quic::server_crypto(rustls_config).unwrap();
        let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        server_config.transport_config(lane_transport_config_arc(
            &BoundedTransportPolicy::default(),
            arcen_protocol::lanes::LaneEndpoint::Pier,
        ));
        arcen_transport::quic::apply_direct_server_limits(&mut server_config);
        let endpoint =
            quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let connection = endpoint.accept().await?.await.ok()?;
            let (lanes, control) = arcen_transport::quic::accept_session_lanes(
                connection,
                LaneRuntimeConfig::new(arcen_protocol::lanes::LaneEndpoint::Pier),
                LOOPBACK.handshake,
            )
            .await
            .ok()?;
            let mut socket = SessionLaneSocket::new(lanes, control);
            socket
                .send(arcen_protocol::lanes::SessionRecord::Text(greeting.into()))
                .await
                .ok()?;
            let record = match timeout(LOOPBACK.greeting, socket.next()).await {
                Ok(Some(Ok(record))) => Some(record),
                _ => None,
            };
            // How a Pier would record this departure.
            let end = arcen_transport::quic::preauth_end(
                socket.lanes().connection().close_reason().as_ref(),
            );
            Some((record, end))
        });
        (port, certificate_der, task)
    }

    fn a_report() -> DiagnosticReport {
        let target = DiagnosticTarget::parse("pier.example.internal").unwrap();
        assess(
            &Observations {
                resolution: ResolutionObservation::NoAddresses,
                attempts: Vec::new(),
                expected_identity: ExpectedIdentity::Unknown,
                certificate: None,
                greeting: None,
                path: PathObservation::default(),
                round_trip: RoundTripObservation::default(),
                target,
            },
            1_790_000_000,
            QosTargets::default(),
        )
    }

    fn run_to_outcome(
        handle: Option<tokio::runtime::Handle>,
        spawn_thread: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
        build_runtime: impl FnOnce() -> std::io::Result<tokio::runtime::Runtime> + Send + 'static,
        task: impl std::future::Future<Output = DiagnosticReport> + Send + 'static,
    ) -> Vec<SpawnOutcome> {
        let (sender, receiver) = std::sync::mpsc::channel();
        launch(
            task,
            Box::new(move |outcome| sender.send(outcome).unwrap()),
            handle,
            spawn_thread,
            build_runtime,
        );
        receiver
            .recv_timeout(Duration::from_secs(10))
            .into_iter()
            .collect()
    }

    #[test]
    fn a_test_that_cannot_start_says_so_instead_of_running_forever() {
        // The runtime cannot be built.
        let outcomes = run_to_outcome(
            None,
            |work| {
                work();
                Ok(())
            },
            || Err(std::io::Error::other("no reactor")),
            async { a_report() },
        );
        let [Err(message)] = outcomes.as_slice() else {
            panic!("{outcomes:?}")
        };
        assert!(message.contains("could not run") && message.contains("no reactor"));
        // The thread cannot be started.
        let outcomes = run_to_outcome(
            None,
            |_| Err(std::io::Error::other("out of threads")),
            || unreachable!("no thread, no runtime"),
            async { a_report() },
        );
        let [Err(message)] = outcomes.as_slice() else {
            panic!("{outcomes:?}")
        };
        assert!(message.contains("out of threads") && message.contains("run it again"));
    }

    #[test]
    fn a_test_that_panics_is_reported_not_lost() {
        let outcomes = run_to_outcome(
            None,
            |work| {
                work();
                Ok(())
            },
            || tokio::runtime::Builder::new_current_thread().build(),
            async { panic!("a bug in the test") },
        );
        let [Err(message)] = outcomes.as_slice() else {
            panic!("{outcomes:?}")
        };
        assert!(message.contains("stopped unexpectedly"));
        // On the session's runtime too.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcomes = run_to_outcome(
            Some(runtime.handle().clone()),
            |_| unreachable!("the session runtime is used"),
            || unreachable!("the session runtime is used"),
            async { panic!("a bug in the test") },
        );
        let [Err(message)] = outcomes.as_slice() else {
            panic!("{outcomes:?}")
        };
        assert!(message.contains("stopped unexpectedly"));
    }

    #[test]
    fn a_finished_test_hands_over_its_report_once_on_either_runtime() {
        let outcomes = run_to_outcome(
            None,
            |work| std::thread::Builder::new().spawn(work).map(drop),
            || tokio::runtime::Builder::new_current_thread().build(),
            async { a_report() },
        );
        assert!(matches!(outcomes.as_slice(), [Ok(_)]));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcomes = run_to_outcome(
            Some(runtime.handle().clone()),
            |_| unreachable!("the session runtime is used"),
            || unreachable!("the session runtime is used"),
            async { a_report() },
        );
        assert!(matches!(outcomes.as_slice(), [Ok(_)]));
    }

    #[tokio::test]
    async fn a_reachable_pier_is_tested_up_to_sign_in_and_sent_nothing() {
        let (port, certificate, pier) = fake_pier(
            r#"{"type":"auth_request","auth_methods":["password","resume"],"challenge":"c","salt":"s"}"#,
        );
        let pin = TlsPin::new(
            arcen_transport::tls::PinKind::CertificateSha256,
            crate::runtime::tls::fingerprint_sha256(certificate.as_ref()),
        );
        let report = run_on_loopback(port, Some((pin, PinOrigin::Supplied))).await;
        let findings: Vec<_> = report.steps.iter().map(|step| step.finding).collect();
        assert_eq!(
            &findings[..4],
            &[
                Finding::DnsResolved,
                Finding::UdpHandshakeCompleted,
                Finding::CertSupplied,
                Finding::GreetingSignIn,
            ],
            "{}",
            report.render_text("test")
        );
        assert_ne!(findings[5], Finding::NotRun);
        let (record, end) = pier.await.unwrap().unwrap();
        assert_eq!(
            record, None,
            "the test must never answer the sign-in request"
        );
        assert_eq!(
            end,
            arcen_telemetry::lifecycle_fields::PreauthEnd::ConnectionTest,
            "a Pier records a connection test, not a failed sign-in (#503)"
        );
    }

    #[tokio::test]
    async fn a_changed_identity_stops_at_the_certificate() {
        let (port, _certificate, _pier) = fake_pier(r#"{"type":"auth_request"}"#);
        let report = run_on_loopback(
            port,
            Some((
                TlsPin::new(
                    arcen_transport::tls::PinKind::SubjectPublicKeyInfoSha256,
                    [7; 32],
                ),
                PinOrigin::Remembered,
            )),
        )
        .await;
        assert_eq!(report.steps[1].finding, Finding::UdpHandshakeCompleted);
        assert_eq!(report.steps[2].finding, Finding::CertMismatch);
        assert_eq!(report.steps[3].finding, Finding::NotRun);
        assert_eq!(report.exit_code(), 2);
    }

    #[tokio::test]
    async fn a_first_connection_reads_the_greeting_without_trusting_the_pier() {
        let (port, _certificate, _pier) = fake_pier(r#"{"type":"quality_settings"}"#);
        let report = run_on_loopback(port, None).await;
        assert_eq!(report.steps[2].finding, Finding::CertFirstUse);
        assert_eq!(report.steps[3].finding, Finding::GreetingUnexpected);
    }

    #[tokio::test]
    async fn a_closed_local_port_is_reported_as_refused_not_as_a_timeout() {
        // Bind and drop a UDP socket to find a port nothing listens on.
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let target = DiagnosticTarget::parse(&format!("127.0.0.1:{port}")).unwrap();
        let report = run(
            DiagnoseRequest { target, pin: None },
            Arc::new(crate::services::test_support::UnavailableServices),
        )
        .await;
        assert_eq!(
            report.steps[1].finding,
            Finding::UdpRefused,
            "{}",
            report.render_text("test")
        );
    }
}
