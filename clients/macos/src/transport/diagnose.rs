// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The connection test behind `arcen-deck diagnose` and **Test connection**:
//! moved to [`arcen_deck_core::runtime::diagnose`], which both Decks share.
//! This file only supplies what is this Mac's own: its remembered
//! identities, its build line and its services.

use arcen_session::connection_diagnostics::{DiagnosticReport, DiagnosticTarget};
use arcen_transport::tls::TlsPin;

pub use arcen_deck_core::runtime::diagnose::{PinOrigin, HANDSHAKE_TIMEOUT, RESOLVE_TIMEOUT};

/// What to test.
#[derive(Debug, Clone)]
pub struct DiagnoseRequest {
    pub target: DiagnosticTarget,
    pub pin: Option<(TlsPin, PinOrigin)>,
}

impl DiagnoseRequest {
    /// Tests `target`, expecting the identity this Deck remembers for it.
    #[must_use]
    pub fn with_remembered_pin(target: DiagnosticTarget) -> Self {
        let pin = remembered_pin(&target).map(|pin| (pin, PinOrigin::Remembered));
        Self { target, pin }
    }
}

/// The identity this Deck remembers for `target`, keyed as the Deck keys it.
#[must_use]
pub fn remembered_pin(target: &DiagnosticTarget) -> Option<TlsPin> {
    let path = crate::ui::app::trusted_pins_path()?;
    arcen_deck_core::runtime::diagnose::remembered_pin(
        target,
        &crate::ui::trusted_pins::load(&path),
    )
}

/// One line naming this Deck build, for the report header.
#[must_use]
pub fn deck_label() -> String {
    arcen_deck_core::runtime::diagnose::deck_label(&*crate::platform_services::services())
}

/// Runs every step and assesses the result.
pub async fn run(request: DiagnoseRequest) -> DiagnosticReport {
    arcen_deck_core::runtime::diagnose::run(
        arcen_deck_core::runtime::diagnose::DiagnoseRequest {
            target: request.target,
            pin: request.pin,
        },
        crate::platform_services::services(),
    )
    .await
}
