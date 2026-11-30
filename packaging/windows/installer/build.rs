// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let pier = required_payload("ARCEN_INSTALLER_PIER_EXE", "verified arcen-pier.exe");
    let cp = required_payload(
        "ARCEN_INSTALLER_CP_DLL",
        "matching arcen_credential_provider.dll",
    );
    println!("cargo:rerun-if-env-changed=ARCEN_INSTALLER_PIER_EXE");
    println!("cargo:rerun-if-env-changed=ARCEN_INSTALLER_CP_DLL");
    println!("cargo:rerun-if-changed={}", pier.display());
    println!("cargo:rerun-if-changed={}", cp.display());
    println!("cargo:rustc-env=ARCEN_EMBED_PIER_EXE={}", pier.display());
    println!("cargo:rustc-env=ARCEN_EMBED_CP_DLL={}", cp.display());
    usbip_win2();
}

/// The pinned usbip-win2 installer (`packaging/windows/usbip-win2/pin.toml`),
/// embedded after its size and SHA-256 match the pin. `none` builds an
/// installer without it, which says so when it runs.
fn usbip_win2() {
    println!("cargo::rustc-check-cfg=cfg(usbip_win2_embedded)");
    println!("cargo:rerun-if-env-changed=ARCEN_INSTALLER_USBIP_WIN2");
    let pin_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../usbip-win2/pin.toml");
    println!("cargo:rerun-if-changed={}", pin_path.display());
    let pin = fs::read_to_string(&pin_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", pin_path.display()));
    let value = |key: &str| {
        pin.lines()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| name.trim() == key)
            .map(|(_, value)| value.trim().trim_matches('"').to_owned())
            .unwrap_or_else(|| panic!("{} has no {key}", pin_path.display()))
    };
    let (version, asset, sha256, size) = (
        value("version"),
        value("asset"),
        value("sha256").to_ascii_lowercase(),
        value("size"),
    );
    println!("cargo:rustc-env=ARCEN_USBIP_WIN2_VERSION={version}");
    println!("cargo:rustc-env=ARCEN_USBIP_WIN2_ASSET={asset}");
    println!("cargo:rustc-env=ARCEN_USBIP_WIN2_SHA256={sha256}");
    let configured = std::env::var("ARCEN_INSTALLER_USBIP_WIN2").unwrap_or_else(|_| {
        panic!(
            "ARCEN_INSTALLER_USBIP_WIN2 must name the verified {asset} \
             (packaging/windows/usbip-win2/fetch.ps1 prints it; hosts/windows/build.cmd runs it), \
             or be `none` to build an installer without USB device forwarding's driver"
        )
    });
    if configured == "none" {
        println!("cargo:warning=building install-arcen-pier.exe without usbip-win2");
        return;
    }
    let path = fs::canonicalize(&configured)
        .unwrap_or_else(|error| panic!("resolve ARCEN_INSTALLER_USBIP_WIN2 {configured}: {error}"));
    let bytes = fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    assert_eq!(
        bytes.len().to_string(),
        size,
        "{} is not the pinned usbip-win2 installer (size)",
        path.display()
    );
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(
        digest,
        sha256,
        "{} is not the pinned usbip-win2 installer (SHA-256)",
        path.display()
    );
    println!("cargo:rerun-if-changed={}", path.display());
    println!("cargo:rustc-env=ARCEN_EMBED_USBIP_WIN2={}", path.display());
    println!("cargo:rustc-cfg=usbip_win2_embedded");
}

fn required_payload(variable: &str, description: &str) -> PathBuf {
    let value = std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            panic!(
                "{variable} must name the {description}; build through hosts/windows/build.cmd or set the path explicitly"
            )
        });
    let path = PathBuf::from(value);
    let path = fs::canonicalize(&path)
        .unwrap_or_else(|error| panic!("resolve {variable} path {}: {error}", path.display()));
    assert!(
        path.is_file(),
        "{variable} must name a file, got {}",
        path.display()
    );
    path
}
