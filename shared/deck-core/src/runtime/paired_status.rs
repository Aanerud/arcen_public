// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! What a peer does to pair with a Pier and to ask it for its status
//! (ADR 0033): the two client helpers a Deck or a broker uses.
//!
//! [`pair`] signs in with `purpose: pair`: the Pier checks the credentials
//! and issues a status token, and starts no session, so it is safe while
//! someone is signed in. [`query_status`] asks the Pier whether it is free,
//! with that token, before any sign-in. Both dial exactly as a session does,
//! against the Pier's pinned certificate, and neither writes a token or a
//! password to a Pier that did not present the pinned certificate.

use std::net::SocketAddr;
use std::time::Duration;

use arcen_protocol::broker_pairing::{
    BROKER_PAIR_CHALLENGE, BROKER_PAIRED, BrokerPairBeginMsg, BrokerPairChallengeMsg,
    BrokerPairProofMsg, BrokerPairedMsg, proof_message,
};
use arcen_protocol::lanes::{LanePurpose, session_text_type};
use arcen_protocol::messages::{
    AUTH_REQUEST, AUTH_RESULT, AuthRequest, AuthResponse, AuthResult, msg_type,
};
use arcen_protocol::paired_status::{
    IssuedStatusToken, PierStatus, STATUS, StatusMsg, StatusQueryMsg, is_status_token_shape,
};
use arcen_session::connection_diagnostics::{DiagnosticTarget, HandshakeOutcome};
use arcen_transport::tls::TlsPin;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use zeroize::Zeroizing;

use crate::runtime::diagnose::{DiagnoseRequest, PinOrigin, dial_for};
use crate::runtime::lanes::DeckLaneSocket;
use crate::runtime::session::recv_json;

/// How long the connection may take to complete its handshake.
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(4);
/// How long a Pier may take to answer a status question: no answer in this
/// time reads as off or unreachable.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a Pier may take to check the credentials of a pairing.
pub const PAIRING_TIMEOUT: Duration = Duration::from_secs(45);

/// What a Pier told a peer about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusReading {
    /// Nobody is using the Pier.
    Ready,
    /// A session holds the Pier.
    InUse,
    /// No status: the Pier is off, unreachable, did not present the pinned
    /// certificate, or does not know the token. A peer shows it as red, and
    /// cannot tell the reasons apart, by design.
    NoAnswer,
}

impl From<PierStatus> for StatusReading {
    fn from(status: PierStatus) -> Self {
        match status {
            PierStatus::Ready => Self::Ready,
            PierStatus::InUse => Self::InUse,
        }
    }
}

/// Why a pairing did not give a token. Never says more than the Pier did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairError {
    /// The Pier could not be reached, or did not present the pinned
    /// certificate.
    Unreachable,
    /// The Pier refused the credentials, or could not pair, in its words.
    Refused(String),
    /// The Pier answered in a way that is not a pairing.
    Protocol,
    /// The Pier asks for its disclaimer to be accepted. Nothing was sent:
    /// show this exact text to the person and call [`pair`] again with
    /// the same text as `accepted_disclaimer`.
    DisclaimerRequired(String),
}

/// The most bytes of a Pier's reply read here.
const MAX_REPLY_BYTES: usize = 64 * 1024;

/// The next text record, in storage that is wiped when it is dropped: a reply
/// may carry a token, and no JSON tree of it is ever built. Keepalives are
/// skipped; anything else that is not text ends the wait.
async fn recv_guarded(
    socket: &mut DeckLaneSocket,
    wait: Duration,
) -> Result<Zeroizing<String>, PairError> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match timeout(remaining, socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let text = Zeroizing::new(text);
                return if text.len() <= MAX_REPLY_BYTES {
                    Ok(text)
                } else {
                    Err(PairError::Protocol)
                };
            }
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            _ => return Err(PairError::Unreachable),
        }
    }
}

/// Sends `message` serialized into storage that is wiped when dropped. The
/// copy that moves into the lane cannot be wiped from here.
pub(crate) async fn send_guarded<M: serde::Serialize>(
    socket: &mut DeckLaneSocket,
    message: &M,
) -> Result<(), PairError> {
    let text = serde_json::to_string(message)
        .map(Zeroizing::new)
        .map_err(|_| PairError::Protocol)?;
    let outgoing = Message::Text(String::clone(&text));
    drop(text);
    socket
        .send(outgoing)
        .await
        .map_err(|_| PairError::Unreachable)
}

pub(crate) async fn open(
    host: &str,
    port: u16,
    pin: TlsPin,
    purpose: LanePurpose,
) -> Option<DeckLaneSocket> {
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await.ok()?.collect();
    let request = DiagnoseRequest {
        target: DiagnosticTarget {
            host: host.to_owned(),
            port,
        },
        pin: Some((pin, PinOrigin::Supplied)),
    };
    for address in addresses.into_iter().take(2) {
        let dialled = dial_for(address, &request, DIAL_TIMEOUT, purpose).await;
        if let (HandshakeOutcome::Completed { .. }, Some(socket)) =
            (dialled.outcome, dialled.socket)
        {
            return Some(socket);
        }
    }
    None
}

/// Asks the Pier at `host:port`, presenting `pin`, whether it is free, with
/// the status `token` it issued. The token is sent only after the pinned
/// certificate was verified.
pub async fn query_status(host: &str, port: u16, pin: TlsPin, token: &str) -> StatusReading {
    if !is_status_token_shape(token) {
        return StatusReading::NoAnswer;
    }
    let Some(mut socket) = open(host, port, pin, LanePurpose::Status).await else {
        return StatusReading::NoAnswer;
    };
    let reading = timeout(ANSWER_TIMEOUT, async {
        // The connection says what it is for in its opening preface, so a Pier
        // answers without a prompt; one that prompts first has its prompt
        // skipped below.
        send_guarded(&mut socket, &StatusQueryMsg::new(token))
            .await
            .ok()?;
        loop {
            let text = recv_guarded(&mut socket, ANSWER_TIMEOUT).await.ok()?;
            if session_text_type(&text).as_deref() == Some(STATUS) {
                return serde_json::from_str::<StatusMsg>(&text).ok();
            }
        }
    })
    .await;
    match reading {
        Ok(Some(status)) => status.state.into(),
        Ok(None) | Err(_) => StatusReading::NoAnswer,
    }
}

/// Signs in to the Pier at `host:port`, presenting `pin`, only to pair: the
/// Pier checks the credentials and issues a status token, and starts no
/// session: it claims no slot, leaves the desktop and its displays alone and
/// never displaces a signed-in user.
///
/// A Pier that sends a disclaimer needs it accepted, as a session sign-in
/// does. `accepted_disclaimer` is the exact text a person was shown and
/// accepted; it is never filled in on the caller's behalf. Without it,
/// or with other text, nothing is sent and the error carries the text to show.
///
/// # Errors
///
/// [`PairError`].
pub async fn pair(
    host: &str,
    port: u16,
    pin: TlsPin,
    username: &str,
    password: &str,
    accepted_disclaimer: Option<&str>,
) -> Result<IssuedStatusToken, PairError> {
    let mut socket = open(host, port, pin, LanePurpose::Pair)
        .await
        .ok_or(PairError::Unreachable)?;
    timeout(PAIRING_TIMEOUT, async {
        let prompt = recv_json(&mut socket, PAIRING_TIMEOUT)
            .await
            .map_err(|_| PairError::Unreachable)?;
        if msg_type(&prompt) != Some(AUTH_REQUEST) {
            return Err(PairError::Protocol);
        }
        let request: AuthRequest =
            serde_json::from_value(prompt).map_err(|_| PairError::Protocol)?;
        // A disclaimer sent for a sign-in only takes the place of the other.
        let required = request
            .disclaimer
            .as_deref()
            .or(request.sign_in_disclaimer.as_deref());
        if let Some(required) = required
            && accepted_disclaimer != Some(required)
        {
            return Err(PairError::DisclaimerRequired(required.to_owned()));
        }
        let mut response = AuthResponse::pam(username, password).pairing_only();
        response.disclaimer_acceptance_sha256 =
            required.map(|text| format!("{:x}", Sha256::digest(text.as_bytes())));
        // The password leaves this function only in the one frame sent; the
        // response that held it is wiped when it drops.
        let sent = send_guarded(&mut socket, &response).await;
        drop(response);
        sent?;
        // Read into guarded storage and parsed typed, with no JSON tree: the
        // reply may carry the token.
        let reply = recv_guarded(&mut socket, PAIRING_TIMEOUT).await?;
        if session_text_type(&reply).as_deref() != Some(AUTH_RESULT) {
            return Err(PairError::Protocol);
        }
        let result: AuthResult = serde_json::from_str(&reply).map_err(|_| PairError::Protocol)?;
        drop(reply);
        match result {
            AuthResult {
                success: true,
                status_token: Some(issued),
                ..
            } if is_status_token_shape(&issued.token) => Ok(issued),
            AuthResult { success: true, .. } => Err(PairError::Protocol),
            AuthResult { message, .. } => Err(PairError::Refused(message)),
        }
    })
    .await
    .map_err(|_| PairError::Unreachable)?
}

/// A broker's half of pairing on the first sign-in (ADR 0036): connects to
/// the Pier at `host:port`, presenting `pin`, names the certificate
/// `broker_certificate_der` and proves it holds that certificate's private
/// key (`key`) by signing the Pier's challenge. The signature is bound to the
/// identity of the Pier's key as this connection presented it, so a proof
/// made here verifies nowhere else.
///
/// This is the answering side only, for a broker's own code and for tests;
/// no broker product is in Arcen. The connection must come from the address
/// the user's session came through, which this function does not control.
///
/// # Errors
///
/// [`PairError::Unreachable`] when the Pier cannot be reached or closes
/// without a word, which is how it refuses every proof;
/// [`PairError::Protocol`] for an answer that is not the expected message.
pub async fn prove_as_broker(
    host: &str,
    port: u16,
    pin: TlsPin,
    broker_certificate_der: &[u8],
    key: &dyn rustls::sign::SigningKey,
) -> Result<IssuedStatusToken, PairError> {
    let mut socket = open(host, port, pin, LanePurpose::BrokerPair)
        .await
        .ok_or(PairError::Unreachable)?;
    let identity = socket
        .peer_certificate_der()
        .and_then(|der| arcen_transport::key_proof::spki_identity(&der))
        .ok_or(PairError::Protocol)?;
    timeout(ANSWER_TIMEOUT, async {
        // Sent at once, in the first flight, like a status question: a Pier
        // that prompts through another process answers it before it
        // attaches one. The prompt that arrives first is skipped.
        let begin = BrokerPairBeginMsg::new(broker_pair_fingerprint(broker_certificate_der));
        send_guarded(&mut socket, &begin).await?;
        let nonce = loop {
            let value = recv_json(&mut socket, ANSWER_TIMEOUT)
                .await
                .map_err(|_| PairError::Unreachable)?;
            if msg_type(&value) == Some(BROKER_PAIR_CHALLENGE) {
                break serde_json::from_value::<BrokerPairChallengeMsg>(value)
                    .ok()
                    .and_then(|message| message.nonce_bytes())
                    .ok_or(PairError::Protocol)?;
            }
        };
        let (scheme, signature) =
            arcen_transport::key_proof::sign(key, &proof_message(&nonce, &identity))
                .ok_or(PairError::Protocol)?;
        let proof = BrokerPairProofMsg::new(broker_certificate_der, scheme, &signature);
        send_guarded(&mut socket, &proof).await?;
        let paired = recv_guarded(&mut socket, ANSWER_TIMEOUT).await?;
        serde_json::from_str::<BrokerPairedMsg>(&paired)
            .ok()
            .filter(|message| {
                message.msg_type == BROKER_PAIRED
                    && is_status_token_shape(&message.status_token.token)
            })
            .map(|message| message.status_token)
            .ok_or(PairError::Protocol)
    })
    .await
    .map_err(|_| PairError::Unreachable)?
}

fn broker_pair_fingerprint(certificate_der: &[u8]) -> String {
    arcen_protocol::broker_pairing::to_hex(&arcen_transport::key_proof::certificate_sha256(
        certificate_der,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_protocol::lanes::{LaneEndpoint, SessionRecord};
    use arcen_protocol::messages::AUTH_RESPONSE;
    use arcen_session::paired_status::{PairedPeerBook, PairedPeerStore};
    use arcen_session::session_admission::SessionAdmissionRuntime;
    use arcen_transport::BoundedTransportPolicy;
    use arcen_transport::quic::{
        DIRECT_QUIC_ALPN_PROTOCOL, LaneRuntimeConfig, SessionLaneSocket, accept_session_lanes,
        lane_transport_config_arc,
    };
    use futures_util::StreamExt;
    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Memory(Mutex<Option<String>>);

    impl PairedPeerStore for Memory {
        fn read(&self) -> std::io::Result<Option<String>> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn write(&self, text: &str) -> std::io::Result<()> {
            *self.0.lock().unwrap() = Some(text.to_owned());
            Ok(())
        }
    }

    const PROMPT: &str =
        r#"{"type":"auth_request","auth_methods":["pam"],"challenge":"c","salt":"s"}"#;

    struct Pier {
        port: u16,
        pin: TlsPin,
        book: Arc<PairedPeerBook<Memory>>,
        runtime: Arc<SessionAdmissionRuntime>,
        /// What each connection sent in place of the prompt's answer.
        seen: Arc<Mutex<Vec<String>>>,
    }

    /// A Pier as ADR 0033 describes it: the prompt, then one message, which
    /// is a status question (answered from the shared book and gate, or
    /// closed) or a pairing-only sign-in (a token, no slot).
    fn pier() -> Pier {
        pier_prompting(PROMPT, None)
    }

    /// A Pier whose prompt is `prompt`; with a disclaimer it refuses a pairing
    /// that does not acknowledge exactly that text.
    fn pier_prompting(prompt: &'static str, disclaimer: Option<&'static str>) -> Pier {
        let key_pair = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let certificate = params.self_signed(&key_pair).unwrap();
        let der = certificate.der().clone();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
        let mut config = arcen_transport::tls::server_config_builder()
            .expect("tls13 builder")
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], key)
            .unwrap();
        config.alpn_protocols = vec![DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
        let crypto = arcen_transport::quic::server_crypto(config).unwrap();
        let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        server.transport_config(lane_transport_config_arc(
            &BoundedTransportPolicy::default(),
            LaneEndpoint::Pier,
        ));
        arcen_transport::quic::apply_direct_server_limits(&mut server);
        let endpoint = quinn::Endpoint::server(server, "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let book = Arc::new(PairedPeerBook::new(Memory::default(), "spki-sha256:test"));
        let runtime = SessionAdmissionRuntime::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (task_book, task_runtime, task_seen) =
            (Arc::clone(&book), Arc::clone(&runtime), Arc::clone(&seen));
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let (book, runtime, seen) = (
                    Arc::clone(&task_book),
                    Arc::clone(&task_runtime),
                    Arc::clone(&task_seen),
                );
                tokio::spawn(async move {
                    let connection = incoming.await.ok()?;
                    let (lanes, control) = accept_session_lanes(
                        connection,
                        LaneRuntimeConfig::new(LaneEndpoint::Pier),
                        Duration::from_secs(10),
                    )
                    .await
                    .ok()?;
                    let mut socket = SessionLaneSocket::new(lanes, control);
                    socket.send(SessionRecord::Text(prompt.into())).await.ok()?;
                    let Some(Ok(SessionRecord::Text(text))) = socket.next().await else {
                        return None;
                    };
                    seen.lock().unwrap().push(text.clone());
                    let now = arcen_session::paired_status::epoch_secs();
                    if let Some(answer) = StatusMsgAnswer::of(&book, &runtime, &text, now) {
                        socket.send(SessionRecord::Text(answer)).await.ok()?;
                        return Some(());
                    }
                    let response: arcen_protocol::messages::AuthResponse =
                        arcen_protocol::messages::read_auth_response(&text).ok()?;
                    let plan = arcen_session::paired_status::PairingPlan::of(
                        response.purpose,
                        response.status_token_requested,
                    );
                    assert!(!plan.claims_slot, "this Pier only pairs");
                    let acknowledged = disclaimer.is_none_or(|text| {
                        response.disclaimer_acceptance_sha256.as_deref()
                            == Some(format!("{:x}", sha2::Sha256::digest(text)).as_str())
                    });
                    let result = if response.credential == "right" && acknowledged {
                        serde_json::json!({
                            "type": "auth_result", "success": true, "message": "Paired",
                            "status_token": book.issue(now).ok(),
                        })
                    } else if response.credential == "garbage" {
                        serde_json::json!({
                            "type": "auth_result", "success": true, "message": "Paired",
                            "status_token": {"token": "short", "valid_secs": 1},
                        })
                    } else {
                        serde_json::json!({
                            "type": "auth_result", "success": false,
                            "message": "Authentication failed",
                        })
                    };
                    socket
                        .send(SessionRecord::Text(result.to_string()))
                        .await
                        .ok()?;
                    Some(())
                });
            }
        });
        Pier {
            port,
            pin: TlsPin::new(
                arcen_transport::tls::PinKind::CertificateSha256,
                crate::runtime::tls::fingerprint_sha256(der.as_ref()),
            ),
            book,
            runtime,
            seen,
        }
    }

    /// The Pier's side of a status question: the reply for a valid token,
    /// nothing otherwise (the connection is then closed).
    struct StatusMsgAnswer;

    impl StatusMsgAnswer {
        fn of(
            book: &PairedPeerBook<Memory>,
            runtime: &SessionAdmissionRuntime,
            text: &str,
            now: u64,
        ) -> Option<String> {
            StatusQueryMsg::read(text)?;
            // A status question that is not answered is still a status
            // question: it never falls through to the sign-in.
            Some(
                book.answer(text, now, || runtime.observe_use())
                    .reply_text()
                    .unwrap_or_default(),
            )
            .filter(|reply| !reply.is_empty())
        }
    }

    #[tokio::test]
    async fn pairing_then_asking_reads_ready_then_in_use_then_ready() {
        let pier = pier();
        let issued = pair("localhost", pier.port, pier.pin, "alice", "right", None)
            .await
            .unwrap();
        assert!(is_status_token_shape(&issued.token));
        let ask = || query_status("localhost", pier.port, pier.pin, &issued.token);
        assert_eq!(ask().await, StatusReading::Ready);

        // Someone signs in: the same token now says in use, and pairing again
        // with the user signed in neither claims the slot nor changes it.
        let lease = pier.runtime.admit_new().unwrap();
        pier.runtime
            .record_holder(&lease, "uid:501", Some(1))
            .unwrap();
        assert_eq!(ask().await, StatusReading::InUse);
        assert!(
            pair("localhost", pier.port, pier.pin, "bob", "right", None)
                .await
                .is_ok()
        );
        assert_eq!(ask().await, StatusReading::InUse);
        pier.runtime.complete(&lease).unwrap();
        assert_eq!(ask().await, StatusReading::Ready);
        assert_eq!(
            pier.book
                .list(arcen_session::paired_status::epoch_secs())
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn an_unknown_token_or_a_wrong_pin_gets_no_answer_and_sends_no_token() {
        let pier = pier();
        let unknown = "ab".repeat(32);
        assert_eq!(
            query_status("localhost", pier.port, pier.pin, &unknown).await,
            StatusReading::NoAnswer
        );
        assert_eq!(
            query_status("localhost", pier.port, pier.pin, "not-a-token").await,
            StatusReading::NoAnswer
        );
        let issued = pair("localhost", pier.port, pier.pin, "alice", "right", None)
            .await
            .unwrap();
        let wrong_pin = TlsPin::new(arcen_transport::tls::PinKind::CertificateSha256, [9; 32]);
        let seen_before = pier.seen.lock().unwrap().len();
        assert_eq!(
            query_status("localhost", pier.port, wrong_pin, &issued.token).await,
            StatusReading::NoAnswer
        );
        // Nothing reached the Pier that did not present the pinned certificate.
        let seen = pier.seen.lock().unwrap();
        assert_eq!(seen.len(), seen_before);
        assert!(
            seen.iter()
                .all(|text| !text.contains(AUTH_RESPONSE) || !text.contains(issued.token.as_str()))
        );
    }

    #[tokio::test]
    async fn a_disclaimer_is_never_accepted_for_a_person_who_did_not_see_it() {
        const TEXT: &str = "Authorized use only.";
        let pier = pier_prompting(
            r#"{"type":"auth_request","auth_methods":["pam"],"disclaimer":"Authorized use only."}"#,
            Some(TEXT),
        );
        let pair = |accepted| pair("localhost", pier.port, pier.pin, "alice", "right", accepted);
        // Nothing is sent, and the error carries the text to show.
        assert_eq!(
            pair(None).await,
            Err(PairError::DisclaimerRequired(TEXT.to_owned()))
        );
        assert_eq!(
            pair(Some("Authorized use only")).await,
            Err(PairError::DisclaimerRequired(TEXT.to_owned()))
        );
        assert!(pier.seen.lock().unwrap().is_empty());
        assert!(pair(Some(TEXT)).await.is_ok());
        assert_eq!(pier.seen.lock().unwrap().len(), 1);
    }

    /// A token never outlives its use in plain storage: the issued token and
    /// the query that carries one are wiped on drop, whichever way the
    /// exchange ends.
    #[tokio::test]
    async fn a_token_is_wiped_whichever_way_the_exchange_ends() {
        fn wiped_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        wiped_on_drop::<IssuedStatusToken>();
        wiped_on_drop::<StatusQueryMsg>();
        let pier = pier();
        // Success: the token comes back in guarded storage.
        let issued = pair("localhost", pier.port, pier.pin, "alice", "right", None)
            .await
            .unwrap();
        let guarded: &zeroize::Zeroizing<String> = &issued.token;
        assert_eq!(guarded.len(), 64);
        drop(issued);
        // Refusal: no token exists.
        assert_eq!(
            pair("localhost", pier.port, pier.pin, "alice", "wrong", None).await,
            Err(PairError::Refused("Authentication failed".to_owned()))
        );
        // An invalid reply (a token of the wrong shape) is a protocol error
        // and the token it carried is dropped, not returned.
        assert_eq!(
            pair("localhost", pier.port, pier.pin, "alice", "garbage", None).await,
            Err(PairError::Protocol)
        );
        // Cancellation: dropping the exchange midway leaves nothing behind.
        let cancelled = timeout(
            Duration::from_millis(1),
            pair("localhost", pier.port, pier.pin, "alice", "right", None),
        )
        .await;
        assert!(cancelled.is_err());
    }

    #[tokio::test]
    async fn a_refused_pairing_says_so_and_gives_no_token() {
        let pier = pier();
        assert_eq!(
            pair("localhost", pier.port, pier.pin, "alice", "wrong", None).await,
            Err(PairError::Refused("Authentication failed".to_owned()))
        );
        assert!(
            pier.book
                .list(arcen_session::paired_status::epoch_secs())
                .unwrap()
                .is_empty()
        );
    }
}
