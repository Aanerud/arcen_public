// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A loopback broker for tests and lab runs (ADR 0037, feature
//! `test-support`). No broker product is in Arcen: this is the smallest
//! stand-in that a Pier's share path can be proved against, bit for bit.
//!
//! A [`LoopbackBroker`] has a certificate of its own, and:
//!
//! 1. [`LoopbackBroker::pair`]: pairs with a Pier as ADR 0036 describes (the
//!    Deck's session must first have said `via_broker` with
//!    [`LoopbackBroker::fingerprint`], from the address this broker dials
//!    from), and keeps the status token.
//! 2. [`LoopbackBroker::receive_offer`]: reads the `broker_share_offer` the
//!    Deck sent over its broker connection and keeps it.
//! 3. [`LoopbackBroker::attach`]: dials the Pier with the `share` purpose,
//!    sends `share_attach` and returns a [`ShareConnection`] that records
//!    everything the Pier sends (the display's own records, `share_stats`) and
//!    when and whether the Pier closed. [`ShareConnection::stall`] stops it
//!    reading, so QUIC flow control backs up on the Pier exactly as a slow
//!    broker's would; [`ShareConnection::resume`] reads again.
//!    [`LoopbackBroker::attach_with_token`] attaches with any token, for the
//!    refusal paths.
//!
//! The recording is what a Pier test compares with the operator's capture:
//! [`Recording::frames_of_type`] returns the share's binary records of one
//! frame type in arrival order (records of different lanes interleave, so
//! compare per type).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use arcen_protocol::lanes::LaneRole;
use arcen_protocol::share::{
    BrokerShareOfferMsg, SHARE_STATS, ShareAttachMsg, ShareDetachMsg, ShareId,
    ShareKeyframeRequestMsg, ShareStatsMsg,
};
use arcen_transport::quic::{LaneConnection, PeerLaneEvent, PeerLaneReader};
use arcen_transport::tls::TlsPin;
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use zeroize::Zeroizing;

use crate::runtime::paired_status::{PairError, open, prove_as_broker, send_guarded};
use crate::runtime::tls::fingerprint_sha256;

/// A broker with a certificate of its own.
pub struct LoopbackBroker {
    der: Vec<u8>,
    pkcs8: Vec<u8>,
    token: Option<Zeroizing<String>>,
    offers: Vec<BrokerShareOfferMsg>,
}

impl std::fmt::Debug for LoopbackBroker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoopbackBroker")
            .field("fingerprint", &self.fingerprint())
            .field("paired", &self.token.is_some())
            .field("offers", &self.offers.len())
            .finish_non_exhaustive()
    }
}

impl Default for LoopbackBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl LoopbackBroker {
    /// A broker with a fresh self-signed certificate.
    ///
    /// # Panics
    ///
    /// When the certificate cannot be made: a test double has nothing to fall back to.
    #[must_use]
    #[allow(clippy::expect_used)]
    pub fn new() -> Self {
        let key_pair = rcgen::KeyPair::generate().expect("a key pair");
        let certificate = rcgen::CertificateParams::new(vec!["broker.example.internal".to_owned()])
            .expect("certificate parameters")
            .self_signed(&key_pair)
            .expect("a self-signed certificate");
        Self {
            der: certificate.der().to_vec(),
            pkcs8: key_pair.serialize_der(),
            token: None,
            offers: Vec::new(),
        }
    }

    /// The SHA-256 of the broker's certificate: what a Deck names in
    /// `via_broker`.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        arcen_protocol::broker_pairing::to_hex(&fingerprint_sha256(&self.der))
    }

    /// The broker's certificate, DER.
    #[must_use]
    pub fn certificate_der(&self) -> &[u8] {
        &self.der
    }

    /// The status token the Pier issued at pairing, if it has paired.
    #[must_use]
    pub fn status_token(&self) -> Option<&str> {
        self.token.as_deref().map(String::as_str)
    }

    /// Pairs with the Pier at `host:port` (ADR 0036): proves the broker holds
    /// its certificate's key, and keeps the token the Pier answers with.
    ///
    /// # Errors
    ///
    /// [`PairError`], as [`prove_as_broker`].
    pub async fn pair(&mut self, host: &str, port: u16, pin: TlsPin) -> Result<(), PairError> {
        let key = arcen_transport::tls::crypto_provider()
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                self.pkcs8.clone(),
            )))
            .map_err(|_| PairError::Protocol)?;
        let issued = prove_as_broker(host, port, pin, &self.der, &*key).await?;
        self.token = Some(issued.token.clone());
        Ok(())
    }

    /// Reads the text of a `broker_share_offer` the Deck sent and keeps it.
    pub fn receive_offer(&mut self, text: &str) -> Option<&BrokerShareOfferMsg> {
        let offer = BrokerShareOfferMsg::read(text)?;
        self.offers.push(offer);
        self.offers.last()
    }

    /// The offers received, oldest first.
    #[must_use]
    pub fn offers(&self) -> &[BrokerShareOfferMsg] {
        &self.offers
    }

    /// Dials the Pier with the `share` purpose and attaches to `share_id`
    /// with the token kept at pairing.
    ///
    /// # Errors
    ///
    /// [`PairError::Unreachable`] when the Pier cannot be reached;
    /// [`PairError::Protocol`] when this broker has not paired.
    pub async fn attach(
        &self,
        host: &str,
        port: u16,
        pin: TlsPin,
        share_id: &ShareId,
    ) -> Result<ShareConnection, PairError> {
        let token = self.token.as_deref().ok_or(PairError::Protocol)?;
        Self::attach_with_token(host, port, pin, token, share_id).await
    }

    /// [`Self::attach`] with `token`, whatever it is: for the refusal paths.
    ///
    /// # Errors
    ///
    /// [`PairError::Unreachable`] when the Pier cannot be reached.
    pub async fn attach_with_token(
        host: &str,
        port: u16,
        pin: TlsPin,
        token: &str,
        share_id: &ShareId,
    ) -> Result<ShareConnection, PairError> {
        let mut socket = open(host, port, pin, arcen_protocol::lanes::LanePurpose::Share)
            .await
            .ok_or(PairError::Unreachable)?;
        let opened = Instant::now();
        send_guarded(&mut socket, &ShareAttachMsg::new(token, share_id.clone())).await?;
        let shared = Arc::new(Shared {
            recording: Mutex::new(Recording::default()),
            opened,
        });
        let (commands, receiver) = mpsc::unbounded_channel();
        let (stalled, stall) = tokio::sync::watch::channel(false);
        // The display's records arrive on the media lanes the Pier opens:
        // pictures and the cursor on the video lane, audio on the audio lane.
        for role in [LaneRole::Video, LaneRole::AudioOutput] {
            tokio::spawn(read_lane(
                socket.lanes().clone(),
                role,
                Arc::clone(&shared),
                stall.clone(),
            ));
        }
        tokio::spawn(run(socket, Arc::clone(&shared), receiver, stall));
        Ok(ShareConnection {
            shared,
            commands,
            stalled,
        })
    }
}

/// What a share connection received, in arrival order.
#[derive(Debug, Clone, Default)]
pub struct Recording {
    /// Every text record (`share_stats`).
    pub texts: Vec<String>,
    /// Every binary record, whole, in arrival order.
    pub binaries: Vec<Vec<u8>>,
    /// When the Pier closed the connection, after the attach was sent.
    pub closed_after: Option<Duration>,
}

impl Recording {
    /// The binary records whose first byte (the frame type) is `frame_type`,
    /// in arrival order.
    #[must_use]
    pub fn frames_of_type(&self, frame_type: u8) -> Vec<&[u8]> {
        self.binaries
            .iter()
            .filter(|frame| frame.first() == Some(&frame_type))
            .map(Vec::as_slice)
            .collect()
    }

    /// Whether the Pier sent anything at all.
    #[must_use]
    pub fn received_anything(&self) -> bool {
        !self.texts.is_empty() || !self.binaries.is_empty()
    }

    /// The last `share_stats` received.
    #[must_use]
    pub fn last_stats(&self) -> Option<ShareStatsMsg> {
        self.texts
            .iter()
            .rev()
            .filter(|text| {
                arcen_protocol::lanes::session_text_type(text).as_deref() == Some(SHARE_STATS)
            })
            .find_map(|text| ShareStatsMsg::read(text))
    }
}

struct Shared {
    recording: Mutex<Recording>,
    opened: Instant,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Recording> {
        self.recording
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

enum Command {
    Send(String),
    Close,
}

/// Reads one media lane into the recording, until the connection ends. While
/// stalled it takes nothing, so QUIC's flow control backs up on the Pier.
async fn read_lane(
    lanes: LaneConnection,
    role: LaneRole,
    shared: Arc<Shared>,
    mut stall: tokio::sync::watch::Receiver<bool>,
) {
    let mut reader = PeerLaneReader::new(&lanes, role);
    loop {
        if stall.wait_for(|stalled| !*stalled).await.is_err() {
            return;
        }
        match reader.next().await {
            Ok(PeerLaneEvent::Frame(frame)) => shared.lock().binaries.push(frame.to_vec()),
            Ok(_) => {}
            Err(_) => return,
        }
    }
}

async fn run(
    socket: crate::runtime::lanes::DeckLaneSocket,
    shared: Arc<Shared>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut stall: tokio::sync::watch::Receiver<bool>,
) {
    let (mut sink, mut stream) = socket.split();
    loop {
        let stalled = *stall.borrow();
        tokio::select! {
            biased;
            command = commands.recv() => match command {
                Some(Command::Send(text)) => {
                    if sink.send(Message::Text(text)).await.is_err() {
                        break;
                    }
                }
                Some(Command::Close) | None => break,
            },
            Ok(()) = stall.changed() => {}
            item = stream.next(), if !stalled => match item {
                Some(Ok(Message::Text(text))) => shared.lock().texts.push(text),
                Some(Ok(Message::Binary(bytes))) => shared.lock().binaries.push(bytes),
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            },
        }
    }
    shared.lock().closed_after = Some(shared.opened.elapsed());
}

/// One attached (or refused) share connection of a [`LoopbackBroker`].
pub struct ShareConnection {
    shared: Arc<Shared>,
    commands: mpsc::UnboundedSender<Command>,
    stalled: tokio::sync::watch::Sender<bool>,
}

impl std::fmt::Debug for ShareConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let recording = self.shared.lock();
        formatter
            .debug_struct("ShareConnection")
            .field("texts", &recording.texts.len())
            .field("binaries", &recording.binaries.len())
            .field("closed_after", &recording.closed_after)
            .finish_non_exhaustive()
    }
}

impl ShareConnection {
    /// What has arrived so far.
    #[must_use]
    pub fn recording(&self) -> Recording {
        self.shared.lock().clone()
    }

    /// Stops reading: nothing more is taken from the connection until
    /// [`Self::resume`], so the Pier's sends back up as they would to a slow
    /// broker.
    pub fn stall(&self) {
        self.stalled.send_replace(true);
    }

    /// Reads again.
    pub fn resume(&self) {
        self.stalled.send_replace(false);
    }

    /// Sends `share_keyframe_request`.
    pub fn request_keyframe(&self) {
        self.send_text(
            serde_json::to_string(&ShareKeyframeRequestMsg::default()).unwrap_or_default(),
        );
    }

    /// Sends `share_detach`.
    pub fn detach(&self) {
        self.send_text(serde_json::to_string(&ShareDetachMsg::default()).unwrap_or_default());
    }

    /// Sends `text` as it is: for the records a broker must not send.
    pub fn send_text(&self, text: String) {
        let _ = self.commands.send(Command::Send(text));
    }

    /// Closes the connection from the broker's side.
    pub fn close(&self) {
        let _ = self.commands.send(Command::Close);
    }

    /// Waits up to `timeout` until `done` holds of the recording.
    pub async fn wait_until(&self, timeout: Duration, done: impl Fn(&Recording) -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if done(&self.shared.lock()) {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Waits up to `timeout` for the connection to close, and says how long
    /// after the attach was sent it did (a refusal is not before 250 ms).
    pub async fn wait_closed(&self, timeout: Duration) -> Option<Duration> {
        self.wait_until(timeout, |recording| recording.closed_after.is_some())
            .await;
        self.shared.lock().closed_after
    }
}
