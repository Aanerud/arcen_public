// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The session-truth badge over the picture with the fonts this Deck really
//! draws with (the shared crate's own tests have no fonts): a host's long
//! downgrade reason wraps inside the badge, and the badge stays inside the
//! picture.

use arcen_deck_core::screens::statistics::{paint_truth_badge, truth_badge_overflow};
use arcen_deck_core::screens::theme;
use arcen_deck_core::session_truth::{served_pipeline_degradation_summary, NegotiatedTruth};
use arcen_protocol::messages::{
    ServedPipelineMsg, ServedStreamPipeline, ServerHelloMsg, StreamPipeline, VideoSelectionIntent,
    HDR_DISPLAY_UNSUPPORTED_DETAIL,
};

struct PaintedBadge {
    badge: egui::Rect,
    text: egui::Rect,
    rows: Vec<String>,
    elided: bool,
}

fn paint(picture: egui::Rect, pipeline_degradation: String) -> PaintedBadge {
    let hello: ServerHelloMsg =
        serde_json::from_str(r#"{"type":"server_hello","codec":"h265"}"#).expect("hello");
    let mut truth = NegotiatedTruth::from_hello_with_selection(
        &hello,
        arcen_media::VideoConfiguration::grading_reference(),
        VideoSelectionIntent::Exact,
        None,
    );
    truth.pipeline_degradation = Some(pipeline_degradation);
    let ctx = egui::Context::default();
    theme::apply(&ctx);
    // Fonts set before a pass are in use from that pass on.
    let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
    let mut badge = None;
    let output = ctx.run_ui(egui::RawInput::default(), |ui| {
        badge = paint_truth_badge(ui, picture, &truth, Some(true));
    });
    let texts: Vec<_> = output
        .shapes
        .into_iter()
        .filter_map(|clipped| match clipped.shape {
            egui::Shape::Text(text) => Some((text.visual_bounding_rect(), text.galley)),
            _ => None,
        })
        .collect();
    let [(text, galley)] = texts.as_slice() else {
        panic!("one text shape, got {}", texts.len());
    };
    PaintedBadge {
        badge: badge.expect("a degraded session shows the badge"),
        text: *text,
        rows: galley.rows.iter().map(|row| row.row.text()).collect(),
        elided: galley.elided,
    }
}

fn hdr_served_as_grading() -> String {
    let served = ServedPipelineMsg::new(
        ServedStreamPipeline::Grading,
        "hardware",
        Some("hdr_display_unsupported".to_string()),
    )
    .with_detail(HDR_DISPLAY_UNSUPPORTED_DETAIL);
    served_pipeline_degradation_summary(Some(&StreamPipeline::Hdr), Some(&served))
        .expect("a downgrade")
}

#[test]
fn a_long_downgrade_reason_wraps_inside_the_badge() {
    let picture = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
    let painted = paint(picture, hdr_served_as_grading());
    assert!(
        painted.rows.len() > 1,
        "the reason wraps: {:?}",
        painted.rows
    );
    assert!(!painted.elided, "a 1280-point picture has room for it all");
    assert!(
        painted.badge.contains_rect(painted.text),
        "{:?} spills out of {:?}",
        painted.text,
        painted.badge
    );
    assert!(picture.contains_rect(painted.badge));
    assert!(painted.rows.concat().contains("(hdr_display_unsupported)"));
    assert!(truth_badge_overflow(picture, Some(painted.badge)) > 0.0);
}

#[test]
fn a_narrow_picture_shortens_the_badge_but_keeps_the_reason() {
    let picture = egui::Rect::from_min_size(egui::pos2(40.0, 30.0), egui::vec2(320.0, 240.0));
    let painted = paint(picture, hdr_served_as_grading());
    assert!(painted.elided, "{:?}", painted.rows);
    assert!(
        painted.badge.contains_rect(painted.text),
        "{:?} spills out of {:?}",
        painted.text,
        painted.badge
    );
    assert!(picture.contains_rect(painted.badge));
    assert!(painted.rows.concat().contains("hdr_display_unsupported"));
}

#[test]
fn a_short_downgrade_keeps_the_one_line_badge_where_it_was() {
    let picture = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
    let painted = paint(
        picture,
        "PIPELINE DEGRADED: requested hdr, host served grading".to_owned(),
    );
    assert_eq!(painted.rows.len(), 1);
    assert!(painted.badge.contains_rect(painted.text));
    assert_eq!(truth_badge_overflow(picture, Some(painted.badge)), 0.0);
}
