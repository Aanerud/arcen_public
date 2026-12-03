// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The compact stream-statistics overlay (P2-4): path, delivery, contract,
//! dynamic range and lossless-refinement coverage in three short lines.
//!
//! Portable formatting only; a Deck paints the lines. Every value comes
//! from what the Pier reported (`PathQualityMsg`, the hello's active colour
//! axes) or what the Deck measured (presented frames, refinement state);
//! nothing is guessed, and an unreported axis reads as unknown.

use crate::colour_check::ColourAxes;
use crate::{BitDepth, ChromaSubsampling, ColorPrimaries, TransferCharacteristics, VideoCodec};
use arcen_protocol::messages::{MonitorRateMsg, PathQualityMsg};

/// Inputs of [`stats_overlay_lines`].
#[derive(Debug, Clone, Copy, Default)]
pub struct StatsOverlayInputs<'a> {
    /// The Pier's latest path measurement.
    pub path: Option<&'a PathQualityMsg>,
    /// Frames the Deck presented per second.
    pub presented_fps: f64,
    /// The stream's frame-rate ceiling, when known.
    pub max_fps: u32,
    /// The colour axes the Pier says it serves.
    pub axes: Option<&'a ColourAxes>,
    /// The served pipeline's label (`Auto`, `Speed`, `Grading`, `HDR`).
    pub pipeline: Option<&'a str>,
    /// Exact still image status line (`Exact: …`, scoped wording, ADR 0016 R4).
    pub refine: Option<&'a str>,
    /// The serving encoder backend's wire token, shown by its display name
    /// with its maturity label (`Media Foundation hardware (Alpha)`).
    pub encoder: Option<&'a str>,
}

/// `SDR` or `HDR` from the transfer: bit depth never implies HDR.
#[must_use]
pub fn dynamic_range_label(transfer: Option<TransferCharacteristics>) -> &'static str {
    match transfer {
        Some(TransferCharacteristics::Pq) => "HDR PQ",
        Some(TransferCharacteristics::Hlg) => "HDR HLG",
        Some(TransferCharacteristics::Bt709) => "SDR BT.709",
        Some(TransferCharacteristics::Srgb) => "SDR sRGB",
        None => "range unknown",
    }
}

fn codec_label(codec: Option<VideoCodec>) -> &'static str {
    match codec {
        Some(VideoCodec::H264) => "H.264",
        Some(VideoCodec::H265) => "HEVC",
        Some(VideoCodec::Av1) => "AV1",
        Some(VideoCodec::Vp9) => "VP9",
        Some(VideoCodec::Jpeg) => "JPEG",
        None => "codec ?",
    }
}

fn chroma_label(chroma: Option<ChromaSubsampling>) -> &'static str {
    match chroma {
        Some(ChromaSubsampling::Yuv420) => "4:2:0",
        Some(ChromaSubsampling::Yuv422) => "4:2:2",
        Some(ChromaSubsampling::Yuv444) => "4:4:4",
        None => "chroma ?",
    }
}

fn depth_label(depth: Option<BitDepth>) -> String {
    depth.map_or_else(
        || "depth ?".to_string(),
        |depth| format!("{}-bit", depth.bits()),
    )
}

fn primaries_label(primaries: Option<ColorPrimaries>) -> &'static str {
    match primaries {
        Some(ColorPrimaries::Bt709) => "BT.709",
        Some(ColorPrimaries::Bt2020) => "BT.2020",
        Some(ColorPrimaries::DisplayP3) => "P3",
        None => "primaries ?",
    }
}

/// Three lines: path, stream contract, lossless refinement.
#[must_use]
pub fn stats_overlay_lines(inputs: &StatsOverlayInputs<'_>) -> [String; 3] {
    let path = inputs.path.map_or_else(
        || "RTT - · loss - · path not reported".to_string(),
        |path| {
            let loss = path.loss_permille().map_or_else(
                || "-".to_string(),
                |permille| format!("{}.{}%", permille / 10, permille % 10),
            );
            let rate = path.wire_bps().map_or_else(
                || "-".to_string(),
                |bps| format!("{}.{} Mbit/s", bps / 1_000_000, (bps % 1_000_000) / 100_000),
            );
            format!(
                "RTT {} ms (min {}) · loss {loss} · {rate}",
                path.rtt_us / 1000,
                path.min_rtt_us / 1000
            )
        },
    );
    let fps = if inputs.max_fps > 0 {
        format!("{:.1}/{} fps", inputs.presented_fps, inputs.max_fps)
    } else {
        format!("{:.1} fps", inputs.presented_fps)
    };
    let axes = inputs.axes.copied().unwrap_or_default();
    let mut stream = format!(
        "{fps} · {} {} {} · {} · {} · {} primaries",
        codec_label(axes.codec),
        chroma_label(axes.chroma),
        depth_label(axes.bit_depth),
        inputs.pipeline.unwrap_or("pipeline ?"),
        dynamic_range_label(axes.transfer),
        primaries_label(axes.primaries),
    );
    if let Some(encoder) = inputs.encoder.filter(|token| !token.is_empty()) {
        stream.push_str(" · ");
        stream.push_str(&crate::video::encoder_backend_display_name(encoder));
    }
    let refine = inputs
        .refine
        .unwrap_or("Exact: not offered by this host")
        .to_owned();
    [path, stream, refine]
}

/// The Pier's per-display rates of a multi-monitor session, one entry per
/// display ("Host displays: 1 60 fps (up to 60) · 2 41 fps (up to 60)
/// limited by the host keeping up"), each limited one with its reason;
/// `None` without per-display rates. A Pier sends on change, so a sent rate
/// is never shown as a fraction of the served one: a still display's
/// `1 fps (up to 60)` is healthy, and only a limited display says it is not.
#[must_use]
pub fn host_display_rates_line(monitors: &[MonitorRateMsg]) -> Option<String> {
    if monitors.is_empty() {
        return None;
    }
    let entries = monitors
        .iter()
        .map(|monitor| {
            let rate = format!(
                "{} {:.0} fps (up to {})",
                monitor.session_monitor_id, monitor.fps_actual, monitor.fps_target
            );
            match monitor.limited_by_token() {
                Some(token) => format!(
                    "{rate} limited by {}",
                    crate::video::FrameRateBasis::from_token(token)
                        .map_or(token, |basis| basis.describe())
                ),
                None => rate,
            }
        })
        .collect::<Vec<_>>();
    Some(format!("Host displays: {}", entries.join(" · ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_the_host_cannot_keep_up_with_names_its_reason() {
        let line = host_display_rates_line(&[
            MonitorRateMsg {
                session_monitor_id: 1,
                fps_target: 60,
                fps_actual: 59.6,
                limited_by: None,
            },
            MonitorRateMsg {
                session_monitor_id: 2,
                fps_target: 60,
                fps_actual: 41.0,
                limited_by: Some("host_shortfall".to_owned()),
            },
        ]);
        assert_eq!(
            line.as_deref(),
            Some(
                "Host displays: 1 60 fps (up to 60) · 2 41 fps (up to 60) limited by the host \
                 keeping up"
            )
        );
        assert_eq!(host_display_rates_line(&[]), None);
    }

    #[test]
    fn grading_is_sdr_and_hdr_needs_a_pq_or_hlg_transfer() {
        let axes = ColourAxes {
            codec: Some(VideoCodec::H265),
            chroma: Some(ChromaSubsampling::Yuv444),
            bit_depth: Some(BitDepth::Ten),
            primaries: Some(ColorPrimaries::Bt709),
            transfer: Some(TransferCharacteristics::Bt709),
            ..ColourAxes::default()
        };
        let path = PathQualityMsg {
            rtt_us: 23_400,
            min_rtt_us: 20_100,
            sent_packets: 1000,
            lost_packets: 2,
            wire_bytes: 1_550_000,
            window_ms: 1000,
            ..PathQualityMsg::default()
        };
        let lines = stats_overlay_lines(&StatsOverlayInputs {
            path: Some(&path),
            presented_fps: 59.84,
            max_fps: 60,
            axes: Some(&axes),
            pipeline: Some("Grading"),
            refine: None,
            encoder: None,
        });
        assert!(
            lines[0].starts_with("RTT 23 ms (min 20) · loss "),
            "{}",
            lines[0]
        );
        assert_eq!(
            lines[1],
            "59.8/60 fps · HEVC 4:4:4 10-bit · Grading · SDR BT.709 · BT.709 primaries"
        );
        assert_eq!(lines[2], "Exact: not offered by this host");
        assert_eq!(
            dynamic_range_label(Some(TransferCharacteristics::Pq)),
            "HDR PQ"
        );
        let unknown = stats_overlay_lines(&StatsOverlayInputs::default());
        assert_eq!(unknown[0], "RTT - · loss - · path not reported");
        assert!(unknown[1].contains("range unknown"));
    }

    #[test]
    fn the_serving_encoder_is_named_with_its_maturity_label() {
        let line = |encoder| {
            stats_overlay_lines(&StatsOverlayInputs {
                pipeline: Some("Auto"),
                encoder,
                ..StatsOverlayInputs::default()
            })[1]
                .clone()
        };
        assert!(
            line(Some("media-foundation-hw")).ends_with(" · Media Foundation hardware (Alpha)"),
            "{}",
            line(Some("media-foundation-hw"))
        );
        assert!(line(Some("native-nvenc")).ends_with(" · NVIDIA NVENC"));
        assert!(line(Some("future-encoder")).ends_with(" · future-encoder"));
        assert!(line(None).ends_with(" primaries"));
    }
}
