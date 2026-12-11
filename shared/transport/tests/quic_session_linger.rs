// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The graceful close of a dropped `SessionLaneSocket` is bounded in number
//! and in what it reads, not only in time. A binary of its own: the bound
//! on concurrent closes is process-wide.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
#![cfg(feature = "quic")]

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arcen_protocol::lanes::{LaneEndpoint, SessionRecord};
use arcen_transport::BoundedTransportPolicy;
use arcen_transport::quic::{
    DirectQuicDialParams, LaneConnection, LaneRuntimeConfig, SESSION_CONTROL_LINGER,
    SESSION_LINGER_CAPACITY, SessionLane, SessionLaneSocket, accept_session_lanes,
    connect_session_lanes, lane_transport_config_arc, session_record_bytes,
};
use support::{
    build_client_rustls_config, build_server_rustls_config, client_identity, server_identity,
};

const STEP: Duration = Duration::from_secs(5);

/// The tests share the process-wide bound; they run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Endpoints {
    server: quinn::Endpoint,
    client: quinn::Endpoint,
    client_config: quinn::ClientConfig,
    address: SocketAddr,
}

fn endpoints() -> Endpoints {
    let policy = BoundedTransportPolicy::default();
    let server = server_identity();
    let client = client_identity();
    let server_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(
        build_server_rustls_config(&server, &client.cert_der),
    )
    .unwrap();
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(server_crypto));
    server_config.transport_config(lane_transport_config_arc(&policy, LaneEndpoint::Pier));
    let client_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(
        build_client_rustls_config(&client, &server.cert_der),
    )
    .unwrap();
    let mut client_config = quinn::ClientConfig::new(Arc::new(client_crypto));
    client_config.transport_config(lane_transport_config_arc(&policy, LaneEndpoint::Deck));
    let server =
        quinn::Endpoint::server(server_config, "127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .unwrap();
    let address = server.local_addr().unwrap();
    let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    Endpoints {
        server,
        client,
        client_config,
        address,
    }
}

/// A Pier socket and the Deck's raw lanes (a Deck socket would linger too).
async fn session(endpoints: &Endpoints) -> (SessionLaneSocket, LaneConnection, SessionLane) {
    let server = endpoints.server.clone();
    let accept = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        accept_session_lanes(connection, LaneRuntimeConfig::new(LaneEndpoint::Pier), STEP)
            .await
            .unwrap()
    });
    let (deck, deck_control) = tokio::time::timeout(
        STEP,
        connect_session_lanes(
            DirectQuicDialParams {
                endpoint: endpoints.client.clone(),
                client_config: endpoints.client_config.clone(),
                remote_addr: endpoints.address,
                server_name: "localhost",
            },
            LaneRuntimeConfig::new(LaneEndpoint::Deck),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let (pier, pier_control) = tokio::time::timeout(STEP, accept).await.unwrap().unwrap();
    (
        SessionLaneSocket::new(pier, pier_control),
        deck,
        deck_control,
    )
}

/// Awaits every future at once, in input order.
async fn join_all<F: std::future::Future<Output = Duration> + Send + 'static>(
    futures: impl Iterator<Item = F>,
) -> Vec<Duration> {
    let handles: Vec<_> = futures.map(tokio::spawn).collect();
    let mut results = Vec::with_capacity(handles.len());
    for handle in handles {
        results.push(handle.await.unwrap());
    }
    results
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closes_past_the_linger_capacity_do_not_wait_for_the_peer() {
    let _serial = SERIAL.lock().await;
    let endpoints = endpoints();
    let extra = 8;
    let mut piers = Vec::new();
    let mut decks = Vec::new();
    for _ in 0..SESSION_LINGER_CAPACITY + extra {
        let (pier, deck, deck_control) = session(&endpoints).await;
        piers.push(pier);
        decks.push((deck, deck_control));
    }
    // No Deck reads or finishes its side, so every graceful close would wait
    // the whole linger.
    let started = Instant::now();
    drop(piers);
    let closed_at = join_all(decks.iter().map(|(deck, _)| {
        let connection = deck.connection().clone();
        async move {
            tokio::time::timeout(STEP, connection.closed())
                .await
                .expect("closed");
            started.elapsed()
        }
    }))
    .await;
    let prompt = closed_at
        .iter()
        .filter(|elapsed| **elapsed < SESSION_CONTROL_LINGER / 2)
        .count();
    assert!(
        prompt >= extra,
        "only {prompt} of the {extra} closes past the capacity were prompt"
    );
    assert!(prompt <= extra + 1, "{prompt} closes did not linger");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_keeps_sending_is_closed_after_the_discard_bound() {
    let _serial = SERIAL.lock().await;
    let endpoints = endpoints();
    let (pier, deck, deck_control) = session(&endpoints).await;
    let sender = deck_control.sender.clone();
    let flood = tokio::spawn(async move {
        let record = session_record_bytes(&SessionRecord::Text("x".repeat(32 * 1024)));
        while sender.send(record.clone()).await.is_ok() {}
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = Instant::now();
    drop(pier);
    tokio::time::timeout(STEP, deck.connection().closed())
        .await
        .expect("closed");
    assert!(
        started.elapsed() < SESSION_CONTROL_LINGER / 2,
        "the Pier read a flooding peer for {:?}",
        started.elapsed()
    );
    flood.abort();
    drop(deck_control);
}
