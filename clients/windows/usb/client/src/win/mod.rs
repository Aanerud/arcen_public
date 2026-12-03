// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Win32 half of the Deck's component client: the service control
//! manager, the HID device scan, elevation and the pipe. Everything decided
//! is in the crate root or shared (`arcen_usb_bridge`).
//!
//! This module is the crate's only FFI; every `unsafe` block names what it
//! relies on.
#![allow(unsafe_code)]

pub(crate) mod devices;
pub(crate) mod elevate;
pub(crate) mod pipe;
pub(crate) mod scm;

use std::path::PathBuf;
use std::time::Duration;

use arcen_usb_bridge::NativeComponentFacts;
use arcen_usb_bridge::winusb_package::{TabletModel, TabletPreparation};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::ApplicationInstallationAndServicing::{
    MsiEnumRelatedProductsW, MsiGetProductInfoW,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::core::PCWSTR;

use crate::NativeComponentAction;

/// The prepare tool, installed beside the service.
const PREPARE_TOOL: &str = "arcen-usb-prepare.exe";
/// How long an elevated prepare may take, the approval prompt included.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(120);
/// How long adding USB support may take, the approval prompt included.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn from_wide(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// A kernel handle, closed on drop.
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: owned and closed once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// `CurrentBuildNumber`; `RtlGetVersion` would need the WDK bindings and
/// `GetVersionEx` lies to an unmanifested process.
fn build_number() -> Option<u32> {
    let key = wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let value = wide("CurrentBuildNumber");
    let mut buffer = [0_u16; 32];
    let mut size = u32::try_from(size_of_val(&buffer)).ok()?;
    // SAFETY: reads one REG_SZ into a buffer of `size` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&raw mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    from_wide(&buffer).trim().parse().ok()
}

/// `%ProgramData%\Arcen\USB\packages`: readable by users, written only by
/// `arcen-usb-prepare` (elevated) and the service.
fn packages_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
        .join("Arcen")
        .join("USB")
        .join("packages")
}

fn prepared_models() -> Vec<TabletModel> {
    let Ok(entries) = std::fs::read_dir(packages_dir()) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| TabletModel::from_package_name(&entry.file_name().to_string_lossy()))
        .collect()
}

fn tablet() -> TabletPreparation {
    TabletPreparation::assess(&devices::attached_tablets(), &prepared_models())
}

pub(crate) fn usb_devices() -> Vec<arcen_deck_core::hid_devices::AttachedDevice> {
    let prepared = prepared_models();
    let mut devices =
        arcen_deck_core::hid_devices::devices_from_collections(&devices::scanned_collections());
    for device in &mut devices {
        let model = TabletModel {
            vendor_id: device.vendor_id,
            product_id: device.product_id,
        };
        device.needs_preparing = !prepared.contains(&model);
    }
    devices
}

pub(crate) fn native_usb_system() -> arcen_usb_bridge::NativeUsbSystem {
    arcen_usb_bridge::windows_native_usb(build_number(), cfg!(target_arch = "x86_64"))
}

pub(crate) fn facts() -> NativeComponentFacts {
    crate::facts_from(native_usb_system(), scm::service_facts(), &tablet())
}

pub(crate) fn run_action(action: NativeComponentAction) -> Result<(), String> {
    match action {
        NativeComponentAction::Install => install(),
        NativeComponentAction::Start => scm::start(),
        NativeComponentAction::Prepare => prepare(),
        other => crate::nothing_to_do(other),
    }
}

/// Adds the Deck MSI's USB support feature to the installed Deck: Windows
/// Installer, elevated with one administrator approval, from the installer
/// the Deck was set up with. A Deck that no MSI installed (a developer
/// build) opens the release page instead.
fn install() -> Result<(), String> {
    let Some(product) = installed_deck() else {
        return elevate::open(&format!(
            "{}/releases/latest",
            arcen_deck_core::about::SOURCE_URL
        ));
    };
    let parameters = crate::add_usb_support_parameters(&product)?;
    // Windows Installer would ask for the package only after the approval,
    // then fail with 1603; say it before asking for an administrator.
    if let Some(package) = last_used_package(&product)
        && !package.is_file()
    {
        return Err(crate::INSTALLER_GONE.to_owned());
    }
    let code = elevate::run_elevated(
        &system_directory()?.join("msiexec.exe"),
        &parameters,
        INSTALL_TIMEOUT,
    )?;
    crate::add_usb_support_outcome(code)
}

/// The product code of the installed Arcen Deck, found by its `UpgradeCode`.
fn installed_deck() -> Option<String> {
    let upgrade_code = wide(crate::DECK_UPGRADE_CODE);
    let mut product = [0_u16; 39];
    // SAFETY: a NUL-terminated upgrade code and a 39-character buffer, the
    // size the API requires for a product code.
    let status = unsafe {
        MsiEnumRelatedProductsW(
            PCWSTR(upgrade_code.as_ptr()),
            0,
            0,
            windows::core::PWSTR(product.as_mut_ptr()),
        )
    };
    (status == 0).then(|| from_wide(&product))
}

/// The installer file Windows Installer would use first to add a feature:
/// the product's last used source folder and its package name. `None` when
/// that source is not a folder (or cannot be read): Windows then decides.
fn last_used_package(product: &str) -> Option<PathBuf> {
    let folder = crate::last_used_source_folder(&product_info(product, "LastUsedSource")?)?;
    Some(folder.join(product_info(product, "PackageName")?))
}

fn product_info(product: &str, property: &str) -> Option<String> {
    let product = wide(product);
    let property = wide(property);
    let mut buffer = vec![0_u16; 1024];
    let mut length = u32::try_from(buffer.len()).unwrap_or(0);
    // SAFETY: NUL-terminated strings and a buffer of `length` characters.
    let status = unsafe {
        MsiGetProductInfoW(
            PCWSTR(product.as_ptr()),
            PCWSTR(property.as_ptr()),
            windows::core::PWSTR(buffer.as_mut_ptr()),
            Some(&raw mut length),
        )
    };
    (status == 0).then(|| from_wide(&buffer))
}

/// `%SystemRoot%\System32`, from the system rather than the environment.
fn system_directory() -> Result<PathBuf, String> {
    let mut buffer = [0_u16; 260];
    // SAFETY: fills at most the buffer's length.
    let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if length == 0 || length >= buffer.len() {
        return Err("the Windows system folder could not be found".to_owned());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(&buffer[..length])))
}

/// Runs the installed prepare tool for the attached tablet, elevated.
fn prepare() -> Result<(), String> {
    let instance = match tablet() {
        TabletPreparation::NeedsPreparing { instance_id } => instance_id,
        TabletPreparation::Prepared { .. } => return Ok(()),
        TabletPreparation::NoTablet => {
            return Err("Connect the tablet to this PC, then prepare it.".to_owned());
        }
    };
    prepare_instance(&instance)
}

/// Runs the installed prepare tool for the attached USB device whose
/// instance ID is `instance` (the device list's key), elevated: one
/// administrator approval, the same for a tablet and any other device.
pub(crate) fn prepare_instance(instance: &str) -> Result<(), String> {
    let listed = devices::scanned_collections()
        .iter()
        .any(|collection| collection.key.eq_ignore_ascii_case(instance));
    if !listed {
        return Err("Connect the device to this PC, then prepare it.".to_owned());
    }
    if prepared_models().contains(
        &TabletModel::from_device_id(instance).ok_or("the device's ID names no USB model")?,
    ) {
        return Ok(());
    }
    let parameters = crate::prepare_parameters(instance)?;
    let tool = scm::service_directory()?.join(PREPARE_TOOL);
    if !tool.is_file() {
        return Err(format!(
            "{PREPARE_TOOL} is missing beside the Arcen USB component; repair the component"
        ));
    }
    match elevate::run_elevated(&tool, &parameters, PREPARE_TIMEOUT)? {
        0 => Ok(()),
        code => Err(format!(
            "Preparing the tablet failed (exit code {code}). Run {} {parameters} from an \
             administrator prompt to see why.",
            tool.display()
        )),
    }
}
