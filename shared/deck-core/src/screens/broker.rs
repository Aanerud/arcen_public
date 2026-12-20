// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The machine list a signed-in broker shows on its Home card (ADR 0034):
//! one row per machine with a status dot, its name, the status in words and
//! a Connect button, and Sign out under the list.

use arcen_protocol::broker::{BrokerMachine, BrokerMachineStatus};

use super::{theme, widgets};

/// What the list asks Home to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerListAction {
    /// Open the machine with this broker id.
    Open(String),
    /// Sign out of the broker.
    SignOut,
}

/// The status in words, beside its dot: a colour alone is not an answer.
#[must_use]
pub const fn status_words(status: BrokerMachineStatus) -> &'static str {
    match status {
        BrokerMachineStatus::Ready => "Ready",
        BrokerMachineStatus::InUse => "In use",
        BrokerMachineStatus::Unreachable => "Unreachable",
    }
}

/// The dot's colour: green ready, yellow in use, red unreachable.
#[must_use]
pub fn status_dot(colours: &theme::Palette, status: BrokerMachineStatus) -> egui::Color32 {
    match status {
        BrokerMachineStatus::Ready => colours.success,
        BrokerMachineStatus::InUse => colours.warning,
        BrokerMachineStatus::Unreachable => colours.error,
    }
}

/// Words under an empty list.
pub const NO_MACHINES: &str = "No machines are available to you.";
/// Words over a list the Deck is trying to refresh.
pub const RECONNECTING: &str = "Broker unreachable, retrying\u{2026}";

/// Draws the list. `offline` greys every Connect: the broker cannot be
/// reached, so a machine cannot be opened through it either.
pub fn render(
    ui: &mut egui::Ui,
    machines: &[BrokerMachine],
    offline: bool,
    width: f32,
) -> Option<BrokerListAction> {
    let colours = theme::colours(ui);
    let mut action = None;
    if offline {
        ui.label(
            egui::RichText::new(RECONNECTING)
                .color(colours.warning)
                .size(theme::TEXT_LABEL),
        );
        ui.add_space(theme::FIELD_TO_LABEL);
    }
    if machines.is_empty() {
        ui.label(
            egui::RichText::new(NO_MACHINES)
                .color(colours.text2)
                .size(theme::TEXT_BODY),
        );
    }
    let button = widgets::button_width(ui, &["Connect"]);
    for machine in machines {
        ui.horizontal(|ui| {
            ui.set_height(theme::CONTROL_HEIGHT);
            let (dot, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
            ui.painter().circle_filled(
                dot.center(),
                5.0,
                if offline {
                    colours.text2
                } else {
                    status_dot(&colours, machine.status)
                },
            );
            ui.add_space(8.0);
            let text_width =
                (width - 12.0 - 8.0 - button - ui.spacing().item_spacing.x * 2.0).max(40.0);
            ui.allocate_ui(egui::vec2(text_width, theme::CONTROL_HEIGHT), |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&machine.name)
                                .color(colours.text)
                                .size(theme::TEXT_BODY),
                        )
                        .truncate(),
                    );
                    ui.label(
                        egui::RichText::new(status_words(machine.status))
                            .color(colours.text2)
                            .size(theme::TEXT_LABEL),
                    );
                });
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let enabled = machine.status.can_connect() && !offline;
                let response = ui
                    .add_enabled_ui(enabled, |ui| {
                        widgets::secondary_button(ui, "Connect", button)
                    })
                    .inner;
                if response.clicked() {
                    action = Some(BrokerListAction::Open(machine.id.clone()));
                }
            });
        });
        ui.add_space(theme::FIELD_TO_LABEL);
    }
    ui.add_space(theme::GROUP_GAP);
    ui.vertical_centered(|ui| {
        if widgets::text_button(ui, "Sign out", false).clicked() {
            action = Some(BrokerListAction::SignOut);
        }
    });
    action
}
