// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! ADR 0032: every connection negotiates X25519MLKEM768 and a 256-bit suite,
//! and a peer that cannot is refused.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
#![cfg(feature = "quic")]

mod support;

use std::net::SocketAddr;
use std::sync::Arc;

use arcen_transport::BoundedTransportPolicy;
use arcen_transport::quic::is_key_exchange_refusal;
use rustls::crypto::aws_lc_rs::kx_group;
use rustls::{CipherSuite, Connection, NamedGroup};
use support::{
    build_client_rustls_config, build_quinn_client_config, build_quinn_server_config,
    build_server_rustls_config, client_identity, server_identity,
};

fn configs() -> (rustls::ClientConfig, rustls::ServerConfig) {
    let client = client_identity();
    let server = server_identity();
    (
        build_client_rustls_config(&client, &server.cert_der),
        build_server_rustls_config(&server, &client.cert_der),
    )
}

/// A client whose provider can only do classical X25519, like 0.24.x.
fn classical_client() -> rustls::ClientConfig {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![kx_group::X25519];
    let client = client_identity();
    let server = server_identity();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(server.cert_der).expect("root");
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("versions")
        .with_root_certificates(roots)
        .with_client_auth_cert(vec![client.cert_der], client.key_der)
        .expect("client");
    config.alpn_protocols = vec![support::ALPN.to_vec()];
    config
}

/// Runs a handshake in memory. Returns the connections, the first flight the
/// client sent, and the first error either side reported.
fn handshake(
    client: rustls::ClientConfig,
    server: rustls::ServerConfig,
) -> (Connection, Connection, Vec<u8>, Option<rustls::Error>) {
    let name = "localhost".try_into().expect("name");
    let mut client: Connection = rustls::ClientConnection::new(Arc::new(client), name)
        .expect("client")
        .into();
    let mut server: Connection = rustls::ServerConnection::new(Arc::new(server))
        .expect("server")
        .into();
    let mut first_flight = Vec::new();
    let mut error = None;
    for round in 0..8 {
        for direction in 0..2 {
            let (from, to) = if direction == 0 {
                (&mut client, &mut server)
            } else {
                (&mut server, &mut client)
            };
            let mut wire = Vec::new();
            while from.wants_write() {
                from.write_tls(&mut wire).expect("write");
            }
            if round == 0 && direction == 0 {
                first_flight.clone_from(&wire);
            }
            let mut slice = wire.as_slice();
            while !slice.is_empty() {
                to.read_tls(&mut slice).expect("read");
                if let Err(failure) = to.process_new_packets() {
                    error.get_or_insert(failure);
                }
            }
        }
        if error.is_some() || (!client.is_handshaking() && !server.is_handshaking()) {
            break;
        }
    }
    (client, server, first_flight, error)
}

#[test]
fn a_handshake_negotiates_x25519mlkem768_and_a_256_bit_suite() {
    let (client_config, server_config) = configs();
    let (client, server, _, error) = handshake(client_config, server_config);
    assert!(error.is_none(), "{error:?}");
    for side in [&client, &server] {
        let group = side.negotiated_key_exchange_group().expect("group");
        assert_eq!(group.name(), NamedGroup::X25519MLKEM768);
        let suite = side.negotiated_cipher_suite().expect("suite").suite();
        assert!(
            [
                CipherSuite::TLS13_AES_256_GCM_SHA384,
                CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
            ]
            .contains(&suite),
            "{suite:?}"
        );
    }
}

#[test]
fn only_the_two_256_bit_suites_and_one_group_are_offered() {
    let (client_config, server_config) = configs();
    let (_, _, hello, _) = handshake(client_config, server_config);
    // Record header (5), handshake header (4), version (2), random (32),
    // session id, then the cipher suite list.
    let mut at = 5 + 4 + 2 + 32;
    at += 1 + usize::from(hello[at]);
    let length = usize::from(u16::from_be_bytes([hello[at], hello[at + 1]]));
    let suites: Vec<u16> = hello[at + 2..at + 2 + length]
        .chunks(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .filter(|suite| *suite != 0x00ff) // TLS_EMPTY_RENEGOTIATION_INFO_SCSV
        .collect();
    assert_eq!(suites, vec![0x1302, 0x1303], "AES-256-GCM, ChaCha20 only");
    // supported_groups (type 10) lists X25519MLKEM768 (0x11ec) alone.
    let needle = [0x00, 0x0a, 0x00, 0x04, 0x00, 0x02, 0x11, 0xec];
    assert!(
        hello.windows(needle.len()).any(|window| window == needle),
        "supported_groups must be exactly X25519MLKEM768"
    );
}

#[test]
fn a_classical_only_client_is_refused_in_the_handshake() {
    let (_, server_config) = configs();
    let (_, _, _, error) = handshake(classical_client(), server_config);
    assert!(
        matches!(error, Some(rustls::Error::PeerIncompatible(_))),
        "{error:?}"
    );
}

#[tokio::test]
async fn quic_refuses_a_classical_only_client_and_names_the_cause() {
    let (_, server_tls) = configs();
    let policy = BoundedTransportPolicy::default();
    let server = quinn::Endpoint::server(
        build_quinn_server_config(server_tls, &policy),
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
    )
    .unwrap();
    let address = server.local_addr().unwrap();
    let accepting = server.clone();
    let accept = tokio::spawn(async move { accepting.accept().await.unwrap().await });
    let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let outcome = client
        .connect_with(
            build_quinn_client_config(classical_client(), &policy),
            address,
            "localhost",
        )
        .unwrap()
        .await;
    let deck_error = outcome.err().expect("a classical Deck must not connect");
    let pier_error = accept.await.unwrap().err().expect("Pier refuses too");
    assert!(is_key_exchange_refusal(&deck_error), "{deck_error:?}");
    assert!(is_key_exchange_refusal(&pier_error), "{pier_error:?}");
    assert!(arcen_transport::quic::note_handshake_failure(
        &pier_error,
        "Deck"
    ));
    assert!(arcen_transport::quic::note_handshake_failure(
        &deck_error,
        "Pier"
    ));
}

#[tokio::test]
async fn quic_connects_with_the_shared_provider() {
    let (client_tls, server_tls) = configs();
    let policy = BoundedTransportPolicy::default();
    let server = quinn::Endpoint::server(
        build_quinn_server_config(server_tls, &policy),
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
    )
    .unwrap();
    let address = server.local_addr().unwrap();
    let accepting = server.clone();
    let accept = tokio::spawn(async move { accepting.accept().await.unwrap().await });
    let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client
        .connect_with(
            build_quinn_client_config(client_tls, &policy),
            address,
            "localhost",
        )
        .unwrap()
        .await
        .expect("a current Deck connects");
    accept.await.unwrap().expect("the Pier accepts");
}
