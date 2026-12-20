// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Deck's side of the broker conversation (ADR 0034).
//!
//! [`BrokerController`] owns what the Home screen shows
//! ([`BrokerSessions`]) and the tasks that keep it true: one QUIC connection
//! per signed-in broker, pinned like a Pier's, that signs in, receives the
//! machine list and every refresh of it, and reconnects when it is lost.
//! A shell calls [`BrokerController::poll`] each frame. Opening a machine is
//! not here: it is an ordinary session whose draft [`BrokerSessions`] builds,
//! dialled through the broker with the machine's name as its TLS server name.

#![allow(
    missing_debug_implementations,
    clippy::too_many_lines,
    reason = "the controller is a small task runner; the conversation reads top to bottom"
)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arcen_protocol::broker::{
    BROKER_MACHINES, BROKER_REFUSED, BrokerMachinesMsg, BrokerRefusedMsg, BrokerSignInMsg,
    server_hello_is_broker,
};
use arcen_protocol::messages::{SERVER_HELLO, ServerHelloMsg, msg_type};
use arcen_protocol::share::{
    BROKER_SHARE_END, BROKER_SHARE_OFFER, BROKER_SHARE_WATCHER, BROKER_SHARE_WATCHER_DECISION,
    BROKER_SHARE_WATCHER_REMOVE, BrokerShareWatcherMsg,
};
use futures_util::SinkExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use zeroize::{Zeroize, Zeroizing};

use crate::broker::{BrokerNews, BrokerSessions};
use crate::connection_draft::ConnectionDraft;
use crate::runtime::session::{
    AuthSubmission, ConnectOptions, ConnectSmokeError, classify_disconnect, fresh_session_log_id,
    open_websocket, recv_json,
};
use crate::runtime::tls::CertInfo;

/// How long the Deck waits between two lists before it asks nothing and
/// waits again: the broker pushes a list when something changes.
const IDLE_WAIT: Duration = Duration::from_secs(300);
/// How long the Deck waits before it dials a broker it lost.
const RECONNECT_DELAY: Duration = Duration::from_secs(5);

/// What the shell must put in front of the user: the certificate question,
/// with the connection and the sign-in to retry once it is answered (the
/// retry is [`ConnectionDraft`] of the broker through the shell's ordinary
/// connect, which signs in again).
#[derive(Debug)]
pub struct BrokerPrompt {
    /// The broker's own connection, without its password.
    pub draft: ConnectionDraft,
    /// What the user typed, kept for the retry only.
    pub submission: AuthSubmission,
    pub info: CertInfo,
    /// The broker presented another certificate than the one pinned; false
    /// when the Deck has no pin for it yet.
    pub changed: bool,
}

/// What a broker said about a share, or that it can no longer be spoken to
/// (ADR 0037). A shell hands these to the sessions that came through it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerShareEvent {
    /// The broker asks to let someone watch.
    Watcher {
        broker_id: String,
        message: BrokerShareWatcherMsg,
    },
    /// The broker's connection was lost, refused or signed out: nothing sent
    /// to it arrives, so what depends on it must stop.
    Lost { broker_id: String },
}

enum LinkEvent {
    News(BrokerNews),
    Share(BrokerShareWatcherMsg),
    Prompt { info: CertInfo, changed: bool },
}

struct Link {
    generation: u64,
    task: JoinHandle<()>,
    /// Records for the broker (ADR 0037), sent in order by the conversation.
    outbound: mpsc::UnboundedSender<String>,
    /// True from the first machine list until the conversation ends: a share
    /// record is accepted only then.
    connected: Arc<AtomicBool>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The Deck's brokers: what the Home screen reads and the connections that
/// keep it current.
pub struct BrokerController {
    sessions: BrokerSessions,
    links: HashMap<String, Link>,
    /// The sign-in of every broker still being asked, for a certificate
    /// retry.
    retry: HashMap<String, (ConnectionDraft, AuthSubmission)>,
    generation: u64,
    events: mpsc::UnboundedSender<(String, u64, LinkEvent)>,
    inbox: mpsc::UnboundedReceiver<(String, u64, LinkEvent)>,
    share_events: Vec<BrokerShareEvent>,
}

impl Default for BrokerController {
    fn default() -> Self {
        Self::new()
    }
}

impl BrokerController {
    #[must_use]
    pub fn new() -> Self {
        let (events, inbox) = mpsc::unbounded_channel();
        Self {
            sessions: BrokerSessions::new(),
            links: HashMap::new(),
            retry: HashMap::new(),
            generation: 0,
            events,
            inbox,
            share_events: Vec::new(),
        }
    }

    /// What the Home screen reads.
    #[must_use]
    pub const fn sessions(&self) -> &BrokerSessions {
        &self.sessions
    }

    /// Whether any broker has a connection to look after (a shell keeps
    /// repainting while so).
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.links.is_empty()
    }

    /// Signs in to the broker `draft` names (a saved connection's id).
    /// `options` carries the broker's address and the trust to check its
    /// certificate with; its credentials are ignored. Needs a tokio runtime.
    /// Returns `false`, and does nothing, for a draft that is not a saved
    /// connection.
    pub fn sign_in(
        &mut self,
        draft: &ConnectionDraft,
        options: &ConnectOptions,
        username: &str,
        password: &str,
    ) -> bool {
        let Some(id) = draft.saved_connection_id.as_deref() else {
            return false;
        };
        let mut kept = draft.clone();
        kept.password.zeroize();
        self.retry.insert(
            id.to_owned(),
            (
                kept,
                AuthSubmission {
                    username: username.to_owned(),
                    password: password.to_owned(),
                },
            ),
        );
        self.sessions.begin_sign_in(id, username, password);
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let options = options.credential_free_clone();
        let username = username.to_owned();
        let password = Zeroizing::new(password.to_owned());
        let id_owned = id.to_owned();
        let events = self.events.clone();
        let (outbound, outgoing) = mpsc::unbounded_channel();
        let connected = Arc::new(AtomicBool::new(false));
        let link_connected = Arc::clone(&connected);
        let task = tokio::spawn(async move {
            let mut conversation = Conversation {
                outgoing,
                connected: link_connected,
            };
            run_link(
                options,
                username,
                password,
                &id_owned,
                generation,
                &events,
                &mut conversation,
            )
            .await;
        });
        self.links.insert(
            id.to_owned(),
            Link {
                generation,
                task,
                outbound,
                connected,
            },
        );
        true
    }

    /// Sends one share record (ADR 0037: `broker_share_offer`,
    /// `broker_share_watcher_decision`, `broker_share_watcher_remove`,
    /// `broker_share_end`) over the existing connection to broker `id`.
    /// `false`, and nothing sent, when the broker is not connected now or
    /// the record is not one of those.
    #[must_use]
    pub fn send_share(&self, id: &str, text: String) -> bool {
        let allowed = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .is_some_and(|value| {
                matches!(
                    msg_type(&value),
                    Some(
                        BROKER_SHARE_OFFER
                            | BROKER_SHARE_WATCHER_DECISION
                            | BROKER_SHARE_WATCHER_REMOVE
                            | BROKER_SHARE_END
                    )
                )
            });
        let Some(link) = self
            .links
            .get(id)
            .filter(|link| allowed && link.connected.load(Ordering::Acquire))
        else {
            return false;
        };
        link.outbound.send(text).is_ok()
    }

    /// Takes what brokers said about shares since the last call.
    pub fn take_share_events(&mut self) -> Vec<BrokerShareEvent> {
        std::mem::take(&mut self.share_events)
    }

    fn note_lost(&mut self, id: &str) {
        self.share_events.push(BrokerShareEvent::Lost {
            broker_id: id.to_owned(),
        });
    }

    /// Signs out of `id`: the connection closes and the password is wiped.
    pub fn sign_out(&mut self, id: &str) {
        if self.links.remove(id).is_some() {
            self.note_lost(id);
        }
        self.retry.remove(id);
        self.sessions.sign_out(id);
    }

    /// Signs out of every broker (the Deck is quitting).
    pub fn sign_out_all(&mut self) {
        let ids: Vec<String> = self.links.keys().cloned().collect();
        for id in &ids {
            self.note_lost(id);
        }
        self.links.clear();
        self.retry.clear();
        self.sessions.sign_out_all();
    }

    /// Applies what the connections reported since the last call and returns
    /// what the user must be asked.
    pub fn poll(&mut self) -> Vec<BrokerPrompt> {
        let mut prompts = Vec::new();
        while let Ok((id, generation, event)) = self.inbox.try_recv() {
            // A connection that was replaced or signed out reports nothing.
            if self.links.get(&id).map(|link| link.generation) != Some(generation) {
                continue;
            }
            match event {
                LinkEvent::News(news) => {
                    if matches!(
                        news,
                        BrokerNews::Refused(_) | BrokerNews::Failed(_) | BrokerNews::Offline
                    ) {
                        self.note_lost(&id);
                    }
                    if matches!(news, BrokerNews::Refused(_) | BrokerNews::Failed(_)) {
                        self.links.remove(&id);
                    }
                    self.sessions.apply(&id, news);
                }
                LinkEvent::Share(message) => {
                    self.share_events.push(BrokerShareEvent::Watcher {
                        broker_id: id,
                        message,
                    });
                }
                LinkEvent::Prompt { info, changed } => {
                    // The form shows again, with no refusal: the certificate
                    // question comes first, and the sign-in follows it.
                    self.note_lost(&id);
                    self.links.remove(&id);
                    self.sessions.sign_out(&id);
                    if let Some((draft, submission)) = self.retry.remove(&id) {
                        prompts.push(BrokerPrompt {
                            draft,
                            submission,
                            info,
                            changed,
                        });
                    }
                }
            }
        }
        // What was typed is kept only while the broker is still being asked.
        let sessions = &self.sessions;
        self.retry.retain(|id, _| sessions.is_signing_in(id));
        prompts
    }
}

/// Why one conversation with a broker ended.
enum LinkEnd {
    Refused(String),
    Failed(String),
    Untrusted(CertInfo),
    Changed(CertInfo),
    Lost(String),
}

fn end_of(error: ConnectSmokeError) -> LinkEnd {
    match error {
        ConnectSmokeError::CertificateUntrusted(info) => LinkEnd::Untrusted(info),
        ConnectSmokeError::CertificateChanged(info) => LinkEnd::Changed(info),
        other => LinkEnd::Lost(classify_disconnect(&other).message),
    }
}

/// What the connection task holds for sharing: the records to send and
/// whether the broker can take them now.
struct Conversation {
    outgoing: mpsc::UnboundedReceiver<String>,
    connected: Arc<AtomicBool>,
}

async fn run_link(
    options: ConnectOptions,
    username: String,
    password: Zeroizing<String>,
    id: &str,
    generation: u64,
    events: &mpsc::UnboundedSender<(String, u64, LinkEvent)>,
    conversation: &mut Conversation,
) {
    let send = |event: LinkEvent| {
        let _ = events.send((id.to_owned(), generation, event));
    };
    let mut listed = false;
    loop {
        let end = converse(&options, &username, &password, conversation, &mut |event| {
            if matches!(event, LinkEvent::News(_)) {
                listed = true;
            }
            send(event);
        })
        .await;
        // Nothing queued for the lost connection is sent to the next one.
        conversation.connected.store(false, Ordering::Release);
        while conversation.outgoing.try_recv().is_ok() {}
        match end {
            LinkEnd::Refused(words) => return send(LinkEvent::News(BrokerNews::Refused(words))),
            LinkEnd::Failed(words) => return send(LinkEvent::News(BrokerNews::Failed(words))),
            LinkEnd::Untrusted(info) => {
                return send(LinkEvent::Prompt {
                    info,
                    changed: false,
                });
            }
            LinkEnd::Changed(info) => {
                return send(LinkEvent::Prompt {
                    info,
                    changed: true,
                });
            }
            // A broker the user was signed in to is dialled again; one that
            // never answered is reported, so the user can fix the address.
            LinkEnd::Lost(words) if !listed => {
                return send(LinkEvent::News(BrokerNews::Failed(words)));
            }
            LinkEnd::Lost(_) => {
                send(LinkEvent::News(BrokerNews::Offline));
                tokio::time::sleep(RECONNECT_DELAY).await;
            }
        }
    }
}

/// One connection to the broker: hello, sign-in, then every list it pushes,
/// until it refuses, closes or fails.
async fn converse(
    options: &ConnectOptions,
    username: &str,
    password: &str,
    conversation: &mut Conversation,
    emit: &mut (dyn FnMut(LinkEvent) + Send),
) -> LinkEnd {
    let session_log_id = match fresh_session_log_id() {
        Ok(id) => id,
        Err(error) => return end_of(error),
    };
    let (mut ws, _uri, _fsm) = match open_websocket(options, None, &session_log_id).await {
        Ok(opened) => opened,
        Err(error) => return end_of(error),
    };
    let first = match recv_json(&mut ws, options.timeout).await {
        Ok(first) => first,
        Err(error) => return end_of(error),
    };
    // The certificate that passed the trust checks, kept to tell a machine's
    // Pier which broker the Deck came through (ADR 0036).
    if let Some(fingerprint) = ws.peer_certificate_sha256() {
        emit(LinkEvent::News(BrokerNews::Identified(fingerprint)));
    }
    let is_broker = msg_type(&first) == Some(SERVER_HELLO)
        && serde_json::from_value::<ServerHelloMsg>(first)
            .is_ok_and(|hello| server_hello_is_broker(&hello));
    if !is_broker {
        return LinkEnd::Failed("This address is not a broker.".to_owned());
    }
    let Ok(sign_in) = BrokerSignInMsg::new(username, password) else {
        return LinkEnd::Failed("Enter a username and a password.".to_owned());
    };
    // The copy that moves into the lane cannot be wiped from here; every
    // other copy (the message, the text before it moves) is.
    let Ok(text) = serde_json::to_string(&sign_in).map(Zeroizing::new) else {
        return LinkEnd::Failed("The sign-in could not be written.".to_owned());
    };
    drop(sign_in);
    let outgoing = Message::Text(String::clone(&text));
    drop(text);
    if let Err(error) = ws.send(outgoing).await {
        return end_of(ConnectSmokeError::WebSocket(error));
    }
    let mut asked = true;
    loop {
        let received = tokio::select! {
            queued = conversation.outgoing.recv() => {
                let Some(text) = queued else {
                    return LinkEnd::Lost(String::new());
                };
                if let Err(error) = ws.send(Message::Text(text)).await {
                    return end_of(ConnectSmokeError::WebSocket(error));
                }
                continue;
            }
            received = recv_json(&mut ws, IDLE_WAIT) => received,
        };
        let value = match received {
            Ok(value) => value,
            Err(ConnectSmokeError::Timeout) => continue,
            Err(ConnectSmokeError::ClosedByHost(reason)) if asked => {
                let reason = reason.trim_start_matches(": ");
                return LinkEnd::Failed(if reason.is_empty() {
                    "The broker closed the connection.".to_owned()
                } else {
                    format!("The broker closed the connection: {reason}")
                });
            }
            Err(error) => return end_of(error),
        };
        match msg_type(&value) {
            Some(BROKER_MACHINES) => {
                match serde_json::from_value::<BrokerMachinesMsg>(value)
                    .map_err(|_| ())
                    .and_then(|list| list.validate().map(|()| list).map_err(|_| ()))
                {
                    Ok(list) => {
                        asked = false;
                        conversation.connected.store(true, Ordering::Release);
                        emit(LinkEvent::News(BrokerNews::Machines(list.machines)));
                    }
                    Err(()) => {
                        return LinkEnd::Failed(
                            "The broker sent a machine list this Deck cannot read.".to_owned(),
                        );
                    }
                }
            }
            Some(BROKER_REFUSED) => {
                return match serde_json::from_value::<BrokerRefusedMsg>(value) {
                    Ok(refusal) if refusal.validate().is_ok() => LinkEnd::Refused(refusal.reason),
                    _ => LinkEnd::Refused("The broker refused the sign-in.".to_owned()),
                };
            }
            Some(BROKER_SHARE_WATCHER) => {
                if let Some(message) = serde_json::to_string(&value)
                    .ok()
                    .and_then(|text| BrokerShareWatcherMsg::read(&text))
                {
                    emit(LinkEvent::Share(message));
                }
            }
            // A message this Deck does not know is not an error.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use arcen_protocol::broker::{BrokerMachine, BrokerMachineStatus, broker_server_hello};
    use arcen_transport::BoundedTransportPolicy;
    use arcen_transport::quic::{
        DIRECT_QUIC_ALPN_PROTOCOL, LaneRuntimeConfig, SessionLaneSocket, lane_transport_config_arc,
    };
    use futures_util::StreamExt;
    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::server::{ClientHello, ResolvesServerCert};
    use rustls::sign::CertifiedKey;
    use tokio::sync::Notify;

    use super::*;
    use crate::broker::BrokerPhase;
    use crate::config::{ConnectionKind, SavedConnectionSummary};
    use crate::runtime::session::StreamProfile;
    use crate::runtime::tls::{TlsTrustConfig, fingerprint_sha256};

    const MACHINE: &str = "pier-a.example.internal";

    fn certified(name: &str) -> (Arc<CertifiedKey>, [u8; 32]) {
        let key_pair = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec![name.to_owned()]).unwrap();
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let certificate = params.self_signed(&key_pair).unwrap();
        let der: CertificateDer<'static> = certificate.der().clone();
        let digest = fingerprint_sha256(der.as_ref());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
        let signer = arcen_transport::tls::crypto_provider()
            .key_provider
            .load_private_key(key)
            .unwrap();
        (Arc::new(CertifiedKey::new(vec![der], signer)), digest)
    }

    /// Hands out the machine's certificate to the machine's name and the
    /// broker's to everything else, as a forwarder in front of both would.
    #[derive(Debug)]
    struct ByName {
        broker: Arc<CertifiedKey>,
        machine: Arc<CertifiedKey>,
    }

    impl ResolvesServerCert for ByName {
        fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(if hello.server_name() == Some(MACHINE) {
                Arc::clone(&self.machine)
            } else {
                Arc::clone(&self.broker)
            })
        }
    }

    /// A broker and the machine behind it on one loopback port. The machine
    /// is reached the way a forwarder would: by the name in the TLS hello.
    struct FakeBroker {
        endpoint: quinn::Endpoint,
        broker_sha256: [u8; 32],
        machine_sha256: [u8; 32],
        /// The TLS server name of every connection, in order.
        names: Arc<Mutex<Vec<Option<String>>>>,
        machines: Arc<Mutex<Vec<BrokerMachine>>>,
        refresh: Arc<Notify>,
        /// Hello of a broker; off, the endpoint answers as a Pier would.
        is_broker: bool,
        /// Every text record a signed-in Deck sent after the machine list.
        received: Arc<Mutex<Vec<String>>>,
        /// Records the broker sends to a signed-in Deck when `push` fires.
        pushes: Arc<Mutex<Vec<String>>>,
        push: Arc<Notify>,
    }

    fn machine(status: BrokerMachineStatus) -> BrokerMachine {
        BrokerMachine {
            id: "a".to_owned(),
            name: "Desk A".to_owned(),
            server_name: MACHINE.to_owned(),
            status,
        }
    }

    impl FakeBroker {
        fn start(is_broker: bool) -> Self {
            let (broker, broker_sha256) = certified("127.0.0.1");
            let (machine_key, machine_sha256) = certified(MACHINE);
            let mut config = arcen_transport::tls::server_config_builder()
                .expect("tls13 builder")
                .with_no_client_auth()
                .with_cert_resolver(Arc::new(ByName {
                    broker,
                    machine: machine_key,
                }));
            config.alpn_protocols = vec![DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
            let crypto = arcen_transport::quic::server_crypto(config).unwrap();
            let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
            server.transport_config(lane_transport_config_arc(
                &BoundedTransportPolicy::default(),
                arcen_protocol::lanes::LaneEndpoint::Pier,
            ));
            arcen_transport::quic::apply_direct_server_limits(&mut server);
            let endpoint = quinn::Endpoint::server(server, "127.0.0.1:0".parse().unwrap()).unwrap();
            let fake = Self {
                endpoint,
                broker_sha256,
                machine_sha256,
                names: Arc::default(),
                machines: Arc::new(Mutex::new(vec![machine(BrokerMachineStatus::Ready)])),
                refresh: Arc::new(Notify::new()),
                is_broker,
                received: Arc::default(),
                pushes: Arc::default(),
                push: Arc::new(Notify::new()),
            };
            fake.serve();
            fake
        }

        fn port(&self) -> u16 {
            self.endpoint.local_addr().unwrap().port()
        }

        fn serve(&self) {
            let endpoint = self.endpoint.clone();
            let names = Arc::clone(&self.names);
            let machines = Arc::clone(&self.machines);
            let refresh = Arc::clone(&self.refresh);
            let is_broker = self.is_broker;
            let (received, pushes, push) = (
                Arc::clone(&self.received),
                Arc::clone(&self.pushes),
                Arc::clone(&self.push),
            );
            tokio::spawn(async move {
                while let Some(incoming) = endpoint.accept().await {
                    let (names, machines, refresh) = (
                        Arc::clone(&names),
                        Arc::clone(&machines),
                        Arc::clone(&refresh),
                    );
                    let (received, pushes, push) = (
                        Arc::clone(&received),
                        Arc::clone(&pushes),
                        Arc::clone(&push),
                    );
                    tokio::spawn(async move {
                        let Ok(connection) = incoming.await else {
                            return;
                        };
                        let name = connection
                            .handshake_data()
                            .and_then(|data| {
                                data.downcast::<quinn::crypto::rustls::HandshakeData>().ok()
                            })
                            .and_then(|data| data.server_name);
                        names.lock().unwrap().push(name.clone());
                        let Ok((lanes, control)) = arcen_transport::quic::accept_session_lanes(
                            connection,
                            LaneRuntimeConfig::new(arcen_protocol::lanes::LaneEndpoint::Pier),
                            Duration::from_secs(5),
                        )
                        .await
                        else {
                            return;
                        };
                        let grant = arcen_transport::quic::grant_attachment(
                            &lanes,
                            std::num::NonZeroU64::new(1).unwrap(),
                            arcen_protocol::lanes::LaneRoleSet::all(),
                        )
                        .unwrap();
                        let mut socket = SessionLaneSocket::new(lanes.clone(), control);
                        let say = |text: String| arcen_protocol::lanes::SessionRecord::Text(text);
                        socket
                            .send(say(serde_json::to_string(&grant).unwrap()))
                            .await
                            .unwrap();
                        if name.as_deref() == Some(MACHINE) || !is_broker {
                            let hello = serde_json::json!({
                                "type": SERVER_HELLO,
                                "server_name": "Desk A",
                            });
                            socket.send(say(hello.to_string())).await.unwrap();
                            while socket.next().await.is_some() {}
                            return;
                        }
                        let hello = broker_server_hello("Broker");
                        socket
                            .send(say(serde_json::to_string(&hello).unwrap()))
                            .await
                            .unwrap();
                        let Some(Ok(arcen_protocol::lanes::SessionRecord::Text(text))) =
                            socket.next().await
                        else {
                            return;
                        };
                        let sign_in: BrokerSignInMsg = serde_json::from_str(&text).unwrap();
                        let reply = if sign_in.username == "alice" && sign_in.password == "secret" {
                            let list = machines.lock().unwrap().clone();
                            serde_json::to_string(&BrokerMachinesMsg::new(list).unwrap()).unwrap()
                        } else {
                            let words = "The password is not right.";
                            serde_json::to_string(&BrokerRefusedMsg::new(words).unwrap()).unwrap()
                        };
                        socket.send(say(reply)).await.unwrap();
                        loop {
                            tokio::select! {
                                () = refresh.notified() => {
                                    let list = machines.lock().unwrap().clone();
                                    let text = serde_json::to_string(
                                        &BrokerMachinesMsg::new(list).unwrap(),
                                    )
                                    .unwrap();
                                    if socket.send(say(text)).await.is_err() {
                                        return;
                                    }
                                }
                                () = push.notified() => {
                                    let texts: Vec<String> =
                                        std::mem::take(&mut *pushes.lock().unwrap());
                                    for text in texts {
                                        if socket.send(say(text)).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                                record = socket.next() => match record {
                                    None => return,
                                    Some(Ok(arcen_protocol::lanes::SessionRecord::Text(text))) => {
                                        received.lock().unwrap().push(text);
                                    }
                                    Some(_) => {}
                                },
                            }
                        }
                    });
                }
            });
        }
    }

    fn options(host: &str, port: u16, tls: TlsTrustConfig) -> ConnectOptions {
        ConnectOptions {
            display_refresh: None,
            services: crate::runtime::test_services(),
            host: host.to_owned(),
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
            cursor_preference: arcen_protocol::messages::CursorMode::Local,
            clipboard_enabled: false,
            microphone_enabled: false,
            tablet_input_enabled: true,
            tablet_mode_requested: arcen_protocol::messages::TabletModeMsg::LocalTermination,
            telemetry: Arc::new(crate::client_telemetry::ClientTelemetry::default()),
            exact_still_image: false,
            keep_desk_private: true,
            canvas: crate::canvas::CanvasRequest::Unavailable,
            account_switch: crate::account_switch::AccountSwitchMode::Off,
            usb_forward: crate::hid_devices::ForwardChoice::nothing(),
            broker_route: None,
        }
    }

    fn broker_draft() -> ConnectionDraft {
        let mut draft = ConnectionDraft::new(ConnectionKind::Broker);
        draft.saved_connection_id = Some("office".to_owned());
        draft
    }

    fn saved(port: u16) -> SavedConnectionSummary {
        SavedConnectionSummary {
            id: "office".to_owned(),
            kind: ConnectionKind::Broker,
            name: "Office".to_owned(),
            host: "127.0.0.1".to_owned(),
            port,
            use_tls: true,
            transport: crate::config::SavedTransport::Quic,
            identity_security_mode: None,
            settings: crate::config::SavedConnectionSettings::default(),
            unknown: serde_json::Map::new(),
        }
    }

    async fn until(
        controller: &mut BrokerController,
        mut done: impl FnMut(&BrokerSessions) -> bool,
    ) {
        for _ in 0..200 {
            let _ = controller.poll();
            if done(controller.sessions()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the broker did not report in time");
    }

    #[tokio::test]
    async fn sign_in_list_open_back_to_the_list_and_sign_out() {
        let fake = FakeBroker::start(true);
        let mut controller = BrokerController::new();
        let tls = TlsTrustConfig::pinned_certificate(fake.broker_sha256);
        controller.sign_in(
            &broker_draft(),
            &options("127.0.0.1", fake.port(), tls),
            "alice",
            "secret",
        );
        assert!(controller.sessions().is_signing_in("office"));
        until(&mut controller, |sessions| {
            sessions.listing("office").is_some()
        })
        .await;
        let (machines, offline) = controller.sessions().listing("office").unwrap();
        assert_eq!(machines, [machine(BrokerMachineStatus::Ready)]);
        assert!(!offline);

        // The broker refreshes the list while it is shown.
        *fake.machines.lock().unwrap() = vec![machine(BrokerMachineStatus::InUse)];
        fake.refresh.notify_one();
        until(&mut controller, |sessions| {
            sessions
                .listing("office")
                .is_some_and(|(machines, _)| machines[0].status == BrokerMachineStatus::InUse)
        })
        .await;

        // Opening the machine dials the broker's address under the machine's
        // name, and checks the machine's own certificate.
        let draft = controller
            .sessions()
            .machine_draft(&saved(fake.port()), "a")
            .expect("an in-use machine can be opened");
        assert_eq!(
            (draft.username.as_str(), draft.password.as_str()),
            ("alice", "secret")
        );
        let route = draft.via.as_deref().cloned().unwrap();
        let mut open = options(
            &draft.host,
            draft.port,
            TlsTrustConfig::pinned_certificate(fake.machine_sha256),
        );
        open.broker_route = Some(route);
        let (mut socket, _uri, _fsm) =
            open_websocket(&open, None, &fresh_session_log_id().unwrap())
                .await
                .expect("the machine's certificate is the pinned one");
        let hello = recv_json(&mut socket, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(hello["server_name"], "Desk A");
        assert_eq!(
            fake.names.lock().unwrap().last().unwrap().as_deref(),
            Some(MACHINE),
            "the SNI is the machine's server_name"
        );
        let _ = SinkExt::close(&mut socket).await;

        // The machine's certificate is checked end to end: the broker's own
        // certificate does not pass for it.
        let mut wrong = options(
            &draft.host,
            draft.port,
            TlsTrustConfig::pinned_certificate(fake.broker_sha256),
        );
        wrong.broker_route = draft.via.as_deref().cloned();
        assert!(
            open_websocket(&wrong, None, &fresh_session_log_id().unwrap())
                .await
                .is_err()
        );

        // The session ending leaves the broker signed in: the list is still
        // there to open another machine from.
        let _ = controller.poll();
        assert!(controller.sessions().listing("office").is_some());

        controller.sign_out("office");
        assert_eq!(
            controller.sessions().phase("office"),
            BrokerPhase::SignedOut
        );
        assert!(
            controller
                .sessions()
                .machine_draft(&saved(fake.port()), "a")
                .is_none()
        );
        assert!(!controller.is_active());
    }

    #[tokio::test]
    async fn share_records_cross_the_existing_broker_connection_both_ways() {
        use arcen_protocol::share::{BrokerShareEndMsg, BrokerShareWatcherMsg, ShareId};

        let fake = FakeBroker::start(true);
        let mut controller = BrokerController::new();
        let share = ShareId::from_bytes(&[7; 16]);
        let end = BrokerShareEndMsg::new(share.clone()).to_text();
        assert!(
            !controller.send_share("office", end.clone()),
            "no connection yet"
        );
        controller.sign_in(
            &broker_draft(),
            &options(
                "127.0.0.1",
                fake.port(),
                TlsTrustConfig::pinned_certificate(fake.broker_sha256),
            ),
            "alice",
            "secret",
        );
        until(&mut controller, |sessions| {
            sessions.listing("office").is_some()
        })
        .await;

        assert!(controller.send_share("office", end.clone()));
        assert!(
            !controller.send_share("office", r#"{"type":"broker_sign_in"}"#.to_owned()),
            "only share records go this way"
        );
        for _ in 0..200 {
            if !fake.received.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(*fake.received.lock().unwrap(), [end]);

        let watcher = BrokerShareWatcherMsg::new(share, "w1", "Sam");
        fake.pushes.lock().unwrap().push(watcher.to_text());
        fake.push.notify_one();
        let mut events = Vec::new();
        for _ in 0..200 {
            let _ = controller.poll();
            events.extend(controller.take_share_events());
            if !events.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            events,
            [BrokerShareEvent::Watcher {
                broker_id: "office".to_owned(),
                message: watcher,
            }]
        );

        controller.sign_out("office");
        assert_eq!(
            controller.take_share_events(),
            [BrokerShareEvent::Lost {
                broker_id: "office".to_owned()
            }]
        );
        assert!(!controller.send_share(
            "office",
            BrokerShareEndMsg::new(ShareId::from_bytes(&[7; 16])).to_text()
        ));
    }

    #[tokio::test]
    async fn the_pump_brings_a_watcher_to_a_session_with_no_home_pass_in_between() {
        use crate::share::{ShareModel, ShareVia};
        use arcen_protocol::share::{
            BrokerShareWatcherMsg, ShareAvailableMsg, ShareDisplay, ShareId, ShareStartedMsg,
        };

        let fake = FakeBroker::start(true);
        let mut controller = BrokerController::new();
        controller.sign_in(
            &broker_draft(),
            &options(
                "127.0.0.1",
                fake.port(),
                TlsTrustConfig::pinned_certificate(fake.broker_sha256),
            ),
            "alice",
            "secret",
        );
        // A session through that broker with a display shared.
        let mut model = ShareModel::new(Some(ShareVia {
            broker_id: "office".to_owned(),
            server_name: MACHINE.to_owned(),
        }));
        model.set_displays(vec![ShareDisplay {
            session_monitor_id: 1,
            name: "Display 1".to_owned(),
            width_px: 1920,
            height_px: 1080,
            codec: "h264".to_owned(),
            chroma: "420".to_owned(),
            bit_depth: 8,
            transfer: String::new(),
            primaries: String::new(),
            range: String::new(),
        }]);
        model.on_available(ShareAvailableMsg::offered());
        model.start(1);
        let share = ShareId::from_bytes(&[5; 16]);
        model.on_session_message(
            &serde_json::to_value(ShareStartedMsg::new(share.clone(), 1)).unwrap(),
        );
        assert!(model.is_sharing());

        // Only the pump runs: no `poll`, no Home screen.
        for _ in 0..200 {
            let _ = crate::runtime::share_relay::pump(&mut model, &mut controller);
            if controller.sessions().listing("office").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        fake.pushes
            .lock()
            .unwrap()
            .push(BrokerShareWatcherMsg::new(share, "w1", "Sam").to_text());
        fake.push.notify_one();
        for _ in 0..200 {
            let _ = crate::runtime::share_relay::pump(&mut model, &mut controller);
            if model.front_prompt().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            model
                .front_prompt()
                .map(|prompt| prompt.watcher.name.as_str()),
            Some("Sam")
        );

        // The broker is lost: the pump asks the Pier to stop the share, whose
        // row stays, stopping, while the session lives.
        controller.sign_out("office");
        let pump = crate::runtime::share_relay::pump(&mut model, &mut controller);
        assert!(model.shares()[0].stopping_since.is_some());
        assert!(
            pump.sends
                .iter()
                .any(|send| send.kind().as_deref() == Some("share_stop"))
        );
    }

    #[tokio::test]
    async fn a_refused_sign_in_shows_the_brokers_words_and_keeps_nothing() {
        let fake = FakeBroker::start(true);
        let mut controller = BrokerController::new();
        controller.sign_in(
            &broker_draft(),
            &options(
                "127.0.0.1",
                fake.port(),
                TlsTrustConfig::pinned_certificate(fake.broker_sha256),
            ),
            "alice",
            "wrong",
        );
        until(&mut controller, |sessions| {
            sessions.refusal("office").is_some()
        })
        .await;
        assert_eq!(
            controller.sessions().refusal("office"),
            Some("The password is not right.")
        );
        assert_eq!(
            controller.sessions().phase("office"),
            BrokerPhase::SignedOut
        );
        assert!(!controller.is_active());
    }

    #[tokio::test]
    async fn an_address_that_is_not_a_broker_is_not_sent_a_password() {
        let fake = FakeBroker::start(false);
        let mut controller = BrokerController::new();
        controller.sign_in(
            &broker_draft(),
            &options(
                "127.0.0.1",
                fake.port(),
                TlsTrustConfig::pinned_certificate(fake.broker_sha256),
            ),
            "alice",
            "secret",
        );
        until(&mut controller, |sessions| {
            sessions.refusal("office").is_some()
        })
        .await;
        assert_eq!(
            controller.sessions().refusal("office"),
            Some("This address is not a broker.")
        );
    }

    #[tokio::test]
    async fn an_unpinned_broker_asks_for_its_certificate_first() {
        let fake = FakeBroker::start(true);
        let mut controller = BrokerController::new();
        controller.sign_in(
            &broker_draft(),
            &options(
                "127.0.0.1",
                fake.port(),
                TlsTrustConfig::tofu_probe("127.0.0.1"),
            ),
            "alice",
            "secret",
        );
        let mut prompts = Vec::new();
        for _ in 0..200 {
            prompts = controller.poll();
            if !prompts.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let [prompt] = prompts.as_slice() else {
            panic!("expected one certificate prompt, got {prompts:?}");
        };
        assert_eq!(prompt.draft.saved_connection_id.as_deref(), Some("office"));
        assert!(!prompt.changed);
        assert_eq!(
            (
                prompt.submission.username.as_str(),
                prompt.submission.password.as_str()
            ),
            ("alice", "secret")
        );
        assert!(prompt.draft.password.is_empty());
        assert_eq!(
            controller.sessions().phase("office"),
            BrokerPhase::SignedOut
        );
        assert_eq!(controller.sessions().refusal("office"), None);
    }
}
