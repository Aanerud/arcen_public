// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! `arcen-pier diagnose displays [--json]`: the console's displays as the
//! Pier reads them before and after a Deck (shared `display_truth`, ADR 0025
//! §14). Read-only; run as root on the host, like the Pier. It reads the
//! console's desktop in front: an X11 desktop through `RandR`, a GNOME
//! Wayland desktop from its own compositor (Mutter's `DisplayConfig`, asked
//! as the account once the compositor is proved its own), the same way the
//! Pier reads a joined Wayland session before and after a Deck. Observing
//! changes nothing of either.

use std::process::ExitCode;

use arcen_outputs::display_truth::{parse_diagnose, DiagnoseRequest, DisplayTruth, DIAGNOSE_USAGE};

/// Runs the command; `args` follow `diagnose`.
#[must_use]
pub fn diagnose_main(args: &[String]) -> ExitCode {
    let json = match parse_diagnose(args) {
        Ok(DiagnoseRequest::Displays { json }) => json,
        Ok(DiagnoseRequest::Help) => {
            println!("USAGE: {DIAGNOSE_USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("{error}\nUSAGE: {DIAGNOSE_USAGE}");
            return ExitCode::from(2);
        }
    };
    let truth = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())
        .and_then(|runtime| runtime.block_on(console_displays()));
    match truth {
        Ok(truth) => {
            print!("{}", truth.render(json));
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("diagnose displays: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The displays of the console's desktop in front, and only it. A Wayland
/// desktop in front is answered by its reading or its error: neither the X11
/// reader nor another session's state stands in for it. Otherwise the X11
/// reader goes first as before, and the Wayland reader only says what is in
/// front (it reads no other account's session in its place).
async fn console_displays() -> Result<DisplayTruth, String> {
    use super::{console_layout, console_wayland};
    if console_wayland::wayland_in_front().await {
        return console_wayland::console_truth().await;
    }
    match console_layout::console_truth().await {
        Ok(truth) => Ok(truth),
        Err(x11) => console_wayland::console_truth()
            .await
            .map_err(|wayland| format!("X11: {x11}; Wayland: {wayland}")),
    }
}
