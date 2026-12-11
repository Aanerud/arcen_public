// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows half of the service: `SetupAPI`, trust, `WinUSB`, the pipe and
//! the service control manager. Everything decided is shared
//! (`arcen_usb_bridge::{winusb_package, component_session, component_ipc}`).
//!
//! This module is the crate's only FFI; every `unsafe` block names what it
//! relies on.
#![allow(unsafe_code)]

pub(crate) mod at;
pub(crate) mod claim;
pub(crate) mod common;
pub(crate) mod devices;
pub(crate) mod eventlog;
pub(crate) mod pipe;
pub(crate) mod repair;
pub(crate) mod runtime;
pub(crate) mod scm;
pub(crate) mod signer;
pub(crate) mod trust;
pub(crate) mod winusb;

pub(crate) use common::{from_wide, secure_component_root, system_root, wide};

/// The name of the leftover list `uninstall` leaves in `ProgramData\Arcen`
/// when it fails, and only when that folder is trusted (SYSTEM writes the
/// list); otherwise the event log alone carries it.
pub(crate) const UNINSTALL_REPORT: &str = "usb-component-uninstall.txt";
