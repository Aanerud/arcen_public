// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! **Test connection**: the panel is shared
//! (`arcen_deck_core::screens::connection_test`); this file runs the test off
//! the UI thread with this Deck's diagnosis.

pub use arcen_deck_core::screens::connection_test::{render, ConnectionTest, ConnectionTestAction};

use crate::transport::diagnose::{deck_label, DiagnoseRequest};

/// Starts testing `host` (which may carry `:port`) on `port`, or on the
/// Pier default when `port` is empty. Repaints `ctx` when done.
#[must_use]
pub fn start(host: &str, port: &str, ctx: &egui::Context) -> ConnectionTest {
    ConnectionTest::start(host, port, deck_label(), |target, slot| {
        let request = DiagnoseRequest::with_remembered_pin(target);
        let repaint = ctx.clone();
        arcen_deck_core::runtime::diagnose::spawn(
            arcen_deck_core::runtime::diagnose::DiagnoseRequest {
                target: request.target,
                pin: request.pin,
            },
            crate::platform_services::services(),
            move |outcome| {
                slot.finish(outcome);
                repaint.request_repaint();
            },
        );
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_address_reports_without_running() {
        let ctx = egui::Context::default();
        let test = start("bad host", "", &ctx);
        assert!(!test.running());
        assert!(test.input_error.is_some());
    }
}
