// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows event log (Application, source `ArcenUsbComponent`): where
//! the component says why it refuses, when no folder of its own can be
//! trusted to hold a log. The installer registers the source with the
//! in-box `EventCreate.exe` message table, whose IDs 1 to 1000 print the
//! text as given.

use arcen_usb_bridge::component_root::EVENT_SOURCE;
use windows::Win32::System::EventLog::{
    DeregisterEventSource, EVENTLOG_ERROR_TYPE, EVENTLOG_INFORMATION_TYPE, EVENTLOG_WARNING_TYPE,
    REPORT_EVENT_TYPE, RegisterEventSourceW, ReportEventW,
};
use windows::core::PCWSTR;

use super::wide;

/// The component's events.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Event {
    /// The service runs refused: its folder is not trusted.
    Refused = 100,
    /// The refused service found its folder trusted and serves now.
    Serving = 101,
    /// The installer repaired the folder, or found nothing to repair.
    Repaired = 200,
    /// The installer did not repair the folder.
    RepairRefused = 201,
    /// The uninstall cleanup ran.
    Uninstalled = 300,
    /// The uninstall cleanup left something behind.
    UninstallLeftovers = 301,
}

impl Event {
    const fn kind(self) -> REPORT_EVENT_TYPE {
        match self {
            Self::Refused | Self::RepairRefused | Self::UninstallLeftovers => EVENTLOG_ERROR_TYPE,
            Self::Uninstalled => EVENTLOG_WARNING_TYPE,
            Self::Serving | Self::Repaired => EVENTLOG_INFORMATION_TYPE,
        }
    }
}

/// Writes one event; a log that cannot be written is not an error worth
/// failing the caller for.
pub(crate) fn write(event: Event, text: &str) {
    let source = wide(EVENT_SOURCE);
    // SAFETY: the local event log, a NUL-terminated source name.
    let Ok(log) = (unsafe { RegisterEventSourceW(PCWSTR::null(), PCWSTR(source.as_ptr())) }) else {
        return;
    };
    // The event log limits one string to 31,839 characters.
    let text: String = text.chars().take(8_000).collect();
    let message = wide(&text);
    let strings = [PCWSTR(message.as_ptr())];
    // SAFETY: a registered source handle and one NUL-terminated string that
    // outlives the call.
    let _ = unsafe {
        ReportEventW(
            log,
            event.kind(),
            0,
            event as u32,
            None,
            0,
            Some(&strings),
            None,
        )
    };
    // SAFETY: the handle came from RegisterEventSourceW.
    let _ = unsafe { DeregisterEventSource(log) };
}
