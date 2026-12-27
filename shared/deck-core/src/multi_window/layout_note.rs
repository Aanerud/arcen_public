// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! How a host showed the Deck's monitors when it could not show them as
//! asked. A desktop another remote-desktop product laid out, which a Pier
//! never changes (ADR 0025 §8), shows each Deck display the host monitor in
//! its place at that monitor's own size; a closest fit (ADR 0009, amendment
//! 2026-12-06) shows the Deck's primary and as many others as the host can,
//! each at the nearest size it has. The Deck fits each picture into its
//! window; this is the one line that names every display it changed.

use arcen_media::RequestedMonitorTopology;
use arcen_protocol::messages::{ServerHelloMsg, ServerMultiMonitorMsg};

/// One line naming every Deck display the host shows at another size (the
/// picture is scaled, letterboxed when the shapes differ) or does not show
/// at all, or serves slower because its encoder cannot keep up; `None` when
/// every display is shown exactly as asked or the host
/// applied no layout. It says "Host layout kept" for a host that keeps its
/// desktop's own layout and "Closest fit" otherwise.
///
/// Both sizes are as seen on the desk: a Deck states a turned monitor at
/// its turned size, and a host states each monitor's desktop rectangle.
#[must_use]
pub fn applied_layout_note(
    requested: &RequestedMonitorTopology,
    capability: &ServerMultiMonitorMsg,
) -> Option<String> {
    let applied = capability.applied_topology()?;
    let mut parts = Vec::new();
    for (index, wanted) in requested.monitors().iter().enumerate() {
        let monitor = wanted.monitor();
        let display = index + 1;
        let Some(shown) = applied
            .monitors()
            .iter()
            .find(|shown| shown.client_display_id.as_str() == monitor.identity.id)
        else {
            parts.push(format!(
                "display {display}: not shown (the host has fewer monitors)"
            ));
            continue;
        };
        let media = &shown.media_plan;
        if media.degradation_reason == arcen_media::ENCODER_CAPACITY_FPS_DEGRADATION_REASON {
            parts.push(format!(
                "display {display}: {} pictures per second, the most the host's encoder manages",
                media.fps
            ));
        }
        let (width, height) = (shown.width_px, shown.height_px);
        let (deck_width, deck_height) = (monitor.width_px, monitor.height_px);
        if (width, height) == (deck_width, deck_height) {
            continue;
        }
        let cross = |a: u32, b: u32| u64::from(a) * u64::from(b);
        let left = cross(width, deck_height);
        let right = cross(deck_width, height);
        let letterboxed = left.abs_diff(right) * 200 > right.max(1);
        parts.push(format!(
            "display {display}: host {width}x{height} scaled to {deck_width}x{deck_height}{}",
            if letterboxed { ", letterboxed" } else { "" }
        ));
    }
    let lead = if capability.fixed_topology() {
        "Host layout kept"
    } else {
        "Closest fit"
    };
    (!parts.is_empty()).then(|| format!("{lead}: {}", parts.join("; ")))
}

/// [`applied_layout_note`] for the layout a hello says the host applied,
/// against the layout this attempt asked for; `None` without either.
#[must_use]
pub fn hello_layout_note(
    requested: Option<&RequestedMonitorTopology>,
    hello: &ServerHelloMsg,
) -> Option<String> {
    let requested = requested?;
    let capability = hello.multi_monitor_v1().ok().flatten()?;
    applied_layout_note(requested, &capability)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_media::{Monitor, MonitorIdentity, RequestedMonitor, Rotation};
    use arcen_protocol::messages::{
        AppliedMonitorDescriptorMsg, AppliedMonitorMediaPlanMsg, AppliedMonitorTopologyMsg,
        ClientDisplayId, CursorMode, MultiMonitorCarrierMsg, RotationMsg, TopologyBackendKindMsg,
    };

    fn wanted(id: &str, x: i32, (width, height): (u32, u32), primary: bool) -> RequestedMonitor {
        RequestedMonitor::new(
            Monitor {
                identity: MonitorIdentity {
                    id: id.to_owned(),
                    name: id.to_owned(),
                    ..MonitorIdentity::default()
                },
                x,
                y: 0,
                width_px: width,
                height_px: height,
                scale: 1.0,
                refresh_hz: 60,
                rotation: Rotation::Degrees0,
                primary,
                width_mm: 0.0,
                height_mm: 0.0,
                color: None,
            },
            width,
            height,
        )
        .expect("requested monitor")
    }

    fn shown(
        id: &str,
        monitor: u16,
        x: i32,
        (width, height): (u32, u32),
        primary: bool,
    ) -> AppliedMonitorDescriptorMsg {
        AppliedMonitorDescriptorMsg {
            client_display_id: ClientDisplayId::new(id.to_owned()).expect("id"),
            session_monitor_id: monitor,
            x,
            y: 0,
            width_px: width,
            height_px: height,
            refresh_hz: 60,
            rotation: RotationMsg::Degrees0,
            is_primary: primary,
            media_plan: AppliedMonitorMediaPlanMsg {
                stream_epoch: 1,
                encoder_backend: "native-nvenc".to_owned(),
                encoder_class: "hardware".to_owned(),
                codec: "h265".to_owned(),
                chroma: "yuv420".to_owned(),
                width_px: width,
                height_px: height,
                fps: 60,
                bitrate_kbps: 20_000,
                cursor_mode: CursorMode::Local,
                degraded: false,
                degradation_reason: String::new(),
            },
        }
    }

    fn applied(monitors: Vec<AppliedMonitorDescriptorMsg>) -> AppliedMonitorTopologyMsg {
        let left = monitors.iter().map(|monitor| monitor.x).min().unwrap_or(0);
        let right = monitors
            .iter()
            .map(|monitor| monitor.x + i32::try_from(monitor.width_px).expect("width"))
            .max()
            .unwrap_or(0);
        let height = monitors
            .iter()
            .map(|monitor| monitor.height_px)
            .max()
            .unwrap_or(0);
        AppliedMonitorTopologyMsg::new(
            1,
            left,
            0,
            u32::try_from(right - left).expect("width"),
            height,
            0,
            0,
            MultiMonitorCarrierMsg::MuxedReliableStream,
            monitors,
        )
        .expect("applied topology")
    }

    fn capability(
        monitors: Vec<AppliedMonitorDescriptorMsg>,
        host_kept_layout: bool,
    ) -> ServerMultiMonitorMsg {
        ServerMultiMonitorMsg::new(
            4,
            vec![RotationMsg::Degrees0],
            host_kept_layout,
            TopologyBackendKindMsg::PhysicalOutputs,
            vec![MultiMonitorCarrierMsg::MuxedReliableStream],
            Some(applied(monitors)),
        )
        .expect("capability")
    }

    #[test]
    fn a_layout_shown_as_asked_needs_no_note() {
        let requested = RequestedMonitorTopology::new(vec![
            wanted("a", 0, (2560, 1440), true),
            wanted("b", 2560, (1920, 1080), false),
        ])
        .expect("requested");
        let shown = capability(
            vec![
                shown("a", 1, 0, (2560, 1440), true),
                shown("b", 2, 2560, (1920, 1080), false),
            ],
            false,
        );
        assert_eq!(applied_layout_note(&requested, &shown), None);
    }

    #[test]
    fn a_display_the_encoder_serves_slower_is_named_with_its_rate() {
        let requested = RequestedMonitorTopology::new(vec![
            wanted("a", 0, (3840, 2160), true),
            wanted("b", 3840, (3840, 2160), false),
        ])
        .expect("requested");
        let mut slow = shown("b", 2, 3840, (3840, 2160), false);
        slow.media_plan.fps = 15;
        slow.media_plan.degraded = true;
        slow.media_plan.degradation_reason =
            arcen_media::ENCODER_CAPACITY_FPS_DEGRADATION_REASON.to_owned();
        let shown = capability(vec![shown("a", 1, 0, (3840, 2160), true), slow], false);
        assert_eq!(
            applied_layout_note(&requested, &shown).as_deref(),
            Some(
                "Closest fit: display 2: 15 pictures per second, the most the host's encoder manages"
            )
        );
    }

    #[test]
    fn a_turned_display_shown_at_the_size_it_is_seen_needs_no_note() {
        // A Deck states a turned monitor at its turned size (the shared
        // topology builder); a host that serves exactly that is exact.
        let mut portrait = wanted("b", 2560, (1080, 1920), false);
        portrait.monitor.rotation = Rotation::Degrees90;
        let requested =
            RequestedMonitorTopology::new(vec![wanted("a", 0, (2560, 1440), true), portrait])
                .expect("requested");
        let shown = capability(
            vec![
                shown("a", 1, 0, (2560, 1440), true),
                shown("b", 2, 2560, (1080, 1920), false),
            ],
            false,
        );
        assert_eq!(applied_layout_note(&requested, &shown), None);
    }

    #[test]
    fn scaled_letterboxed_and_missing_displays_are_named() {
        let requested = RequestedMonitorTopology::new(vec![
            wanted("a", 0, (1920, 1080), true),
            wanted("b", 1920, (1920, 1080), false),
            wanted("c", 3840, (1920, 1080), false),
        ])
        .expect("requested");
        let shown = capability(
            vec![
                shown("a", 1, 7680, (3840, 2160), true),
                shown("b", 2, 11520, (1920, 1200), false),
            ],
            true,
        );
        assert_eq!(
            applied_layout_note(&requested, &shown).as_deref(),
            Some(
                "Host layout kept: display 1: host 3840x2160 scaled to 1920x1080; \
                 display 2: host 1920x1200 scaled to 1920x1080, letterboxed; \
                 display 3: not shown (the host has fewer monitors)"
            )
        );
    }

    #[test]
    fn a_closest_fit_names_the_displays_it_left_out_as_a_fit() {
        let requested = RequestedMonitorTopology::new(vec![
            wanted("a", 0, (1920, 1080), true),
            wanted("b", 1920, (1920, 1080), false),
            wanted("c", 3840, (1920, 1080), false),
        ])
        .expect("requested");
        let shown = capability(
            vec![
                shown("a", 1, 0, (1920, 1080), true),
                shown("b", 2, 1920, (1920, 1080), false),
            ],
            false,
        );
        assert_eq!(
            applied_layout_note(&requested, &shown).as_deref(),
            Some("Closest fit: display 3: not shown (the host has fewer monitors)")
        );
    }
}
