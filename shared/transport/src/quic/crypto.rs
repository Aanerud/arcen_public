// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! QUIC views of the shared TLS configuration (ADR 0032).
//!
//! Quinn insists on `TLS13_AES_128_GCM_SHA256` for the Initial packets, whose
//! keys derive from the public connection id and protect nothing. Arcen never
//! offers that suite for a session, so it is handed to Quinn here as the
//! Initial suite only, and the handshake still negotiates a 256-bit suite.

use std::sync::Arc;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::crypto::aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256;

/// TLS alert `handshake_failure` as a QUIC crypto error code (RFC 9001 §4.8).
const CRYPTO_ALERT_HANDSHAKE_FAILURE: u64 = 0x100 + 40;
/// TLS alert `insufficient_security`.
const CRYPTO_ALERT_INSUFFICIENT_SECURITY: u64 = 0x100 + 71;

fn initial_suite() -> Result<rustls::quic::Suite, String> {
    TLS13_AES_128_GCM_SHA256
        .tls13()
        .and_then(rustls::Tls13CipherSuite::quic_suite)
        .ok_or_else(|| "the QUIC Initial cipher suite is unavailable".to_owned())
}

/// A Pier's QUIC server crypto over `tls`.
///
/// # Errors
///
/// Returns a message when Quinn refuses the TLS configuration.
pub fn server_crypto(tls: rustls::ServerConfig) -> Result<QuicServerConfig, String> {
    QuicServerConfig::with_initial(Arc::new(tls), initial_suite()?)
        .map_err(|error| format!("build QUIC crypto config: {error}"))
}

/// A Deck's QUIC client crypto over `tls`.
///
/// # Errors
///
/// Returns a message when Quinn refuses the TLS configuration.
pub fn client_crypto(tls: rustls::ClientConfig) -> Result<QuicClientConfig, String> {
    QuicClientConfig::with_initial(Arc::new(tls), initial_suite()?)
        .map_err(|error| format!("build QUIC crypto config: {error}"))
}

/// Whether the handshake ended because the peer could not agree on the
/// post-quantum key exchange: a TLS `handshake_failure` or
/// `insufficient_security` alert, sent or received.
#[must_use]
pub fn is_key_exchange_refusal(error: &quinn::ConnectionError) -> bool {
    match error {
        quinn::ConnectionError::TransportError(transport) => is_refusal_code(transport.code.into()),
        quinn::ConnectionError::ConnectionClosed(close) => is_refusal_code(close.error_code.into()),
        _ => false,
    }
}

fn is_refusal_code(code: u64) -> bool {
    code == CRYPTO_ALERT_HANDSHAKE_FAILURE || code == CRYPTO_ALERT_INSUFFICIENT_SECURITY
}

/// Records a connection whose handshake completed: the key exchange it used.
/// The provider offers one group and the handshake fails without it, so a
/// connection that came up used it (ADR 0032). `peer` is "Deck" or "Pier",
/// the other side.
pub fn note_handshake_complete(connection: &quinn::Connection, peer: &'static str) {
    tracing::info!(
        target: crate::LOG_TARGET_TRANSPORT,
        peer,
        remote = %connection.remote_address(),
        key_exchange = crate::tls::KEY_EXCHANGE_LABEL,
        "QUIC handshake complete"
    );
}

/// Records a handshake that failed. When the peer could not agree on the
/// post-quantum key exchange, says so in plain words (an earlier peer cannot
/// say it itself) and returns `true`.
pub fn note_handshake_failure(error: &quinn::ConnectionError, peer: &'static str) -> bool {
    if !is_key_exchange_refusal(error) {
        return false;
    }
    let message = if peer == "Deck" {
        crate::tls::PIER_NEEDS_NEWER_DECK_MESSAGE
    } else {
        crate::tls::DECK_NEEDS_NEWER_PIER_MESSAGE
    };
    tracing::warn!(target: crate::LOG_TARGET_TRANSPORT, peer, %error, "{message}");
    true
}

/// Awaits an incoming or outgoing handshake and records the outcome with
/// [`note_handshake_complete`] or [`note_handshake_failure`].
///
/// # Errors
///
/// Returns the handshake's own error unchanged.
pub async fn complete_handshake(
    connecting: impl std::future::IntoFuture<Output = Result<quinn::Connection, quinn::ConnectionError>>,
    peer: &'static str,
) -> Result<quinn::Connection, quinn::ConnectionError> {
    match connecting.into_future().await {
        Ok(connection) => {
            note_handshake_complete(&connection, peer);
            Ok(connection)
        }
        Err(error) => {
            note_handshake_failure(&error, peer);
            Err(error)
        }
    }
}
