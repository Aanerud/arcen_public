// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Linux Pier's paired peers (ADR 0033): where the file lives and the
//! administrator command. Every rule is `arcen_session::paired_status`; this
//! only says where the file is (beside the certificate) and whose identity
//! it is bound to (the served key's).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use arcen_session::paired_status::{run_admin, FileStore, PairedPeerBook};

const DEFAULT_DIRECTORY: &str = "/etc/arcen";

/// The book of the Pier serving `certificate`, for the identity of the key
/// it serves.
pub(crate) fn book_for(certificate: &Path, identity: &str) -> Option<PairedPeerBook<FileStore>> {
    Some(PairedPeerBook::in_directory(
        certificate.parent()?,
        identity,
    ))
}

/// `arcen-pier paired-peers [--directory <DIR>] list | revoke <id> | revoke-all`.
pub fn main(args: &[String]) -> ExitCode {
    match run(args) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("paired-peers: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<String, String> {
    let (directory, rest) = match args {
        [flag, value, rest @ ..] if flag == "--directory" => (PathBuf::from(value), rest),
        rest => (PathBuf::from(DEFAULT_DIRECTORY), rest),
    };
    let paths = arcen_transport::cert_store::MaterialPaths::in_directory(&directory);
    let config = crate::cli::Config {
        tls_cert: Some(paths.certificate.clone()),
        tls_key: Some(paths.key),
        ..crate::cli::Config::default()
    };
    let source = crate::net::tls::source_from_config(&config)
        .ok_or_else(|| "no certificate material".to_owned())?;
    let identity = crate::net::tls::load(source)
        .and_then(|material| material.host_identity())
        .map_err(|error| format!("the Pier's certificate cannot be read: {error}"))?;
    let book = book_for(&paths.certificate, identity.as_str())
        .ok_or_else(|| "no certificate directory".to_owned())?;
    run_admin(&book, rest, arcen_session::paired_status::epoch_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_sits_beside_the_certificate() {
        let book = book_for(Path::new("/etc/arcen/host.crt"), "spki-sha256:aa");
        assert!(book.is_some());
        assert!(book_for(Path::new("host.crt"), "x").is_some());
        assert!(book_for(Path::new("/"), "x").is_none());
    }
}
