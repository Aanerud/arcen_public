// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Reads the TLS server name (SNI) out of a QUIC client's first flight, as a
//! forwarder that routes connections without opening them must (ADR 0034).
//!
//! Test support only (feature `test-support`): Arcen ships no forwarder. The
//! Initial packets of QUIC version 1 are protected with keys anyone can
//! derive from the connection id (RFC 9001 §5.2), so reading them breaks no
//! secrecy; the handshake itself is never touched.

use std::collections::BTreeMap;

use rustls::Side;
use rustls::quic::Version;

fn initial_suite() -> Result<rustls::quic::Suite, String> {
    rustls::crypto::aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256
        .tls13()
        .and_then(rustls::Tls13CipherSuite::quic_suite)
        .ok_or_else(|| "the QUIC Initial cipher suite is unavailable".to_owned())
}

/// What a first-flight datagram taught the reader.
#[derive(Debug, PartialEq, Eq)]
pub enum InitialPeek {
    /// The `ClientHello` is not whole yet; give the next datagram.
    More,
    /// The `ClientHello` is whole: its server name, if it carries one.
    Name(Option<String>),
    /// Not a QUIC version 1 Initial the reader can open.
    Unreadable,
}

/// Collects the CRYPTO data of one client's Initial packets.
#[derive(Debug, Default)]
pub struct InitialSniReader {
    crypto: BTreeMap<u64, Vec<u8>>,
}

fn varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let first = *bytes.get(*at)?;
    let len = 1usize << (first >> 6);
    let mut value = u64::from(first & 0x3f);
    for byte in bytes.get(*at + 1..*at + len)? {
        value = (value << 8) | u64::from(*byte);
    }
    *at += len;
    Some(value)
}

impl InitialSniReader {
    /// Reads one datagram of the client's first flight.
    pub fn push(&mut self, datagram: &[u8]) -> InitialPeek {
        self.read(datagram).unwrap_or(InitialPeek::Unreadable)
    }

    fn read(&mut self, datagram: &[u8]) -> Option<InitialPeek> {
        let mut packet = datagram.to_vec();
        let first = *packet.first()?;
        // Long header, Initial (type 0), version 1.
        if first & 0xf0 != 0xc0 || packet.get(1..5)? != [0, 0, 0, 1] {
            return None;
        }
        let mut at = 5;
        let dcid_len = usize::from(*packet.get(at)?);
        let dcid = packet.get(at + 1..at + 1 + dcid_len)?.to_vec();
        at += 1 + dcid_len;
        let scid_len = usize::from(*packet.get(at)?);
        at += 1 + scid_len;
        let token_len = usize::try_from(varint(&packet, &mut at)?).ok()?;
        at += token_len;
        let length = usize::try_from(varint(&packet, &mut at)?).ok()?;
        let pn_offset = at;
        let end = pn_offset.checked_add(length)?;
        if end > packet.len() || length < 20 {
            return None;
        }
        packet.truncate(end);
        let suite = initial_suite().ok()?;
        let keys = suite.keys(&dcid, Side::Server, Version::V1);
        let sample: [u8; 16] = packet.get(pn_offset + 4..pn_offset + 20)?.try_into().ok()?;
        let mut first = packet[0];
        let mut pn_bytes = [0u8; 4];
        pn_bytes.copy_from_slice(&packet[pn_offset..pn_offset + 4]);
        keys.remote
            .header
            .decrypt_in_place(&sample, &mut first, &mut pn_bytes)
            .ok()?;
        let pn_len = usize::from(first & 0x03) + 1;
        let pn = pn_bytes[..pn_len]
            .iter()
            .fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte));
        packet[0] = first;
        packet[pn_offset..pn_offset + pn_len].copy_from_slice(&pn_bytes[..pn_len]);
        let (header, payload) = packet.split_at_mut(pn_offset + pn_len);
        let plain = keys
            .remote
            .packet
            .decrypt_in_place(pn, header, payload)
            .ok()?;
        self.take_crypto_frames(plain)?;
        Some(self.server_name())
    }

    fn take_crypto_frames(&mut self, frames: &[u8]) -> Option<()> {
        let mut at = 0;
        while at < frames.len() {
            match frames[at] {
                0x00 | 0x01 => at += 1,
                0x06 => {
                    at += 1;
                    let offset = varint(frames, &mut at)?;
                    let len = usize::try_from(varint(frames, &mut at)?).ok()?;
                    self.crypto
                        .insert(offset, frames.get(at..at + len)?.to_vec());
                    at += len;
                }
                _ => break,
            }
        }
        Some(())
    }

    fn server_name(&self) -> InitialPeek {
        let mut contiguous = Vec::new();
        for (offset, data) in &self.crypto {
            if *offset != contiguous.len() as u64 {
                break;
            }
            contiguous.extend_from_slice(data);
        }
        if contiguous.is_empty() {
            return InitialPeek::More;
        }
        let mut record = vec![0x16, 0x03, 0x01];
        record.extend_from_slice(
            &u16::try_from(contiguous.len())
                .unwrap_or(u16::MAX)
                .to_be_bytes(),
        );
        record.extend_from_slice(&contiguous);
        let mut acceptor = rustls::server::Acceptor::default();
        if acceptor.read_tls(&mut record.as_slice()).is_err() {
            return InitialPeek::Unreadable;
        }
        match acceptor.accept() {
            Ok(Some(accepted)) => {
                InitialPeek::Name(accepted.client_hello().server_name().map(str::to_owned))
            }
            Ok(None) => InitialPeek::More,
            Err(_) => InitialPeek::Unreadable,
        }
    }
}
