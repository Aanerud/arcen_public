// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Connecting, and the two display recoveries a host can ask for before a
//! session starts (a desktop started without the layout, a host that cannot
//! serve every display). The shell owns the connection and maps each action.

use super::widgets::{
    button_width, paint_connecting_progress, primary_button, secondary_button, text_button,
};
use crate::connection_draft::ConnectionDraft;

/// What the user did on the Connecting screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectingAction {
    None,
    Cancel,
}

/// What the user chose when the host's desktop was started without the
/// requested layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopologyConflictAction {
    None,
    /// Keep the running desktop, on the primary display only.
    Reconnect,
    /// Replace the desktop with one that serves the layout.
    StartFresh,
    Cancel,
}

/// What the user chose when the host cannot serve every display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplaysUnsupportedAction {
    None,
    UsePrimaryOnly,
    Cancel,
}

/// Connecting: the host, the status, a host's hint, and one quiet line
/// when ticked devices are plugged in
/// ([`crate::session_devices::connecting_line`]).
pub fn render_connecting(
    ui: &mut egui::Ui,
    draft: &ConnectionDraft,
    status: &str,
    hint: Option<&str>,
    devices: Option<&str>,
) -> ConnectingAction {
    let mut action = ConnectingAction::None;
    ui.vertical_centered(|ui| {
        ui.add_space(180.0);
        paint_connecting_progress(ui, 24.0);
        ui.add_space(28.0);
        ui.heading(
            egui::RichText::new("Connecting")
                .color(super::theme::colours(ui).text)
                .size(28.0),
        );
        ui.add_space(18.0);
        ui.label(
            egui::RichText::new(draft.connecting_line())
                .color(super::theme::colours(ui).text2)
                .size(17.0),
        );
        ui.add_space(12.0);
        ui.label(
            egui::RichText::new(status)
                .color(super::theme::colours(ui).text2)
                .size(15.0),
        );
        if let Some(devices) = devices {
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(devices)
                    .color(super::theme::colours(ui).text2)
                    .size(15.0),
            );
        }
        if let Some(hint) = hint {
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(hint)
                    .color(super::theme::colours(ui).warning)
                    .size(13.0),
            );
        }
        ui.add_space(36.0);
        let width = button_width(ui, &["Cancel"]);
        if secondary_button(ui, "Cancel", width).clicked() {
            action = ConnectingAction::Cancel;
        }
    });
    action
}

/// Presents the two real recoveries for a host multi-monitor topology
/// conflict; neither is preselected.
pub fn render_topology_conflict(
    ui: &mut egui::Ui,
    draft: &ConnectionDraft,
) -> TopologyConflictAction {
    let mut action = TopologyConflictAction::None;
    ui.vertical_centered(|ui| {
        ui.add_space(150.0);
        ui.heading(
            egui::RichText::new("This desktop was started without your layout")
                .color(super::theme::colours(ui).text)
                .size(26.0),
        );
        ui.add_space(18.0);
        ui.label(
            egui::RichText::new(format!(
                "{} already has a session running that was not set up for your \
                 current display arrangement.",
                draft.display_name(),
            ))
            .color(super::theme::colours(ui).text2)
            .size(16.0),
        );
        ui.add_space(34.0);

        ui.horizontal(|ui| {
            let (reconnect, start_fresh) =
                ("Reconnect to your session", "Start fresh with my layout");
            let width = button_width(ui, &[reconnect, start_fresh]);
            // Centre the pair inside the available width.
            let pair_width = 2.0 * width + super::theme::BUTTON_GAP;
            let indent = ((ui.available_width() - pair_width) / 2.0).max(0.0);
            ui.add_space(indent);
            ui.spacing_mut().item_spacing.x = 0.0;
            if primary_button(ui, reconnect, width).clicked() {
                action = TopologyConflictAction::Reconnect;
            }
            ui.add_space(super::theme::BUTTON_GAP);
            if secondary_button(ui, start_fresh, width).clicked() {
                action = TopologyConflictAction::StartFresh;
            }
        });

        ui.add_space(16.0);
        ui.label(
            egui::RichText::new(
                "Reconnecting keeps your open applications and uses your main display \
                 only. Starting fresh matches your layout and closes them.",
            )
            .color(super::theme::colours(ui).text2)
            .size(13.0),
        );
        ui.add_space(28.0);
        if text_button(ui, "Cancel", false).clicked() {
            action = TopologyConflictAction::Cancel;
        }
    });
    action
}

/// Offers Primary Display Only when a host cannot serve the complete layout.
pub fn render_displays_unsupported(
    ui: &mut egui::Ui,
    draft: &ConnectionDraft,
    status: &str,
) -> DisplaysUnsupportedAction {
    let mut action = DisplaysUnsupportedAction::None;
    ui.vertical_centered(|ui| {
        ui.add_space(150.0);
        ui.heading(
            egui::RichText::new("This host cannot match all active displays")
                .color(super::theme::colours(ui).text)
                .size(26.0),
        );
        ui.add_space(18.0);
        ui.label(
            egui::RichText::new(format!(
                "{} cannot serve your complete current layout.\n\n{}",
                draft.display_name(),
                status,
            ))
            .color(super::theme::colours(ui).text2)
            .size(16.0),
        );
        ui.add_space(34.0);

        let primary_only = "Use Primary Display Only";
        let width = button_width(ui, &[primary_only]);
        if primary_button(ui, primary_only, width).clicked() {
            action = DisplaysUnsupportedAction::UsePrimaryOnly;
        }

        ui.add_space(16.0);
        ui.label(
            egui::RichText::new(
                "For this session only: the next connection asks for your \
                 whole layout again.",
            )
            .color(super::theme::colours(ui).text2)
            .size(13.0),
        );
        ui.add_space(28.0);
        if text_button(ui, "Cancel", false).clicked() {
            action = DisplaysUnsupportedAction::Cancel;
        }
    });
    action
}
