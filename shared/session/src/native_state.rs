// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The native state of a Pier's bound login session, as one portable report
//! (ADR 0037): what an agent that watches the operating system tells the
//! service that owns the connection, so a share ends on a lock or a sign-out
//! independently of the connection's own life.
//!
//! The report is a JSON text of type `native_state`. The agent sends one
//! [`NativeStateReport::initial`] report before the service admits a share
//! start, and a new one on every change. A lock is also a rising
//! [`NativeStateReport::lock_epoch`]: a sample that only looks at "locked now"
//! can miss a complete lock and unlock; the epoch cannot be missed.
//! [`ShareSession::apply_native_state`](crate::share_driver::ShareSession::apply_native_state)
//! is the one consumer.

use serde::{Deserialize, Serialize};

/// The `type` of a [`NativeStateReport`].
pub const NATIVE_STATE: &str = "native_state";

/// What the agent observed of the bound login session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeStateReport {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// The session's desktop is locked now.
    pub locked: bool,
    /// The login session was signed out.
    pub signed_out: bool,
    /// The first report of an attachment: it sets the state and ends nothing.
    pub initial: bool,
    /// Counts locks since the session was bound; a rise is a lock even when
    /// the desktop is unlocked again by the time of the report.
    pub lock_epoch: u64,
}

impl NativeStateReport {
    /// A report.
    #[must_use]
    pub fn new(locked: bool, signed_out: bool, initial: bool, lock_epoch: u64) -> Self {
        Self {
            msg_type: NATIVE_STATE.to_owned(),
            locked,
            signed_out,
            initial,
            lock_epoch,
        }
    }

    /// The text to send.
    #[must_use]
    pub fn to_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Reads a text as a report; `None` for anything else.
    #[must_use]
    pub fn read(text: &str) -> Option<Self> {
        let report: Self = serde_json::from_str(text).ok()?;
        (report.msg_type == NATIVE_STATE).then_some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_round_trips_with_its_wire_name() {
        let report = NativeStateReport::new(true, false, false, 3);
        let text = report.to_text();
        assert_eq!(
            text,
            r#"{"type":"native_state","locked":true,"signed_out":false,"initial":false,"lock_epoch":3}"#
        );
        assert_eq!(NativeStateReport::read(&text), Some(report));
        assert_eq!(NativeStateReport::read(r#"{"type":"status"}"#), None);
        assert_eq!(NativeStateReport::read("not json"), None);
    }
}
