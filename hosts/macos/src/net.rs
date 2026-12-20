// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! QUIC listener for the macOS Pier.
//!
//! This is what makes the host reachable. A Deck dials UDP 18444 over QUIC with
//! TLS 1.3, the connection is pinned to Arcen's own ALPN so plain HTTP/3 and
//! WebSocket clients are rejected at the crypto layer, and the session then
//! speaks the same framed messages every other Pier does.
//!
//! The connection carries one QUIC lane per role (ADR 0014, protocol v5):
//! control, video, audio output, input/cursor, microphone and bulk. The
//! session code itself still speaks WebSocket-framed messages over one local
//! byte stream; [`crate::relay::relay_lanes`] is the only code that touches
//! the lanes, both for a desktop agent behind the service and for a session
//! served in this process.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use tokio::time::Instant as TokioInstant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, Role};

use arcen_protocol::lanes::{LaneEndpoint, SessionClose, SessionRecord};
use arcen_transport::quic::{LaneRuntimeConfig, SessionLaneSetupError, SessionLaneSocket};

/// The only port an Arcen host listens on.
pub const DEFAULT_PORT: u16 = 18444;
const REFUSAL_TIMEOUT: Duration = Duration::from_secs(5);
const ADMISSION_DEADLINE_ENV: &str = "ARCEN_ADMISSION_DEADLINE_MS";
/// Bytes buffered between an in-process session and its lane relay. The
/// relay never waits on a media lane, so this only smooths the copy.
const IN_PROCESS_BUFFER: usize = 256 * 1024;

/// The byte stream a Deck's session travels over.
///
/// Either the local end of this process's own lane relay, when this process
/// terminates TLS, or the local socket the network service relays the
/// session through, when this process is a desktop agent. The framing above
/// it is identical, so the session code cannot tell and does not need to.
#[derive(Debug)]
pub enum PierStream {
    /// The session end of the in-process lane relay; the connection is kept
    /// for path sampling.
    Lanes {
        /// Local byte stream to [`crate::relay::relay_lanes`].
        io: tokio::io::DuplexStream,
        /// The Deck's QUIC connection.
        connection: quinn::Connection,
    },
    /// The Deck's session, relayed by the network service.
    Relayed(tokio::net::UnixStream),
}

impl PierStream {
    /// The transport capability this stream carries. The in-process lane
    /// relay and the network service's relayed socket both carry the Deck's
    /// QUIC session lane; the hello and the offer check state this and
    /// nothing else. A new form must name its own capability here.
    #[must_use]
    pub const fn transport_capability(&self) -> &'static str {
        match self {
            Self::Lanes { .. } | Self::Relayed(_) => arcen_protocol::CAPABILITY_TRANSPORT_QUIC,
        }
    }

    /// Clones the live QUIC connection for in-process sessions. Relayed
    /// agent sessions receive path signal as injected relay control messages
    /// instead.
    #[must_use]
    pub fn path_signal_connection(&self) -> Option<quinn::Connection> {
        match self {
            Self::Lanes { connection, .. } => Some(connection.clone()),
            Self::Relayed(_) => None,
        }
    }
}

impl tokio::io::AsyncRead for PierStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Lanes { io, .. } => std::pin::Pin::new(io).poll_read(context, buffer),
            Self::Relayed(stream) => std::pin::Pin::new(stream).poll_read(context, buffer),
        }
    }
}

impl tokio::io::AsyncWrite for PierStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Lanes { io, .. } => std::pin::Pin::new(io).poll_write(context, buffer),
            Self::Relayed(stream) => std::pin::Pin::new(stream).poll_write(context, buffer),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Lanes { io, .. } => std::pin::Pin::new(io).poll_flush(context),
            Self::Relayed(stream) => std::pin::Pin::new(stream).poll_flush(context),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Lanes { io, .. } => std::pin::Pin::new(io).poll_shutdown(context),
            Self::Relayed(stream) => std::pin::Pin::new(stream).poll_shutdown(context),
        }
    }
}

/// A framed session with one Deck.
pub type PierSocket = WebSocketStream<PierStream>;

/// The largest message a Deck may send.
///
/// A Deck sends authentication, input, control and clipboard chunks; the
/// largest of those is one clipboard chunk and its header. Tungstenite's
/// default is 64 MiB per message, which let an unauthenticated peer make the
/// host buffer that much before a password had been checked. The same bound
/// the Linux Pier applies.
pub(crate) const MAX_INBOUND_MESSAGE: usize =
    arcen_protocol::CLIPBOARD_HEADER_SIZE + arcen_protocol::CHUNK_BYTES;

/// Frames a Deck's stream as a Pier session.
pub async fn framed(stream: PierStream) -> PierSocket {
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
        max_message_size: Some(MAX_INBOUND_MESSAGE),
        max_frame_size: Some(MAX_INBOUND_MESSAGE),
        ..Default::default()
    };
    WebSocketStream::from_raw_socket(stream, Role::Server, Some(config)).await
}

/// Serves an accepted Deck's lanes to a session in this process: starts the
/// lane relay on one end of a local byte stream and frames the other. The
/// lanes are granted after the session's successful sign-in.
pub async fn serve_in_process(deck: SessionLaneSocket) -> PierSocket {
    serve_in_process_with(deck, true).await
}

async fn serve_in_process_with(deck: SessionLaneSocket, sign_in: bool) -> PierSocket {
    let connection = deck.lanes().connection().clone();
    let (session_end, relay_end) = tokio::io::duplex(IN_PROCESS_BUFFER);
    tokio::spawn(async move {
        let relayed = if sign_in {
            crate::relay::relay_lanes(deck, relay_end, 0, None, false, crate::refine::COMPILED)
                .await
        } else {
            crate::relay::relay_lanes_without_sign_in(deck, relay_end, crate::refine::COMPILED)
                .await
        };
        match relayed {
            Ok(stats) => tracing::debug!(target: "arcen::net", ?stats, "lane relay ended"),
            Err(error) => tracing::debug!(target: "arcen::net", %error, "lane relay ended"),
        }
    });
    framed(PierStream::Lanes {
        io: session_end,
        connection,
    })
    .await
}

/// Closes an accepted Deck's control lane with a reason the Deck shows, for
/// a Deck refused before any session served it.
///
/// # Errors
///
/// Returns the send failure or timeout reason.
pub async fn refuse_lanes(deck: &mut SessionLaneSocket, reason: &str) -> Result<(), String> {
    let close = SessionRecord::Close(Some(SessionClose {
        code: u16::from(CloseCode::Policy),
        reason: close_reason_that_fits(reason),
    }));
    tokio::time::timeout(REFUSAL_TIMEOUT, deck.send(close))
        .await
        .map_err(|_| format!("timed out sending refusal: {reason}"))?
        .map_err(|error| format!("send refusal: {error}"))
}

/// One admitted capacity-one Pier session.
pub struct AdmittedPierSession {
    socket: PierSocket,
    peer: SocketAddr,
    runtime: Arc<arcen_session::session_admission::SessionAdmissionRuntime>,
    lease: Option<arcen_session::session_admission::SessionAdmissionLease>,
}

impl std::fmt::Debug for AdmittedPierSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AdmittedPierSession")
            .field("peer", &self.peer)
            .field("lease_held", &self.lease.is_some())
            .finish_non_exhaustive()
    }
}

impl AdmittedPierSession {
    /// Returns the admitted peer address.
    #[must_use]
    pub const fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// Returns the admitted framed socket.
    pub fn socket_mut(&mut self) -> &mut PierSocket {
        &mut self.socket
    }
}

impl Drop for AdmittedPierSession {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            let _ = self.runtime.complete(&lease);
        }
    }
}

/// Result of accepting a connection through the session admission gate.
#[derive(Debug)]
pub enum SessionAdmissionAccept {
    /// This connection owns the host's capacity-one session slot.
    Admitted(Box<AdmittedPierSession>),
    /// This connection was accepted and refused because another session owns it.
    Refused { peer: SocketAddr, reason: String },
}

/// Why the listener could not start or serve.
#[derive(Debug)]
pub enum ServeError {
    /// Certificate material could not be read.
    Material(String),
    /// The TLS configuration was rejected.
    Tls(String),
    /// The UDP socket could not be bound.
    Bind(String),
    /// A connection failed before a session existed.
    Accept(String),
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Material(detail) => write!(formatter, "certificate material: {detail}"),
            Self::Tls(detail) => write!(formatter, "TLS configuration: {detail}"),
            Self::Bind(detail) => write!(formatter, "bind: {detail}"),
            Self::Accept(detail) => write!(formatter, "accept: {detail}"),
        }
    }
}

impl std::error::Error for ServeError {}

/// Builds the QUIC server configuration from PEM material on disk, read and
/// validated by the shared host TLS loader every Pier uses.
///
/// # Errors
///
/// Returns [`ServeError::Material`] when the certificate or key cannot be
/// read or is refused, and [`ServeError::Tls`] when rustls or Quinn refuse the
/// result.
pub fn server_config(
    certificate_path: &Path,
    key_path: &Path,
) -> Result<quinn::ServerConfig, ServeError> {
    served_material(certificate_path, key_path).map(|(config, _)| config)
}

/// Builds the QUIC server configuration over reloadable material, and
/// returns the material too: a reload through it is what the endpoint's
/// next handshake serves.
///
/// # Errors
///
/// As [`server_config`].
pub fn served_material(
    certificate_path: &Path,
    key_path: &Path,
) -> Result<
    (
        quinn::ServerConfig,
        std::sync::Arc<crate::tls_material::TlsLifecycle>,
    ),
    ServeError,
> {
    let lifecycle = crate::tls_material::TlsLifecycle::load(certificate_path, key_path)
        .map_err(|error| ServeError::Material(error.to_string()))?;
    let tls = lifecycle
        .material()
        .server_config()
        .map_err(|error| ServeError::Tls(error.to_string()))?;
    let config = arcen_transport::quic::pier_server_config(tls).map_err(ServeError::Tls)?;
    Ok((config, std::sync::Arc::new(lifecycle)))
}

/// How long a peer has to establish TLS, open its stream, and send a preface.
///
/// Generous, because a slow or distant link is not a fault and refusing a
/// legitimate Deck is worse than waiting for it. Bounded, because every
/// pre-session stage has the same denial shape: traffic can keep one adjacent
/// wait alive forever, holding a pre-sign-in place (the service) or the
/// accept loop itself ([`Listener::accept`], which admits one at a time).
const ADMISSION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

/// The admission budget [`Listener::admit`] is given: [`ADMISSION_DEADLINE`],
/// or the test override in milliseconds.
#[must_use]
pub fn admission_deadline() -> Duration {
    std::env::var(ADMISSION_DEADLINE_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(ADMISSION_DEADLINE, Duration::from_millis)
}

/// A bound listener.
pub struct Listener {
    endpoint: quinn::Endpoint,
}

impl std::fmt::Debug for Listener {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Listener")
            .field("local_addr", &self.endpoint.local_addr().ok())
            .finish_non_exhaustive()
    }
}

impl Listener {
    /// Binds the QUIC endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`ServeError::Bind`] when the address is unavailable.
    pub fn bind(address: SocketAddr, config: quinn::ServerConfig) -> Result<Self, ServeError> {
        let endpoint = quinn::Endpoint::server(config, address)
            .map_err(|error| ServeError::Bind(format!("{address}: {error}")))?;
        Ok(Self { endpoint })
    }

    /// Returns the address actually bound, which matters when port 0 was asked
    /// for.
    ///
    /// # Errors
    ///
    /// Returns [`ServeError::Bind`] when the socket cannot report its address.
    pub fn local_addr(&self) -> Result<SocketAddr, ServeError> {
        self.endpoint
            .local_addr()
            .map_err(|error| ServeError::Bind(format!("local address: {error}")))
    }

    /// Waits for one Deck and returns its framed session.
    ///
    /// A peer that fails its handshake — wrong ALPN, an untrusted client, a
    /// half-open connection — is discarded and the next one is awaited. Only
    /// the endpoint itself closing ends this loop. Returning a per-peer error
    /// would let anyone who can reach the port take the host offline by
    /// connecting once with the wrong ALPN, which is not a defensible way for
    /// a remote-access host to behave.
    ///
    /// # Errors
    ///
    /// Returns [`ServeError::Accept`] only when the endpoint is closed.
    pub async fn accept(&self) -> Result<(PierSocket, SocketAddr), ServeError> {
        let (deck, peer) = self.accept_raw().await?;
        Ok((serve_in_process(deck).await, peer))
    }

    /// [`Self::accept`] for a session that greets the Deck without asking
    /// for a password: its lanes are granted at its `server_hello`
    /// ([`crate::relay::relay_lanes_without_sign_in`]). Never a product
    /// path; for harnesses, such as the end-to-end tests, that stream
    /// without PAM.
    ///
    /// # Errors
    ///
    /// Returns [`ServeError::Accept`] only when the endpoint is closed.
    pub async fn accept_without_sign_in(&self) -> Result<(PierSocket, SocketAddr), ServeError> {
        let (deck, peer) = self.accept_raw().await?;
        Ok((serve_in_process_with(deck, false).await, peer))
    }

    /// Waits for one Deck and returns its lanes (the control lane as the
    /// session socket), for a service that relays the session to an agent.
    /// A Deck that speaks the pre-lane single stream is closed with the
    /// shared "update the Deck and the Pier" mismatch and skipped.
    ///
    /// # Errors
    ///
    /// Returns [`ServeError::Accept`] only when the endpoint is closed.
    pub async fn accept_raw(&self) -> Result<(SessionLaneSocket, SocketAddr), ServeError> {
        self.accept_with_admission_budget(admission_deadline())
            .await
    }

    async fn accept_with_admission_budget(
        &self,
        admission_budget: Duration,
    ) -> Result<(SessionLaneSocket, SocketAddr), ServeError> {
        loop {
            let incoming = self.next_incoming().await?;
            if let Some(admitted) = Self::admit(incoming, admission_budget).await {
                return Ok(admitted);
            }
        }
    }

    /// Waits for the next connection attempt, before any handshake, for a
    /// service that admits several at once (see [`Listener::admit`]).
    ///
    /// # Errors
    ///
    /// Returns [`ServeError::Accept`] only when the endpoint is closed.
    pub async fn next_incoming(&self) -> Result<quinn::Incoming, ServeError> {
        self.endpoint
            .accept()
            .await
            .ok_or_else(|| ServeError::Accept("endpoint closed".to_owned()))
    }

    /// Completes one connection attempt's admission within
    /// `admission_budget`: the QUIC and TLS handshake, then the Deck's
    /// control lane and preface. A peer that fails any stage is logged and
    /// closed, and `None` is returned.
    pub async fn admit(
        incoming: quinn::Incoming,
        admission_budget: Duration,
    ) -> Option<(SessionLaneSocket, SocketAddr)> {
        let peer = incoming.remote_address();
        let connecting = match incoming.accept() {
            Ok(connecting) => connecting,
            Err(error) => {
                // The ClientHello is read here, so a Deck without the
                // post-quantum key exchange fails at this point.
                arcen_transport::quic::note_handshake_failure(&error, "Deck");
                tracing::debug!(target: "arcen::net", %peer, %error, "refused a connection");
                return None;
            }
        };
        let deadline = TokioInstant::now() + admission_budget;
        let connection = match connecting.into_0rtt() {
            Ok((connection, _accepted)) => connection,
            Err(connecting) => match tokio::time::timeout_at(
                deadline,
                arcen_transport::quic::complete_handshake(connecting, "Deck"),
            )
            .await
            {
                Ok(Ok(connection)) => connection,
                Ok(Err(error)) => {
                    tracing::debug!(target: "arcen::net", %peer, %error, "refused a connection");
                    return None;
                }
                Err(_) => {
                    tracing::debug!(
                        target: "arcen::net",
                        %peer,
                        timeout_secs = admission_budget.as_secs(),
                        "connection did not complete admission before its deadline"
                    );
                    return None;
                }
            },
        };
        let peer = connection.remote_address();
        if let Err(error) = wait_for_tls(&connection, deadline).await {
            connection.close(
                0_u32.into(),
                arcen_transport::quic::ADMISSION_DEADLINE_CLOSE_REASON,
            );
            tracing::debug!(
                target: "arcen::net",
                %peer,
                %error,
                "connection did not complete TLS admission"
            );
            return None;
        }
        let remaining = deadline.saturating_duration_since(TokioInstant::now());
        let opened = arcen_transport::quic::accept_session_lanes(
            connection,
            LaneRuntimeConfig::new(LaneEndpoint::Pier),
            remaining,
        )
        .await;
        match opened {
            Ok((lanes, control)) => Some((SessionLaneSocket::new(lanes, control), peer)),
            Err(SessionLaneSetupError::Timeout) => {
                // The shared setup closed the connection with
                // `ADMISSION_DEADLINE_CLOSE_REASON`.
                tracing::debug!(
                    target: "arcen::net",
                    %peer,
                    timeout_secs = admission_budget.as_secs(),
                    "connection opened no control lane before its admission deadline"
                );
                None
            }
            Err(SessionLaneSetupError::Mismatch(mismatch)) => {
                // The lane runtime told the Deck why before closing.
                tracing::warn!(
                    target: "arcen::net",
                    %peer,
                    reason = %mismatch,
                    "refused a Deck running an incompatible Arcen release"
                );
                None
            }
            Err(error) => {
                tracing::info!(
                    target: "arcen::net",
                    %peer,
                    %error,
                    "connection opened no usable control lane"
                );
                None
            }
        }
    }

    /// Accepts one Deck and either admits it or tells it why the host is busy.
    ///
    /// # Errors
    ///
    /// Returns [`ServeError::Accept`] only when the endpoint is closed.
    pub async fn accept_with_session_admission(
        &self,
        runtime: &Arc<arcen_session::session_admission::SessionAdmissionRuntime>,
    ) -> Result<SessionAdmissionAccept, ServeError> {
        let (mut socket, peer) = self.accept().await?;
        match runtime.admit_new() {
            Ok(lease) => Ok(SessionAdmissionAccept::Admitted(Box::new(
                AdmittedPierSession {
                    socket,
                    peer,
                    runtime: Arc::clone(runtime),
                    lease: Some(lease),
                },
            ))),
            Err(error) => {
                let reason = error.to_string();
                let _ = refuse_with_reason(&mut socket, &reason).await;
                Ok(SessionAdmissionAccept::Refused { peer, reason })
            }
        }
    }

    /// Stops accepting and lets in-flight connections drain.
    pub fn close(&self) {
        self.endpoint.close(0_u32.into(), b"pier shutting down");
    }
}

/// Sends a close frame that names why this accepted Deck cannot proceed.
///
/// # Errors
///
/// Returns the send failure or timeout reason.
pub async fn refuse_with_reason(socket: &mut PierSocket, reason: &str) -> Result<(), String> {
    let frame = Message::Close(Some(CloseFrame {
        code: CloseCode::Policy,
        reason: close_reason_that_fits(reason).into(),
    }));
    tokio::time::timeout(REFUSAL_TIMEOUT, socket.send(frame))
        .await
        .map_err(|_| format!("timed out sending refusal: {reason}"))?
        .map_err(|error| format!("send refusal: {error}"))
}

/// Longest close reason a WebSocket peer accepts.
///
/// A control frame carries at most 125 bytes, two of which are the close
/// code. The Deck's WebSocket stack rejects a longer frame as a protocol
/// error, so an over-long reason would replace the explanation with a
/// different failure.
const MAX_CLOSE_REASON_BYTES: usize = 123;

/// Shortens `reason` to fit a close frame, on a character boundary.
fn close_reason_that_fits(reason: &str) -> String {
    if reason.len() <= MAX_CLOSE_REASON_BYTES {
        return reason.to_owned();
    }
    const ELLIPSIS: &str = "\u{2026}";
    let mut end = MAX_CLOSE_REASON_BYTES - ELLIPSIS.len();
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ELLIPSIS}", &reason[..end])
}

/// Sends one control message.
///
/// # Errors
///
/// Returns the framing error when the peer has gone.
pub async fn send_json(socket: &mut PierSocket, json: String) -> Result<(), String> {
    socket
        .send(Message::Text(json))
        .await
        .map_err(|error| format!("send: {error}"))
}

/// Receives one control message, ignoring keepalives.
///
/// Returns `None` when the peer closed the session.
///
/// # Errors
///
/// Returns the framing error when the stream fails.
pub async fn receive_json(socket: &mut PierSocket) -> Result<Option<String>, String> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => return Ok(Some(text)),
            // Ping/Pong, binary and raw frames are transport noise here, not
            // session messages, so none of them reach the caller.
            Some(Ok(
                Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_),
            )) => {}
            Some(Ok(Message::Close(_))) | None => return Ok(None),
            Some(Err(error)) => return Err(format!("receive: {error}")),
        }
    }
}

async fn wait_for_tls(
    connection: &quinn::Connection,
    deadline: TokioInstant,
) -> Result<(), String> {
    loop {
        if connection.handshake_data().is_some() {
            arcen_transport::quic::note_handshake_complete(connection, "Deck");
            return Ok(());
        }
        if let Some(reason) = connection.close_reason() {
            // `into_0rtt` always succeeds on a server, so a Deck without the
            // post-quantum key exchange is only seen failing here.
            arcen_transport::quic::note_handshake_failure(&reason, "Deck");
            return Err(reason.to_string());
        }
        if TokioInstant::now() >= deadline {
            return Err("timed out before the admission deadline".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_close_reason_always_fits_a_control_frame() {
        assert_eq!(close_reason_that_fits("busy"), "busy");
        let long = "å".repeat(200);
        let fitted = close_reason_that_fits(&long);
        assert!(fitted.len() <= MAX_CLOSE_REASON_BYTES, "{}", fitted.len());
        assert!(fitted.ends_with('\u{2026}'));
        assert!(long.starts_with(fitted.trim_end_matches('\u{2026}')));
    }

    #[test]
    fn missing_material_is_reported_rather_than_panicking() {
        let error = server_config(
            Path::new("/nonexistent/host.crt"),
            Path::new("/nonexistent/host.key"),
        )
        .expect_err("missing material must fail");
        assert!(matches!(error, ServeError::Material(_)));
    }

    #[test]
    fn an_empty_certificate_file_is_refused() {
        let dir = std::env::current_dir()
            .expect("current dir")
            .join("target")
            .join("arcen-net-tests")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let cert = dir.join("host.crt");
        let key = dir.join("host.key");
        std::fs::write(&cert, b"").expect("write");
        std::fs::write(&key, b"").expect("write");

        let error = server_config(&cert, &key).expect_err("empty material must fail");
        assert!(matches!(error, ServeError::Material(_)));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn admission_deadline_covers_tls_and_preface_before_accepting_next_peer() {
        let dir = std::env::current_dir()
            .expect("current dir")
            .join("target")
            .join("arcen-net-admission-tests")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test dir");
        let cert = dir.join("host.crt");
        let key = dir.join("host.key");
        let key_pair = rcgen::KeyPair::generate().expect("key");
        let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
            .expect("params")
            .self_signed(&key_pair)
            .expect("cert");
        std::fs::write(&cert, certificate.pem()).expect("write cert");
        std::fs::write(&key, key_pair.serialize_pem()).expect("write key");
        std::fs::set_permissions(
            &key,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
        )
        .expect("key mode");

        let listener = Listener::bind(
            "127.0.0.1:0".parse().expect("addr"),
            server_config(&cert, &key).expect("config"),
        )
        .expect("listener");
        let server_addr = listener.local_addr().expect("local addr");
        let server_cert = rustls_pemfile::certs(&mut certificate.pem().as_bytes())
            .next()
            .expect("one cert")
            .expect("parse cert");
        let client_config = client_config_for_test(server_cert);
        let stalled = quinn::Endpoint::client("127.0.0.1:0".parse().expect("client addr"))
            .expect("client endpoint");
        let healthy = quinn::Endpoint::client("127.0.0.1:0".parse().expect("client addr"))
            .expect("client endpoint");

        let accept = tokio::spawn(async move {
            listener
                .accept_with_admission_budget(Duration::from_millis(40))
                .await
        });
        let stalled_connection = stalled
            .connect_with(client_config.clone(), server_addr, "localhost")
            .expect("connect stalled")
            .await
            .expect("stalled handshake");
        tokio::time::sleep(Duration::from_millis(80)).await;
        let (deck, _control) = arcen_transport::quic::connect_session_lanes(
            arcen_transport::quic::DirectQuicDialParams {
                endpoint: healthy,
                client_config,
                remote_addr: server_addr,
                server_name: "localhost",
            },
            LaneRuntimeConfig::new(LaneEndpoint::Deck),
        )
        .await
        .expect("healthy peer accepted after stalled peer expired");

        let accepted = tokio::time::timeout(Duration::from_secs(1), accept)
            .await
            .expect("accept loop must keep serving after an admission timeout")
            .expect("accept task")
            .expect("accept result");
        drop(accepted);
        deck.connection().close(0_u32.into(), b"test complete");
        stalled_connection.close(0_u32.into(), b"test complete");
        stalled.close(0_u32.into(), b"test complete");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_deck_without_the_post_quantum_key_exchange_is_named_at_admission() {
        let dir = std::env::current_dir()
            .expect("current dir")
            .join("target")
            .join("arcen-net-pq-tests")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test dir");
        let cert = dir.join("host.crt");
        let key = dir.join("host.key");
        let key_pair = rcgen::KeyPair::generate().expect("key");
        let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
            .expect("params")
            .self_signed(&key_pair)
            .expect("cert");
        std::fs::write(&cert, certificate.pem()).expect("write cert");
        std::fs::write(&key, key_pair.serialize_pem()).expect("write key");
        std::fs::set_permissions(
            &key,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
        )
        .expect("key mode");
        let listener = Listener::bind(
            "127.0.0.1:0".parse().expect("addr"),
            server_config(&cert, &key).expect("config"),
        )
        .expect("listener");
        let server_addr = listener.local_addr().expect("local addr");
        let server_cert = rustls_pemfile::certs(&mut certificate.pem().as_bytes())
            .next()
            .expect("one cert")
            .expect("parse cert");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(server_cert).expect("add root");
        // A 0.24-style Deck: classical X25519 only.
        let classical = arcen_transport::tls::classical_only_client_config(
            roots,
            arcen_transport::quic::DIRECT_QUIC_ALPN_PROTOCOL,
        )
        .expect("classical client config");
        let client_config = quinn::ClientConfig::new(std::sync::Arc::new(
            arcen_transport::quic::client_crypto(classical).expect("client crypto"),
        ));
        let client = quinn::Endpoint::client("127.0.0.1:0".parse().expect("client addr"))
            .expect("client endpoint");
        let dialling = tokio::spawn(async move {
            client
                .connect_with(client_config, server_addr, "localhost")
                .expect("connect")
                .await
        });

        let incoming = listener.next_incoming().await.expect("incoming");
        let refusal = incoming
            .accept()
            .expect_err("a classical-only Deck must not pass TLS admission");
        assert!(
            arcen_transport::quic::note_handshake_failure(&refusal, "Deck"),
            "{refusal:?}"
        );
        assert!(dialling.await.expect("dial task").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn client_config_for_test(
        server_cert: rustls::pki_types::CertificateDer<'static>,
    ) -> quinn::ClientConfig {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(server_cert).expect("add root");
        let mut rustls =
            rustls::ClientConfig::builder_with_provider(arcen_transport::tls::crypto_provider())
                .with_safe_default_protocol_versions()
                .expect("versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
        rustls.alpn_protocols = vec![arcen_transport::quic::DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
        let crypto = arcen_transport::quic::client_crypto(rustls).expect("quic client config");
        let mut config = quinn::ClientConfig::new(std::sync::Arc::new(crypto));
        config.transport_config(arcen_transport::quic::lane_transport_config_arc(
            &arcen_transport::BoundedTransportPolicy::default(),
            LaneEndpoint::Deck,
        ));
        config
    }

    #[test]
    fn the_default_port_is_the_only_one_arcen_uses() {
        assert_eq!(DEFAULT_PORT, 18444);
    }
}
