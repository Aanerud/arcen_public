// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Colour check panel: the checklist `arcen_media::colour_check` builds,
//! drawn the same on both Decks. The shell gathers the facts (display,
//! presentation, a decoded frame) and applies the actions.
//!
//! The checklist's host, exactness and prerequisite sections are the same
//! for every Deck. Its "this machine" section is worded for a Mac (its
//! reference modes, EDR and Metal layer), so a PC Deck does not show it:
//! it supplies [`PcDeckFacts`], whose rows say only what Windows reports,
//! and [`for_platform`] removes what a PC cannot say or do (measuring a
//! presented frame).

use arcen_media::colour_check::{
    ColourCheckInput, ColourCheckReport, ColourFix, Finding, ReportHeader, Section, Status,
};
use arcen_media::test_pattern::TestPattern;

use super::wording::DeckPlatform;
use crate::present::depth::OutputDepthVerdict;

/// One row of a PC Deck's own section ("What this PC is doing"): the same
/// shape as a checklist item, worded for the facts a PC has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeckRow {
    pub title: &'static str,
    pub status: Status,
    pub meaning: String,
    pub details: Vec<String>,
}

/// What a PC Deck reads of its display and presentation; every value is the
/// operating system's own statement, `None` where it said nothing (never
/// guessed).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PcDeckFacts {
    /// The display's name.
    pub display_name: Option<String>,
    /// The display's size in physical pixels.
    pub display_pixels: Option<(u32, u32)>,
    pub refresh_hz: Option<f64>,
    /// Windows' display scale in percent (150 at 144 dpi).
    pub scale_percent: Option<u32>,
    /// Bits per colour the display's output reports.
    pub output_bits: Option<u32>,
    /// Advanced colour (HDR or Auto Color Management) is on.
    pub advanced_colour: Option<bool>,
    /// The display supports advanced colour (HDR or wide colour).
    pub advanced_colour_supported: Option<bool>,
    /// The colour space the presenter tagged its surface with.
    pub surface_colour_space: Option<String>,
    /// The verdict on the depth that reaches the glass; `None` before a
    /// presenter showed a picture.
    pub depth: Option<OutputDepthVerdict>,
    /// The stream's size in pixels.
    pub stream: Option<(u32, u32)>,
    /// The picture's size on screen in physical pixels.
    pub shown: Option<(f32, f32)>,
}

impl PcDeckFacts {
    /// The rows of "What this PC is doing".
    #[must_use]
    pub fn rows(&self) -> Vec<DeckRow> {
        let mut rows = vec![self.display_row(), self.depth_row()];
        if let Some(space) = &self.surface_colour_space {
            rows.push(DeckRow {
                title: "Colour space",
                status: Status::Info,
                meaning: "The colour space this Deck tagged the picture's surface with.".to_owned(),
                details: vec![arcen_media::colour_check::host_text(space)],
            });
        }
        rows.push(self.scale_row());
        rows.push(DeckRow {
            title: "Exactness",
            status: Status::Info,
            meaning: "This Deck does not measure the code values it shows: it cannot read a \
                      presented frame back yet. The Mac Deck can."
                .to_owned(),
            details: Vec::new(),
        });
        rows
    }

    fn display_row(&self) -> DeckRow {
        let unknown = "not reported";
        let mut details = vec![self.display_name.as_deref().map_or_else(
            || "unnamed display".to_owned(),
            arcen_media::colour_check::host_text,
        )];
        if let Some((width, height)) = self.display_pixels {
            let rate = self
                .refresh_hz
                .map_or_else(String::new, |hz| format!(" at {hz:.0} Hz"));
            details.push(format!("{width}×{height} px{rate}"));
        }
        if let Some(percent) = self.scale_percent {
            details.push(format!("display scale {percent}%"));
        }
        details.push(format!(
            "bits per colour: {}",
            self.output_bits
                .filter(|bits| *bits > 0)
                .map_or_else(|| unknown.to_owned(), |bits| bits.to_string())
        ));
        details.push(format!(
            "advanced colour in use (HDR or Auto Color Management): {}",
            on_off(self.advanced_colour, unknown)
        ));
        details.push(format!(
            "advanced colour supported (HDR or wide colour): {}",
            yes_no(self.advanced_colour_supported, unknown)
        ));
        DeckRow {
            title: "Display",
            status: Status::Info,
            meaning: "How Windows describes the display showing this session. It does not say \
                      what reaches the glass; Output depth does."
                .to_owned(),
            details,
        }
    }

    fn depth_row(&self) -> DeckRow {
        let (status, meaning) = match self.depth {
            None => (
                Status::Info,
                "No picture has been presented yet.".to_owned(),
            ),
            Some(OutputDepthVerdict::EightBitContract) => (
                Status::Info,
                "Eight-bit stream on the eight-bit path, as its contract says.".to_owned(),
            ),
            Some(verdict) => (
                match verdict {
                    OutputDepthVerdict::ProvenTenBit => Status::Pass,
                    OutputDepthVerdict::ReducedToEightBit(_) => Status::Fail,
                    _ => Status::Warn,
                },
                super::statistics::output_depth_row(verdict).unwrap_or_default(),
            ),
        };
        DeckRow {
            title: "Output depth",
            status,
            meaning,
            details: Vec::new(),
        }
    }

    fn scale_row(&self) -> DeckRow {
        let (Some((stream_w, stream_h)), Some((shown_w, shown_h))) = (self.stream, self.shown)
        else {
            return DeckRow {
                title: "Scale",
                status: Status::Info,
                meaning: "The picture's scale is not known yet.".to_owned(),
                details: Vec::new(),
            };
        };
        if stream_w == 0 || stream_h == 0 {
            return DeckRow {
                title: "Scale",
                status: Status::Info,
                meaning: "The picture's scale is not known yet.".to_owned(),
                details: Vec::new(),
            };
        }
        #[allow(clippy::cast_precision_loss, reason = "pixel sizes are far below 2^24")]
        let (across, down) = (stream_w as f32, stream_h as f32);
        let near = |factor: f32| {
            (shown_w - across * factor).abs() <= 1.0 && (shown_h - down * factor).abs() <= 1.0
        };
        let whole = (shown_w / across).round();
        let (status, meaning) = if near(1.0) {
            (
                Status::Pass,
                "One stream pixel lands on one screen pixel.".to_owned(),
            )
        } else if whole >= 2.0 && near(whole) {
            (
                Status::Info,
                "The picture is enlarged by a whole number: each stream pixel covers several \
                 screen pixels."
                    .to_owned(),
            )
        } else {
            (
                Status::Warn,
                "The picture is resized to fit: resampling blends neighbouring pixels, so the \
                 values on screen are not the stream's. Make the window the stream's size, or \
                 use full screen on a display of that size."
                    .to_owned(),
            )
        };
        DeckRow {
            title: "Scale",
            status,
            meaning,
            details: vec![format!(
                "stream {stream_w}×{stream_h} px shown at {shown_w:.0}×{shown_h:.0} screen px \
                 ({:.3}×)",
                shown_w / across
            )],
        }
    }
}

fn on_off(value: Option<bool>, unknown: &str) -> String {
    match value {
        Some(true) => "on".to_owned(),
        Some(false) => "off".to_owned(),
        None => unknown.to_owned(),
    }
}

fn yes_no(value: Option<bool>, unknown: &str) -> String {
    match value {
        Some(true) => "yes".to_owned(),
        Some(false) => "no".to_owned(),
        None => unknown.to_owned(),
    }
}

/// The checklist for `platform`'s Deck. A Mac's is the shared assessment as
/// it is. A PC's drops the Mac-worded "this machine" section (its own
/// [`PcDeckFacts`] rows take its place), the exactness item that asks for a
/// measurement it cannot take, and the fixes that would start one.
#[must_use]
pub fn for_platform(platform: DeckPlatform, input: &ColourCheckInput) -> ColourCheckReport {
    let mut report = arcen_media::colour_check::assess(input);
    if platform == DeckPlatform::Pc {
        report
            .items
            .retain(|item| item.section != Section::Mac && item.finding != Finding::ExactNotRun);
        for item in &mut report.items {
            item.fixes
                .retain(|fix| !matches!(fix, ColourFix::Measure | ColourFix::SavePattern));
        }
    }
    report
}

/// The panel's notice after a fix that reconnected the session (`what` is
/// the change, "Grading selected"): its next session is below.
#[must_use]
pub fn reconnected_notice(what: &str) -> String {
    format!("{what}. Reconnected: check the new session below.")
}

/// The status line while a fix reconnects: the sign-in is asked for again
/// and the remote desktop stays.
#[must_use]
pub fn reconnecting_status(what: &str) -> String {
    format!(
        "{what}. Sign in again to reconnect; your remote desktop and its applications stay open."
    )
}

/// The panel's notice for a fix made outside a session: it applies from the
/// next connection.
#[must_use]
pub fn next_connection_notice(what: &str) -> String {
    format!("{what}. It applies to the next connection.")
}

/// Now, as the report's two UTC stamps.
#[must_use]
pub fn now_stamps() -> (String, String) {
    arcen_media::colour_check::utc_stamps(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
    )
}

/// Writes `text` as a timestamped report in `dir` (created on demand) and
/// returns its path. Which folder is the shell's (the user's documents). A
/// file is only ever created: a name already taken (two saves in one second,
/// or a file the user put there) is never overwritten, the next free
/// `-2`, `-3`… name is used instead.
///
/// # Errors
///
/// The folder or the file could not be written, or no free name was found;
/// the error names the path.
pub fn save_report(
    dir: &std::path::Path,
    text: &str,
    compact_utc: &str,
) -> Result<std::path::PathBuf, String> {
    use std::io::Write as _;
    const ATTEMPTS: u32 = 100;
    std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let base = arcen_media::colour_check::report_file_name(compact_utc);
    for attempt in 1..=ATTEMPTS {
        let name = if attempt == 1 {
            base.clone()
        } else {
            let stem = base.strip_suffix(".txt").unwrap_or(&base);
            format!("{stem}-{attempt}.txt")
        };
        let path = dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                return file
                    .write_all(text.as_bytes())
                    .and_then(|()| file.flush())
                    .map(|()| path.clone())
                    .map_err(|error| format!("{}: {error}", path.display()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    Err(format!(
        "{}: {ATTEMPTS} reports already carry the name {base}",
        dir.display()
    ))
}

/// The report as text for the clipboard or a file: the shared text, then a
/// PC Deck's own section when it has rows.
#[must_use]
pub fn report_text(report: &ColourCheckReport, header: &ReportHeader, rows: &[DeckRow]) -> String {
    use std::fmt::Write as _;
    let mut text = report.render_text(header);
    if rows.is_empty() {
        return text;
    }
    let mut section = String::new();
    let _ = writeln!(section, "\nWhat this PC is doing");
    for row in rows {
        let _ = writeln!(
            section,
            "  [{}] {} {}",
            row.status.label(),
            row.status.symbol(),
            row.title
        );
        let _ = writeln!(section, "      {}", row.meaning);
        for detail in &row.details {
            let _ = writeln!(section, "      · {detail}");
        }
    }
    match text.rfind("\nCodes are explained") {
        Some(at) => text.insert_str(at, &section),
        None => text.push_str(&section),
    }
    text
}

/// What the user asked for in the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColourCheckAction {
    Apply(ColourFix),
    Copy,
    Save,
    Close,
}

/// What the panel reads and edits.
#[derive(Debug)]
pub struct ColourCheckView<'a> {
    /// The panel is shown (its close button returns `Close`).
    pub open: bool,
    /// The pattern the host is asked to show; the user may pick another.
    pub pattern: &'a mut TestPattern,
    /// The last action's result, if any.
    pub notice: Option<&'a str>,
    /// Whose Deck draws it: a PC shows its own rows where a Mac shows its
    /// display and presentation items, and has no pattern to measure.
    pub platform: DeckPlatform,
    /// A PC Deck's rows ([`PcDeckFacts::rows`]); empty for a Mac.
    pub deck_rows: &'a [DeckRow],
}

fn status_colour(colours: &super::theme::Palette, status: Status) -> egui::Color32 {
    match status {
        Status::Pass => colours.success,
        Status::Info => colours.info,
        Status::Warn => colours.warning,
        Status::Fail => colours.error,
    }
}

fn draw_deck_rows(ui: &mut egui::Ui, rows: &[DeckRow]) {
    if rows.is_empty() {
        return;
    }
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new("What this PC is doing")
            .strong()
            .size(13.5),
    );
    for row in rows {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(row.status.symbol())
                    .strong()
                    .size(14.0)
                    .color(status_colour(&super::theme::colours(ui), row.status)),
            );
            ui.label(egui::RichText::new(row.title).strong().size(12.5));
        });
        ui.indent(row.title, |ui| {
            ui.label(egui::RichText::new(&row.meaning).size(12.0));
            for detail in &row.details {
                ui.label(
                    egui::RichText::new(detail)
                        .monospace()
                        .size(10.5)
                        .color(super::theme::colours(ui).text2),
                );
            }
        });
        ui.add_space(4.0);
    }
}

/// Draws the panel as a window over whatever screen is showing.
#[must_use]
pub fn render_colour_check(
    ctx: &egui::Context,
    view: &mut ColourCheckView<'_>,
    report: &ColourCheckReport,
) -> Option<ColourCheckAction> {
    let mut action = None;
    let mut open = view.open;
    let screen = ctx.content_rect();
    egui::Window::new("Colour check")
        .id(egui::Id::new("arcen-colour-check"))
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_width(560.0)
        .default_height((screen.height() - 80.0).clamp(320.0, 900.0))
        .default_pos(screen.right_top() + egui::vec2(-600.0, 40.0))
        .frame(
            egui::Frame::window(&ctx.global_style())
                .fill(super::theme::colours_of(ctx).panel)
                .inner_margin(egui::Margin::symmetric(14, 12)),
        )
        .show(ctx, |ui| {
            ui.visuals_mut().override_text_color = Some(super::theme::colours(ui).text);
            let overall = report.overall();
            ui.label(
                egui::RichText::new(format!("{} {}", overall.symbol(), report.summary()))
                    .strong()
                    .size(14.0)
                    .color(status_colour(&super::theme::colours(ui), overall)),
            );
            if let Some(host) = &report.host_label {
                ui.label(egui::RichText::new(host).size(11.0));
            }
            ui.label(
                egui::RichText::new(
                    "Read-only on the host: the Deck never changes a host setting.",
                )
                .size(11.0)
                .color(super::theme::colours(ui).text2),
            );
            let caveats = view
                .deck_rows
                .iter()
                .filter(|row| matches!(row.status, Status::Warn | Status::Fail))
                .count();
            if caveats > 0 {
                ui.label(
                    egui::RichText::new(format!(
                        "This PC: {caveats} caveat{} below.",
                        if caveats == 1 { "" } else { "s" }
                    ))
                    .size(11.5)
                    .color(super::theme::colours(ui).warning),
                );
            }
            ui.horizontal_wrapped(|ui| {
                let recommended = report.recommended_fixes();
                if let Some(first) = recommended.first()
                    && ui
                        .button(egui::RichText::new(format!("Apply: {}", first.label())).strong())
                        .clicked()
                {
                    action = Some(ColourCheckAction::Apply(*first));
                }
                if ui.button("Copy report").clicked() {
                    action = Some(ColourCheckAction::Copy);
                }
                if ui.button("Save report").clicked() {
                    action = Some(ColourCheckAction::Save);
                }
            });
            if let Some(notice) = view.notice {
                ui.label(egui::RichText::new(notice).size(11.5).italics());
            }
            ui.separator();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for section in Section::ALL {
                        if section == Section::Mac && view.platform == DeckPlatform::Pc {
                            draw_deck_rows(ui, view.deck_rows);
                            continue;
                        }
                        let mut items = report.section(section).peekable();
                        if items.peek().is_none() {
                            continue;
                        }
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new(section.title()).strong().size(13.5));
                        if section == Section::Exactness && view.platform == DeckPlatform::Mac {
                            ui.horizontal(|ui| {
                                ui.label("Pattern:");
                                let mut selected = *view.pattern;
                                egui::ComboBox::from_id_salt("colour-check-pattern")
                                    .selected_text(selected.token())
                                    .show_ui(ui, |ui| {
                                        for pattern in TestPattern::ALL {
                                            ui.selectable_value(
                                                &mut selected,
                                                *pattern,
                                                format!(
                                                    "{} — {}",
                                                    pattern.token(),
                                                    pattern.exposes()
                                                ),
                                            );
                                        }
                                    });
                                *view.pattern = selected;
                            });
                        }
                        for item in items {
                            let status = item.status();
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new(status.symbol())
                                        .strong()
                                        .size(14.0)
                                        .color(status_colour(&super::theme::colours(ui), status)),
                                );
                                ui.label(egui::RichText::new(item.title).strong().size(12.5));
                                ui.label(
                                    egui::RichText::new(item.finding.code())
                                        .monospace()
                                        .size(9.5)
                                        .color(super::theme::colours(ui).text2),
                                );
                            });
                            ui.indent(item.finding.code(), |ui| {
                                ui.label(egui::RichText::new(item.finding.meaning()).size(12.0));
                                for detail in &item.details {
                                    ui.label(
                                        egui::RichText::new(detail)
                                            .monospace()
                                            .size(10.5)
                                            .color(super::theme::colours(ui).text2),
                                    );
                                }
                                let advice = item.finding.action();
                                if !advice.is_empty() && status != Status::Pass {
                                    ui.label(
                                        egui::RichText::new(format!("What to do: {advice}"))
                                            .size(11.5)
                                            .color(status_colour(
                                                &super::theme::colours(ui),
                                                status,
                                            )),
                                    );
                                }
                                if !item.fixes.is_empty() {
                                    ui.horizontal_wrapped(|ui| {
                                        for fix in &item.fixes {
                                            let clicked = match fix {
                                                ColourFix::ReadDoc(link) => ui
                                                    .link(format!("📖 {}", link.title))
                                                    .on_hover_text(link.url())
                                                    .clicked(),
                                                other => ui.small_button(other.label()).clicked(),
                                            };
                                            if clicked {
                                                action = Some(ColourCheckAction::Apply(*fix));
                                            }
                                        }
                                    });
                                }
                            });
                            ui.add_space(4.0);
                        }
                    }
                });
        });
    if !open {
        action = Some(ColourCheckAction::Close);
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::present::depth::{DepthEvidenceGap, DepthReduction};
    use arcen_media::colour_check::{DeckFacts, Exactness};

    fn offline() -> ColourCheckInput {
        ColourCheckInput {
            host: None,
            frame: None,
            deck: DeckFacts::default(),
            exactness: Exactness::NotRun,
            last_close: None,
        }
    }

    #[test]
    fn a_mac_keeps_the_shared_checklist_and_a_pc_drops_what_it_cannot_say_or_do() {
        let input = offline();
        let shared = arcen_media::colour_check::assess(&input);
        assert_eq!(for_platform(DeckPlatform::Mac, &input), shared);
        assert!(shared.section(Section::Mac).count() > 0);

        let pc = for_platform(DeckPlatform::Pc, &input);
        assert_eq!(pc.section(Section::Mac).count(), 0);
        assert!(
            pc.items
                .iter()
                .all(|item| item.finding != Finding::ExactNotRun)
        );
        assert!(
            pc.items
                .iter()
                .flat_map(|item| &item.fixes)
                .all(|fix| !matches!(fix, ColourFix::Measure | ColourFix::SavePattern))
        );
        // The host-side items stay.
        assert!(
            pc.items
                .iter()
                .any(|item| item.finding == Finding::NotConnected)
        );
    }

    #[test]
    fn the_depth_row_never_calls_an_unproven_path_proven() {
        let row = |depth| {
            PcDeckFacts {
                depth,
                ..PcDeckFacts::default()
            }
            .rows()
            .into_iter()
            .find(|row| row.title == "Output depth")
            .expect("the depth row is always there")
        };
        assert_eq!(row(None).status, Status::Info);
        assert_eq!(
            row(Some(OutputDepthVerdict::EightBitContract)).status,
            Status::Info
        );
        assert_eq!(
            row(Some(OutputDepthVerdict::ProvenTenBit)).status,
            Status::Pass
        );
        assert_eq!(
            row(Some(OutputDepthVerdict::Unproven(DepthEvidenceGap::Path))).status,
            Status::Warn
        );
        let reduced = row(Some(OutputDepthVerdict::ReducedToEightBit(
            DepthReduction::ScanoutBits(8),
        )));
        assert_eq!(reduced.status, Status::Fail);
        assert!(reduced.meaning.contains("8 bits"));
    }

    #[test]
    fn the_display_row_says_not_reported_instead_of_guessing() {
        let rows = PcDeckFacts::default().rows();
        let display = &rows[0];
        assert_eq!(display.title, "Display");
        assert!(
            display
                .details
                .iter()
                .any(|line| line == "bits per colour: not reported")
        );
        assert!(
            display
                .details
                .iter()
                .any(|line| line.contains("not reported"))
        );
        let known = PcDeckFacts {
            output_bits: Some(10),
            advanced_colour: Some(true),
            advanced_colour_supported: Some(false),
            ..PcDeckFacts::default()
        }
        .rows();
        assert!(
            known[0]
                .details
                .iter()
                .any(|line| line == "bits per colour: 10")
        );
    }

    #[test]
    fn the_scale_row_tells_a_one_to_one_picture_from_a_resampled_one() {
        let scale = |stream, shown| {
            PcDeckFacts {
                stream: Some(stream),
                shown: Some(shown),
                ..PcDeckFacts::default()
            }
            .rows()
            .into_iter()
            .find(|row| row.title == "Scale")
            .expect("a scale row")
        };
        assert_eq!(scale((1920, 1080), (1920.0, 1080.0)).status, Status::Pass);
        assert_eq!(scale((960, 540), (1920.0, 1080.0)).status, Status::Info);
        assert_eq!(scale((1920, 1080), (1801.0, 1013.0)).status, Status::Warn);
        assert_eq!(scale((0, 0), (10.0, 10.0)).status, Status::Info);
        assert_eq!(PcDeckFacts::default().rows()[2].title, "Scale");
    }

    /// A folder of this test's own under the build directory.
    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-reports")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_report_is_saved_under_a_timestamped_name_in_the_folder_given() {
        let dir = test_dir("saved").join("Colour Checks");
        let path = save_report(&dir, "report", "20260101-000000").expect("saved");
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("arcen-colour-check-20260101-000000.txt")
        );
        assert_eq!(std::fs::read_to_string(&path).expect("readable"), "report");
        let _ = std::fs::remove_dir_all(dir.parent().expect("a parent"));
        let (generated, compact) = now_stamps();
        assert_eq!(generated.len(), "2026-01-01 00:00:00".len());
        assert_eq!(compact.len(), "20260101-000000".len());
    }

    #[test]
    fn a_second_save_in_the_same_second_or_over_an_existing_file_changes_nothing_already_there() {
        let dir = test_dir("collision");
        std::fs::create_dir_all(&dir).expect("a folder");
        // A file that is not ours, under the name this save would take.
        let theirs = dir.join("arcen-colour-check-20260101-000000.txt");
        std::fs::write(&theirs, "the user's own notes").expect("written");
        let first = save_report(&dir, "first", "20260101-000000").expect("saved");
        let second = save_report(&dir, "second", "20260101-000000").expect("saved");
        assert_ne!(first, theirs);
        assert_ne!(second, first);
        assert_eq!(
            std::fs::read_to_string(&theirs).expect("readable"),
            "the user's own notes"
        );
        assert_eq!(std::fs::read_to_string(&first).expect("readable"), "first");
        assert_eq!(
            std::fs::read_to_string(&second).expect("readable"),
            "second"
        );
        assert!(second.to_string_lossy().ends_with("-3.txt"));
        // A name that cannot be created is reported, with its path.
        let blocked = dir.join("not-a-folder");
        std::fs::write(&blocked, "a file").expect("written");
        let error = save_report(&blocked, "x", "20260101-000000").expect_err("a file is no folder");
        assert!(error.contains("not-a-folder"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reconnecting_fix_says_what_changed_and_what_stays() {
        assert_eq!(
            reconnected_notice("Grading selected"),
            "Grading selected. Reconnected: check the new session below."
        );
        assert!(reconnecting_status("Grading selected").contains("remote desktop"));
        assert!(next_connection_notice("Grading selected").ends_with("next connection."));
    }

    #[test]
    fn a_pc_report_lists_its_own_section_before_the_footer() {
        let report = for_platform(DeckPlatform::Pc, &offline());
        let header = ReportHeader {
            deck: "Arcen Deck".to_owned(),
            generated_utc: "2026-01-01 00:00:00".to_owned(),
        };
        let rows = PcDeckFacts::default().rows();
        let text = report_text(&report, &header, &rows);
        let section = text.find("What this PC is doing").expect("the PC section");
        let footer = text.find("Codes are explained").expect("the footer");
        assert!(section < footer);
        assert!(!text.contains("What this Mac is doing"));
        assert_eq!(
            report_text(&report, &header, &[]),
            report.render_text(&header)
        );
    }
}
