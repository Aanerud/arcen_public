// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pairing on the first sign-in through a broker, end to end (ADR 0036): a
//! fake broker, a forwarder that routes QUIC connections by their TLS server
//! name without opening them, and a Pier stack that uses the shared book. The
//! Deck is the real one: its broker sign-in, its machine draft and its
//! session. Nothing here is a broker product.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arcen_protocol::broker::{
    BrokerMachine, BrokerMachineStatus, BrokerMachinesMsg, broker_server_hello,
};
use arcen_protocol::lanes::{LaneEndpoint, SessionRecord};
use arcen_protocol::messages::{AUTH_RESPONSE, CursorMode, SERVER_HELLO, TabletModeMsg};
use arcen_session::paired_status::{PairedPeerBook, PairedPeerStore, ViaBrokerNote, epoch_secs};
use arcen_session::session_admission::SessionAdmissionRuntime;
use arcen_transport::BoundedTransportPolicy;
use arcen_transport::initial_sni::{InitialPeek, InitialSniReader};
use arcen_transport::quic::{
    DIRECT_QUIC_ALPN_PROTOCOL, LaneRuntimeConfig, SessionLaneSocket, accept_session_lanes,
    grant_attachment, lane_transport_config_arc,
};
use arcen_transport::tls::{PinKind, TlsPin};
use futures_util::{SinkExt, StreamExt};
use rcgen::{CertificateParams, KeyPair};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::UdpSocket;

use crate::config::{ConnectionKind, SavedConnectionSummary};
use crate::connection_draft::ConnectionDraft;
use crate::runtime::broker::BrokerController;
use crate::runtime::paired_status::{PairError, StatusReading, prove_as_broker, query_status};
use crate::runtime::session::{ConnectOptions, StreamProfile, connect_smoke};
use crate::runtime::tls::{TlsTrustConfig, fingerprint_sha256};

const MACHINE: &str = "pier-a.example.internal";
const PROMPT: &str = r#"{"type":"auth_request","auth_methods":["pam"],"challenge":"c","salt":"s"}"#;

#[derive(Default)]
pub(super) struct Memory(Mutex<Option<String>>);

impl PairedPeerStore for Memory {
    fn read(&self) -> std::io::Result<Option<String>> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn write(&self, text: &str) -> std::io::Result<()> {
        *self.0.lock().unwrap() = Some(text.to_owned());
        Ok(())
    }
}

/// A certificate and its key, as a Pier or a broker holds them.
pub(super) struct Identity {
    pub(super) der: Vec<u8>,
    pub(super) pkcs8: Vec<u8>,
}

impl Identity {
    pub(super) fn new() -> Self {
        let key_pair = KeyPair::generate().unwrap();
        let certificate = CertificateParams::new(vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            MACHINE.to_owned(),
        ])
        .unwrap()
        .self_signed(&key_pair)
        .unwrap();
        Self {
            der: certificate.der().to_vec(),
            pkcs8: key_pair.serialize_der(),
        }
    }

    fn sha256(&self) -> [u8; 32] {
        fingerprint_sha256(&self.der)
    }

    pub(super) fn fingerprint(&self) -> String {
        arcen_protocol::broker_pairing::to_hex(&self.sha256())
    }

    pub(super) fn pin(&self) -> TlsPin {
        TlsPin::new(PinKind::CertificateSha256, self.sha256())
    }

    fn signing_key(&self) -> Arc<dyn rustls::sign::SigningKey> {
        arcen_transport::tls::crypto_provider()
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                self.pkcs8.clone(),
            )))
            .unwrap()
    }

    pub(super) fn endpoint(&self) -> quinn::Endpoint {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.pkcs8.clone()));
        let mut config = arcen_transport::tls::server_config_builder()
            .expect("tls13 builder")
            .with_no_client_auth()
            .with_single_cert(vec![self.der.clone().into()], key)
            .unwrap();
        config.alpn_protocols = vec![DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
        let crypto = arcen_transport::quic::server_crypto(config).unwrap();
        let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        server.transport_config(lane_transport_config_arc(
            &BoundedTransportPolicy::default(),
            LaneEndpoint::Pier,
        ));
        arcen_transport::quic::apply_direct_server_limits(&mut server);
        quinn::Endpoint::server(server, "127.0.0.1:0".parse().unwrap()).unwrap()
    }
}

async fn lanes_of(incoming: quinn::Incoming) -> Option<(SessionLaneSocket, SocketAddr)> {
    let connection = incoming.await.ok()?;
    let remote = connection.remote_address();
    let (lanes, control) = accept_session_lanes(
        connection,
        LaneRuntimeConfig::new(LaneEndpoint::Pier),
        Duration::from_secs(5),
    )
    .await
    .ok()?;
    let grant = grant_attachment(
        &lanes,
        std::num::NonZeroU64::new(1).unwrap(),
        arcen_protocol::lanes::LaneRoleSet::all(),
    )
    .ok()?;
    let mut socket = SessionLaneSocket::new(lanes, control);
    socket
        .send(SessionRecord::Text(serde_json::to_string(&grant).ok()?))
        .await
        .ok()?;
    Some((socket, remote))
}

fn text(record: Option<Result<SessionRecord, impl Sized>>) -> Option<String> {
    match record {
        Some(Ok(SessionRecord::Text(text))) => Some(text),
        _ => None,
    }
}

/// A Pier stack: the lanes, the prompt, the shared book and gate, and the
/// shared decisions for a status question, a broker's proof and a session.
struct Pier {
    identity: Identity,
    port: u16,
    book: Arc<PairedPeerBook<Memory>>,
    /// The type of every record a session sent after its sign-in.
    session_records: Arc<Mutex<Vec<String>>>,
    /// What each connection stated it was for in its opening preface.
    purposes: Arc<Mutex<Vec<arcen_protocol::lanes::LanePurpose>>>,
}

impl Pier {
    fn start() -> Self {
        let identity = Identity::new();
        let endpoint = identity.endpoint();
        let port = endpoint.local_addr().unwrap().port();
        let book = Arc::new(PairedPeerBook::new(
            Memory::default(),
            arcen_transport::key_proof::spki_identity(&identity.der).unwrap(),
        ));
        let runtime = SessionAdmissionRuntime::new();
        let session_records = Arc::new(Mutex::new(Vec::new()));
        let purposes = Arc::new(Mutex::new(Vec::new()));
        let (task_book, task_records, task_purposes) = (
            Arc::clone(&book),
            Arc::clone(&session_records),
            Arc::clone(&purposes),
        );
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let (book, runtime, records, purposes) = (
                    Arc::clone(&task_book),
                    Arc::clone(&runtime),
                    Arc::clone(&task_records),
                    Arc::clone(&task_purposes),
                );
                tokio::spawn(async move {
                    let (mut socket, remote) = lanes_of(incoming).await?;
                    purposes
                        .lock()
                        .unwrap()
                        .push(socket.lanes().peer_purpose().unwrap_or_default());
                    socket.send(SessionRecord::Text(PROMPT.into())).await.ok()?;
                    let first = text(socket.next().await)?;
                    let now = epoch_secs();
                    match arcen_protocol::lanes::session_text_type(&first).as_deref() {
                        Some(arcen_protocol::paired_status::STATUS_QUERY) => {
                            let answer = book.answer(&first, now, || runtime.observe_use());
                            if let Some(reply) = answer.reply_text() {
                                socket.send(SessionRecord::Text(reply)).await.ok()?;
                            }
                        }
                        Some(arcen_protocol::broker_pairing::BROKER_PAIR_BEGIN) => {
                            let challenge = book.begin_broker_pairing(&first, remote.ip(), now)?;
                            socket
                                .send(SessionRecord::Text(challenge.text()))
                                .await
                                .ok()?;
                            let proof = text(socket.next().await)?;
                            let reply =
                                book.finish_broker_pairing(&challenge, &proof, epoch_secs())?;
                            socket
                                .send(SessionRecord::Text(String::clone(&reply)))
                                .await
                                .ok()?;
                        }
                        Some(AUTH_RESPONSE) => {
                            let note = ViaBrokerNote::new(Arc::clone(&book), remote.ip());
                            let result = serde_json::json!({
                                "type": "auth_result", "success": true, "message": "Authenticated",
                            });
                            socket
                                .send(SessionRecord::Text(result.to_string()))
                                .await
                                .ok()?;
                            let hello = serde_json::json!({
                                "type": SERVER_HELLO,
                                "server_name": "Desk A",
                                "input_protocol_version":
                                    arcen_protocol::messages::INPUT_PROTOCOL_VERSION,
                                "version": "3.0.0",
                                "codec": "h264",
                                "negotiated_transport": arcen_protocol::CAPABILITY_TRANSPORT_QUIC,
                            });
                            socket
                                .send(SessionRecord::Text(hello.to_string()))
                                .await
                                .ok()?;
                            while let Some(Ok(SessionRecord::Text(message))) = socket.next().await {
                                let kind = arcen_protocol::lanes::session_text_type(&message)
                                    .map(std::borrow::Cow::into_owned)
                                    .unwrap_or_default();
                                records.lock().unwrap().push(kind);
                                // The Pier's own wiring, as every Pier has it.
                                let _ = note.offer(&message);
                            }
                        }
                        _ => {}
                    }
                    Some(())
                });
            }
        });
        Self {
            identity,
            port,
            book,
            session_records,
            purposes,
        }
    }

    fn pending(&self) -> usize {
        self.book.list_brokers(epoch_secs()).unwrap().pending.len()
    }
}

/// The broker's own endpoint: its hello, a sign-in, the machine list.
fn serve_broker(identity: &Identity) -> SocketAddr {
    let endpoint = identity.endpoint();
    let address = endpoint.local_addr().unwrap();
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            tokio::spawn(async move {
                let (mut socket, _) = lanes_of(incoming).await?;
                let hello = serde_json::to_string(&broker_server_hello("Broker")).ok()?;
                socket.send(SessionRecord::Text(hello)).await.ok()?;
                let sign_in = text(socket.next().await)?;
                let sign_in: arcen_protocol::broker::BrokerSignInMsg =
                    serde_json::from_str(&sign_in).ok()?;
                assert_eq!(sign_in.username, "alice");
                let list = BrokerMachinesMsg::new(vec![BrokerMachine {
                    id: "a".to_owned(),
                    name: "Desk A".to_owned(),
                    server_name: MACHINE.to_owned(),
                    status: BrokerMachineStatus::Ready,
                }])
                .ok()?;
                socket
                    .send(SessionRecord::Text(serde_json::to_string(&list).ok()?))
                    .await
                    .ok()?;
                while socket.next().await.is_some() {}
                Some(())
            });
        }
    });
    address
}

/// Routes each client's QUIC connection by the TLS server name in its first
/// flight and relays every datagram after it, never opening the handshake:
/// the machine's name goes to the machine, anything else to the broker.
async fn forward_by_name(machine: SocketAddr, broker: SocketAddr) -> SocketAddr {
    struct Flow {
        upstream: Option<Arc<UdpSocket>>,
        reader: InitialSniReader,
        held: Vec<Vec<u8>>,
    }
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let address = front.local_addr().unwrap();
    tokio::spawn(async move {
        let mut flows: HashMap<SocketAddr, Flow> = HashMap::new();
        let mut buffer = vec![0u8; 4096];
        while let Ok((length, client)) = front.recv_from(&mut buffer).await {
            let datagram = buffer[..length].to_vec();
            let flow = flows.entry(client).or_insert_with(|| Flow {
                upstream: None,
                reader: InitialSniReader::default(),
                held: Vec::new(),
            });
            if let Some(upstream) = &flow.upstream {
                let _ = upstream.send(&datagram).await;
                continue;
            }
            flow.held.push(datagram.clone());
            let backend = match flow.reader.push(&datagram) {
                InitialPeek::More => continue,
                InitialPeek::Name(Some(name)) if name == MACHINE => machine,
                InitialPeek::Name(_) | InitialPeek::Unreadable => broker,
            };
            let upstream = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            upstream.connect(backend).await.unwrap();
            for held in flow.held.drain(..) {
                let _ = upstream.send(&held).await;
            }
            flow.upstream = Some(Arc::clone(&upstream));
            let front = Arc::clone(&front);
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 4096];
                while let Ok(length) = upstream.recv(&mut buffer).await {
                    let _ = front.send_to(&buffer[..length], client).await;
                }
            });
        }
    });
    address
}

fn options(host: &str, port: u16, tls: TlsTrustConfig) -> ConnectOptions {
    ConnectOptions {
        display_refresh: None,
        services: crate::runtime::test_services(),
        host: host.to_owned(),
        port,
        use_tls: true,
        username: "alice".to_owned(),
        password: "right".to_owned(),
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
        telemetry: Arc::new(crate::client_telemetry::ClientTelemetry::default()),
        exact_still_image: false,
        keep_desk_private: true,
        canvas: crate::canvas::CanvasRequest::Unavailable,
        account_switch: crate::account_switch::AccountSwitchMode::Off,
        usb_forward: crate::hid_devices::ForwardChoice::nothing(),
        broker_route: None,
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{what} did not happen in time");
}

/// The Deck's first sign-in through the broker: a machine draft from the
/// broker's list, then a session on it.
async fn sign_in_through(
    controller: &mut BrokerController,
    broker_port: u16,
    pier: &Pier,
    forwarder: SocketAddr,
    broker_pin: [u8; 32],
) {
    let mut draft = ConnectionDraft::new(ConnectionKind::Broker);
    draft.saved_connection_id = Some("office".to_owned());
    controller.sign_in(
        &draft,
        &options(
            "127.0.0.1",
            broker_port,
            TlsTrustConfig::pinned_certificate(broker_pin),
        ),
        "alice",
        "secret",
    );
    until("the machine list", || {
        let _ = controller.poll();
        controller.sessions().listing("office").is_some()
    })
    .await;
    let saved = SavedConnectionSummary {
        id: "office".to_owned(),
        kind: ConnectionKind::Broker,
        name: "Office".to_owned(),
        host: "127.0.0.1".to_owned(),
        port: forwarder.port(),
        use_tls: true,
        transport: crate::config::SavedTransport::Quic,
        identity_security_mode: None,
        settings: crate::config::SavedConnectionSettings::default(),
        unknown: serde_json::Map::new(),
    };
    let draft = controller.sessions().machine_draft(&saved, "a").unwrap();
    let mut open = options(
        &draft.host,
        draft.port,
        TlsTrustConfig::pinned_certificate(pier.identity.sha256()),
    );
    open.broker_route = draft.via.as_deref().cloned();
    connect_smoke(open).await.expect("the sign-in goes through");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn the_first_sign_in_through_a_broker_pairs_it_both_ways() {
    let pier = Pier::start();
    let (broker, rogue) = (Identity::new(), Identity::new());
    let broker_addr = serve_broker(&broker);
    let machine_addr: SocketAddr = ([127, 0, 0, 1], pier.port).into();
    let forwarder = forward_by_name(machine_addr, broker_addr).await;
    let mut controller = BrokerController::new();

    // The sign-in reaches the Pier through the forwarder, and the Deck names
    // the broker: pending, and nothing is trusted yet.
    sign_in_through(
        &mut controller,
        forwarder.port(),
        &pier,
        forwarder,
        broker.sha256(),
    )
    .await;
    until("the pending broker", || pier.pending() == 1).await;
    assert_eq!(
        pier.session_records.lock().unwrap().clone(),
        ["client_hello", "quality_settings", "via_broker"]
    );
    assert_eq!(
        pier.purposes.lock().unwrap().clone(),
        [arcen_protocol::lanes::LanePurpose::Session]
    );
    let listing = pier.book.list_brokers(epoch_secs()).unwrap();
    assert!(listing.paired.is_none());
    assert_eq!(listing.pending[0].fingerprint, broker.fingerprint());
    assert!(pier.book.list(epoch_secs()).unwrap().is_empty());

    // A broker that signs with another key is refused and learns nothing.
    let wrong = prove_as_broker(
        "localhost",
        pier.port,
        pier.identity.pin(),
        &broker.der,
        rogue.signing_key().as_ref(),
    )
    .await;
    assert_eq!(wrong, Err(PairError::Unreachable));
    assert!(
        pier.book
            .list_brokers(epoch_secs())
            .unwrap()
            .paired
            .is_none()
    );

    // The broker proves its key and gets the status token; the token works.
    let issued = prove_as_broker(
        "localhost",
        pier.port,
        pier.identity.pin(),
        &broker.der,
        broker.signing_key().as_ref(),
    )
    .await
    .expect("the broker proves its key");
    assert_eq!(
        query_status("localhost", pier.port, pier.identity.pin(), &issued.token).await,
        StatusReading::Ready
    );
    let listing = pier.book.list_brokers(epoch_secs()).unwrap();
    assert_eq!(listing.paired.unwrap().fingerprint, broker.fingerprint());
    assert!(listing.pending.is_empty());
    // The proofs and the question each said what they were for.
    let purposes = pier.purposes.lock().unwrap().clone();
    assert!(purposes.contains(&arcen_protocol::lanes::LanePurpose::BrokerPair));
    assert!(purposes.contains(&arcen_protocol::lanes::LanePurpose::Status));

    // A second broker, reached by the next sign-in, is refused.
    let second = Identity::new();
    let mut second_controller = BrokerController::new();
    let second_addr = serve_broker(&second);
    let second_forwarder = forward_by_name(machine_addr, second_addr).await;
    sign_in_through(
        &mut second_controller,
        second_forwarder.port(),
        &pier,
        second_forwarder,
        second.sha256(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(pier.pending(), 0);
    assert_eq!(
        prove_as_broker(
            "localhost",
            pier.port,
            pier.identity.pin(),
            &second.der,
            second.signing_key().as_ref(),
        )
        .await,
        Err(PairError::Unreachable)
    );

    // After the administrator's revoke-all, the second broker can pair, and
    // the first one's token is dead.
    pier.book.revoke_all().unwrap();
    assert_eq!(
        query_status("localhost", pier.port, pier.identity.pin(), &issued.token).await,
        StatusReading::NoAnswer
    );
    sign_in_through(
        &mut second_controller,
        second_forwarder.port(),
        &pier,
        second_forwarder,
        second.sha256(),
    )
    .await;
    until("the pending broker", || pier.pending() == 1).await;
    assert!(
        prove_as_broker(
            "localhost",
            pier.port,
            pier.identity.pin(),
            &second.der,
            second.signing_key().as_ref(),
        )
        .await
        .is_ok()
    );
}

#[tokio::test]
async fn a_direct_session_sends_nothing_new_and_pairs_nothing() {
    let pier = Pier::start();
    let mut direct = options(
        "127.0.0.1",
        pier.port,
        TlsTrustConfig::pinned_certificate(pier.identity.sha256()),
    );
    direct.broker_route = None;
    connect_smoke(direct).await.expect("a direct sign-in");
    until("the session's records", || {
        pier.session_records.lock().unwrap().len() >= 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        pier.session_records.lock().unwrap().clone(),
        ["client_hello", "quality_settings"]
    );
    assert_eq!(pier.pending(), 0);
    // An ordinary sign-in states no peer purpose.
    assert_eq!(
        pier.purposes.lock().unwrap().clone(),
        [arcen_protocol::lanes::LanePurpose::Session]
    );
}
