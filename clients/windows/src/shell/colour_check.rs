// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Colour check on the Windows Deck. The checklist, its wording and its
//! panel are shared (`arcen_media::colour_check`,
//! `arcen_deck_core::screens::colour_check`); this file only gathers what
//! this PC states: the host's hello and the decoded frame's own header from
//! the session, and the display and presentation facts from Windows and the
//! presenter. Nothing here decides a verdict. It never changes a host
//! setting.
//!
//! This Deck does not measure the code values it shows (it cannot read a
//! presented frame back), so the panel offers no Measure or Save pattern and
//! says so in its own section.

use arcen_deck_core::present::PresenterPipeline;
use arcen_deck_core::screens::colour_check::PcDeckFacts;
use arcen_deck_core::session_truth::NegotiatedTruth;
use arcen_media::colour_check::{ColourCheckInput, DeckFacts, Exactness, FrameFacts, HostFacts};
use arcen_media::test_pattern::TestPattern;

use super::output_depth::WindowOutput;
use super::session::{Connection, output_depth_verdict, shown_presenter};
use crate::present::composition::SharedTree;

/// The panel's state for the life of the window.
#[derive(Debug)]
pub(super) struct ColourCheck {
    /// The panel is shown.
    pub open: bool,
    /// A fix reconnected: the panel steps aside for sign-in and comes back
    /// with the new session.
    pub reopen_on_session: bool,
    /// The pattern the panel's selector edits (a PC has none to measure).
    pub pattern: TestPattern,
    /// A one-line notice: copied, saved, applied.
    pub notice: Option<String>,
    /// Why the last connection ended, outside a session.
    pub last_close: Option<String>,
}

impl Default for ColourCheck {
    fn default() -> Self {
        Self {
            open: false,
            reopen_on_session: false,
            pattern: TestPattern::GreyRamp,
            notice: None,
            last_close: None,
        }
    }
}

/// Everything the check reads now: the shared assessment's input and this
/// PC's own rows' facts.
pub(super) fn gather(
    connection: Option<&Connection>,
    tree: &SharedTree,
    output: &WindowOutput,
    hdr_display: bool,
    last_close: Option<&str>,
) -> (ColourCheckInput, PcDeckFacts) {
    let mut facts = PcDeckFacts {
        display_name: output.name.clone(),
        display_pixels: output.pixels,
        refresh_hz: output.refresh_hz,
        scale_percent: output.scale_percent,
        output_bits: output.bits_per_color,
        advanced_colour: output.advanced_color,
        advanced_colour_supported: output.advanced_color_supported,
        ..PcDeckFacts::default()
    };
    let session = connection.map(session_facts);
    let (host, frame) = match &session {
        Some(session) => (session.host.clone(), session.frame.clone()),
        None => (None, None),
    };
    if let Some(presenter) = session.and_then(|session| session.presenter) {
        facts.depth = output_depth_verdict(&presenter, output);
        facts.surface_colour_space = presented_colour_space(&presenter);
    }
    facts.stream = frame.as_ref().map(|frame| {
        (
            u32::try_from(frame.width).unwrap_or(u32::MAX),
            u32::try_from(frame.height).unwrap_or(u32::MAX),
        )
    });
    // The picture as drawn: the one rectangle the video and the pointer use.
    facts.shown = tree
        .lock()
        .ok()
        .and_then(|tree| tree.shown_fit())
        .map(|(fit, _)| (fit.rect.width, fit.rect.height))
        .filter(|_| connection.is_some());
    let input = ColourCheckInput {
        last_close: if host.is_none() {
            last_close.map(str::to_owned)
        } else {
            None
        },
        host,
        frame,
        deck: DeckFacts {
            hdr_display,
            ..DeckFacts::default()
        },
        exactness: Exactness::NotRun,
    };
    (input, facts)
}

/// What the session's media state says, read under its lock and released
/// before any presenter is locked (the media worker takes them in the other
/// order).
struct SessionFacts {
    host: Option<HostFacts>,
    frame: Option<FrameFacts>,
    presenter: Option<std::sync::Arc<std::sync::Mutex<crate::media::WindowSink>>>,
}

fn session_facts(connection: &Connection) -> SessionFacts {
    let state = connection
        .media()
        .shared()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (requested, selection, _) = connection.requested();
    let host = state.server_hello.as_ref().map(|hello| {
        let truth = NegotiatedTruth::from_hello_with_selection(hello, requested, selection, None);
        let mut host = HostFacts::from_hello(
            hello,
            connection.requested_pipeline(),
            requested,
            selection,
            truth.encoder_hardware,
        );
        if let Some(served) = &state.served_pipeline {
            host.apply_served(served);
        }
        host
    });
    let frame = state
        .latest_native_frame_metadata
        .as_ref()
        .map(|metadata| FrameFacts {
            video: metadata.video,
            width: metadata.width,
            height: metadata.height,
            pixel_format: metadata.pixel_format.clone(),
        });
    SessionFacts {
        host,
        frame,
        presenter: shown_presenter(&state),
    }
}

/// The colour space the presenter that shows the picture tagged its surface
/// with (a ten-bit contract only: an eight-bit one keeps a plain surface).
fn presented_colour_space(
    presenter: &std::sync::Mutex<crate::media::WindowSink>,
) -> Option<String> {
    use arcen_deck_core::present::VideoPresenterSink;
    let sink = presenter
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (sink.pipeline() == PresenterPipeline::TenBit)
        .then(|| sink.colour_state())
        .flatten()
        .and_then(|colour| colour.colour_space)
}
