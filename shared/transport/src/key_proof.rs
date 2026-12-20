// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A proof that a peer holds the private key of a certificate (ADR 0036): a
//! signature over a message, checked against the public key inside the
//! certificate. Both sides use [`crypto_provider`], so no caller names a
//! crypto backend.
//!
//! This is not certificate validation: it says only that whoever signed holds
//! the key of the DER given. What the certificate is worth is decided by the
//! fingerprint a caller already holds for it.

use rustls::SignatureScheme;
use rustls::sign::SigningKey;
use sha2::{Digest, Sha256};
use x509_parser::parse_x509_certificate;

use crate::tls::crypto_provider;

/// The SHA-256 of a certificate's DER: the fingerprint a Deck pins.
#[must_use]
pub fn certificate_sha256(certificate_der: &[u8]) -> [u8; 32] {
    Sha256::digest(certificate_der).into()
}

/// The identity of the key in `certificate_der`, `spki-sha256:<hex>`: what a
/// Pier calls itself ([`host_material::host_identity`](crate::host_material::host_identity)).
#[must_use]
pub fn spki_identity(certificate_der: &[u8]) -> Option<String> {
    let (_, certificate) = parse_x509_certificate(certificate_der).ok()?;
    let digest: [u8; 32] = Sha256::digest(certificate.public_key().raw).into();
    Some(format!(
        "spki-sha256:{}",
        crate::cert_marker::hex_lower(&digest)
    ))
}

/// Signs `message` with `key` under a scheme the provider can also verify.
/// The scheme's TLS code point and the signature; `None` when the key
/// supports no such scheme or cannot sign.
#[must_use]
pub fn sign(key: &dyn SigningKey, message: &[u8]) -> Option<(u16, Vec<u8>)> {
    let provider = crypto_provider();
    let offered: Vec<SignatureScheme> = provider
        .signature_verification_algorithms
        .mapping
        .iter()
        .map(|(scheme, _)| *scheme)
        .collect();
    let signer = key.choose_scheme(&offered)?;
    let signature = signer.sign(message).ok()?;
    Some((u16::from(signer.scheme()), signature))
}

/// [`sign`] with the private key in `pkcs8_der` (PKCS#8, as `rcgen` and most
/// tools write it).
#[must_use]
pub fn sign_with_pkcs8(pkcs8_der: &[u8], message: &[u8]) -> Option<(u16, Vec<u8>)> {
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        pkcs8_der.to_vec(),
    ));
    let signer = crypto_provider().key_provider.load_private_key(key).ok()?;
    sign(signer.as_ref(), message)
}

/// Whether `signature`, made under the TLS signature scheme `scheme`, is a
/// valid signature of `message` by the key of `certificate_der`. A
/// certificate that cannot be read, a scheme the provider does not verify and
/// a key of another type are all `false`.
#[must_use]
pub fn verify_possession(
    certificate_der: &[u8],
    scheme: u16,
    message: &[u8],
    signature: &[u8],
) -> bool {
    let Ok((_, certificate)) = parse_x509_certificate(certificate_der) else {
        return false;
    };
    let public_key = certificate.public_key().subject_public_key.as_ref();
    let scheme = SignatureScheme::from(scheme);
    let provider = crypto_provider();
    provider
        .signature_verification_algorithms
        .mapping
        .iter()
        .filter(|(candidate, _)| *candidate == scheme)
        .flat_map(|(_, algorithms)| algorithms.iter())
        .any(|algorithm| {
            algorithm
                .verify_signature(public_key, message, signature)
                .is_ok()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    fn identity() -> (Vec<u8>, std::sync::Arc<dyn SigningKey>) {
        let key_pair = KeyPair::generate().unwrap();
        let certificate = CertificateParams::new(vec!["broker.example.internal".to_owned()])
            .unwrap()
            .self_signed(&key_pair)
            .unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
        let signer = crypto_provider()
            .key_provider
            .load_private_key(key)
            .unwrap();
        (certificate.der().to_vec(), signer)
    }

    #[test]
    fn a_signature_verifies_only_for_its_key_message_and_scheme() {
        let (certificate, key) = identity();
        let (other_certificate, _) = identity();
        let (scheme, signature) = sign(key.as_ref(), b"challenge").unwrap();
        assert!(verify_possession(
            &certificate,
            scheme,
            b"challenge",
            &signature
        ));
        assert!(!verify_possession(
            &certificate,
            scheme,
            b"another",
            &signature
        ));
        assert!(!verify_possession(
            &other_certificate,
            scheme,
            b"challenge",
            &signature
        ));
        assert!(!verify_possession(
            &certificate,
            0x0804,
            b"challenge",
            &signature
        ));
        assert!(!verify_possession(
            b"not a certificate",
            scheme,
            b"challenge",
            &signature
        ));
    }
}
