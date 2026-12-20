// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Sharing a display, over the session (ADR 0037): the picker, the
//! indicator that cannot be dismissed, the watcher prompt and list. Both Decks
//! draw this; what it asks and says is [`crate::share`].

use std::time::Instant;

use super::widgets::{button_width, primary_button, secondary_button};
use crate::share::{LiveShare, PICKER_NOTE, ShareButton, ShareModel, ShareSend};

/// The Share menu line, and the picker's title.
pub const SHARE_TITLE: &str = "Share a display";
/// The picker's confirm button.
pub const SHARE_CONFIRM: &str = "Share";
/// The picker's cancel button.
pub const SHARE_CANCEL: &str = "Cancel";
/// The indicator's button.
pub const STOP_SHARING: &str = "Stop sharing";
/// Shown in place of the button while the Pier has not yet confirmed.
pub const STOPPING: &str = "Stopping…";
/// A watcher prompt's answers.
pub const ALLOW: &str = "Allow";
pub const DECLINE: &str = "Decline";
/// Takes a watcher off.
pub const REMOVE: &str = "Remove";
/// Closes the watcher list.
pub const CLOSE: &str = "Close";
/// Shown in place of a watcher count while the broker is gone.
pub const WATCHERS_UNKNOWN: &str = "Who is watching is not known";

/// The watcher list's title.
#[must_use]
pub fn watchers_title(monitor_id: u16) -> String {
    format!("Watching display {monitor_id}")
}

/// Shown in place of Remove while the broker has not yet been sent it.
pub const REMOVING: &str = "Removing…";
/// Closes a refusal or an ending notice.
pub const OK: &str = "OK";

/// The indicator's text.
#[must_use]
pub fn indicator_text(monitor_id: u16) -> String {
    format!("Sharing display {monitor_id}")
}

/// A watcher prompt's question.
#[must_use]
pub fn prompt_text(name: &str, monitor_id: u16) -> String {
    format!("{name} wants to watch display {monitor_id}")
}

/// One picker line.
#[must_use]
pub fn choice_text(display: &arcen_protocol::share::ShareDisplay) -> String {
    format!(
        "Display {}: {} ({} × {})",
        display.session_monitor_id, display.name, display.width_px, display.height_px
    )
}

/// What the screen itself remembers between passes: whether the picker is
/// open and which line it has picked.
#[derive(Debug, Default)]
pub struct ShareUi {
    picker: Option<Picker>,
    /// Where the indicator and the notice were drawn last pass, in points:
    /// the controls a Deck must not pass to the host.
    local: [Option<egui::Rect>; 2],
    /// Where each Stop sharing button was drawn last pass, in points.
    stops: Vec<(arcen_protocol::share::ShareId, egui::Rect)>,
    /// Where each compact "N watching" button was drawn last pass.
    counts: Vec<(arcen_protocol::share::ShareId, egui::Rect)>,
    /// The display whose watcher list is open in its own dialog.
    watchers: Option<arcen_protocol::share::ShareId>,
    /// Where each Remove of the open watcher list was drawn last pass.
    removes: Vec<(String, egui::Rect)>,
}

/// The open picker: the display its radio button has picked.
#[derive(Debug, Clone, Copy)]
struct Picker {
    picked: Option<u16>,
}

impl ShareUi {
    /// Whether the picker is open.
    #[must_use]
    pub const fn picker_open(&self) -> bool {
        self.picker.is_some()
    }

    /// The Share menu item was chosen: opens the picker when the button is
    /// offered.
    pub fn open_picker(&mut self, model: &ShareModel) {
        if model.button() == ShareButton::Offered {
            self.picker = Some(Picker {
                picked: model
                    .picker_choices()
                    .iter()
                    .find(|choice| !choice.busy)
                    .map(|choice| choice.display.session_monitor_id),
            });
        }
    }

    /// The session is over: nothing is open.
    pub fn close(&mut self) {
        self.picker = None;
        self.local = [None; 2];
        self.stops.clear();
        self.counts.clear();
        self.removes.clear();
        self.watchers = None;
    }

    /// Whether a dialog of sharing holds the pointer and keyboard of the
    /// whole session window: the picker, or a watcher waiting for an answer.
    #[must_use]
    pub fn modal_open(&self, model: &ShareModel) -> bool {
        self.picker_open() || self.watchers.is_some() || model.front_prompt().is_some()
    }

    /// Esc or Enter in a session window closes the picker (a watcher's
    /// prompt is only ever answered with Allow or Decline). Whether
    /// anything closed.
    pub fn dismiss_modal(&mut self) -> bool {
        self.watchers.take().is_some() | self.picker.take().is_some()
    }

    /// Where each compact "N watching" button was drawn last pass.
    #[must_use]
    pub fn count_rects(&self) -> &[(arcen_protocol::share::ShareId, egui::Rect)] {
        &self.counts
    }

    /// Where each Remove of the open watcher list was drawn last pass, by
    /// the watcher's name.
    #[must_use]
    pub fn remove_rects(&self) -> &[(String, egui::Rect)] {
        &self.removes
    }

    /// Where each Stop sharing button was drawn last pass, in points.
    #[must_use]
    pub fn stop_rects(&self) -> &[(arcen_protocol::share::ShareId, egui::Rect)] {
        &self.stops
    }

    /// Where the indicator and the notice were drawn last pass, in points.
    #[must_use]
    pub fn local_rects(&self) -> [Option<egui::Rect>; 2] {
        self.local
    }
}

/// Draws the picker, the indicator, the prompt and the notices, and returns
/// what the shell must send. Draws nothing when there is nothing to show.
pub fn render_share(
    ctx: &egui::Context,
    model: &mut ShareModel,
    ui_state: &mut ShareUi,
    now: Instant,
) -> Vec<ShareSend> {
    model.tick(now);
    let mut sends = Vec::new();
    if model.button() != ShareButton::Offered {
        ui_state.picker = None;
    }
    if model.is_active() {
        // The indicator and the prompt come and go with the share; keep
        // the Stop answer's clock running.
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }
    sends.extend(indicator(ctx, model, ui_state, now));
    sends.extend(watcher_list(ctx, model, ui_state));
    sends.extend(prompt(ctx, model));
    sends.extend(picker(ctx, model, ui_state));
    ui_state.local[1] = banner(ctx, model, ui_state.picker_open());
    sends
}

/// Room one display's header (its name and Stop sharing) takes, in points.
const HEADER_HEIGHT: f32 = 34.0;
/// What a display's watcher list may take: never less, never more.
const LIST_HEIGHT: std::ops::RangeInclusive<f32> = 40.0..=120.0;
/// The frame's margins and the gap to the window's edge, in points.
const INDICATOR_CHROME: f32 = 40.0;

/// How tall one display's watcher list may be so that every display's header
/// still fits in a window `window_height` points tall; `None` when there is
/// no room for a list, and the display says how many are watching instead.
fn list_height(window_height: f32, displays: usize) -> Option<f32> {
    let count = u16::try_from(displays.max(1)).map_or(1.0, f32::from);
    let each = (window_height - INDICATOR_CHROME) / count;
    let room = each - HEADER_HEIGHT;
    (room >= *LIST_HEIGHT.start()).then(|| room.min(*LIST_HEIGHT.end()))
}

fn indicator(
    ctx: &egui::Context,
    model: &mut ShareModel,
    ui_state: &mut ShareUi,
    now: Instant,
) -> Vec<ShareSend> {
    ui_state.stops.clear();
    ui_state.counts.clear();
    if !model.is_sharing() {
        ui_state.local[0] = None;
        return Vec::new();
    }
    let shares: Vec<LiveShare> = model.shares().to_vec();
    let window = ctx.content_rect().height();
    let list = list_height(window, shares.len());
    let mut sends = Vec::new();
    let mut stops = Vec::new();
    let mut counts = Vec::new();
    let mut open_list = None;
    let area = egui::Area::new(egui::Id::new("share_indicator"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-12.0, 12.0))
        .show(ctx, |ui| {
            let colours = super::theme::colours(ui);
            egui::Frame::new()
                .fill(ui.visuals().window_fill)
                .stroke(egui::Stroke::new(1.5, super::theme::ACCENT))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_max_width(320.0);
                    // Whatever the number of displays and watchers, every
                    // display's header and Stop stay inside the window: each
                    // watcher list is bounded and scrolls on its own, and
                    // gives way to a count when there is no room for one.
                    ui.scope(|ui| {
                        for share in &shares {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(indicator_text(
                                        share.display.session_monitor_id,
                                    ))
                                    .color(colours.text)
                                    .strong(),
                                );
                                ui.add_space(8.0);
                                if share.stopping_since.is_some() {
                                    ui.label(
                                        egui::RichText::new(STOPPING)
                                            .color(colours.text2)
                                            .size(super::theme::TEXT_LABEL),
                                    );
                                } else {
                                    let stop = secondary_button(
                                        ui,
                                        STOP_SHARING,
                                        button_width(ui, &[STOP_SHARING]),
                                    );
                                    stops.push((share.share_id.clone(), stop.rect));
                                    if stop.clicked() {
                                        sends.extend(model.stop(&share.share_id, now));
                                    }
                                }
                            });
                            if share.watchers_unknown {
                                ui.label(
                                    egui::RichText::new(WATCHERS_UNKNOWN)
                                        .color(colours.text2)
                                        .size(super::theme::TEXT_LABEL),
                                );
                                continue;
                            }
                            let Some(list) = list else {
                                // No room for the list here: the count
                                // opens it in a dialog of its own.
                                if !share.watchers.is_empty() {
                                    let count = ui
                                        .small_button(format!("{} watching", share.watchers.len()));
                                    counts.push((share.share_id.clone(), count.rect));
                                    if count.clicked() {
                                        open_list = Some(share.share_id.clone());
                                    }
                                }
                                continue;
                            };
                            egui::ScrollArea::vertical()
                                .id_salt(("share_watchers", share.share_id.as_str()))
                                .max_height(list)
                                .auto_shrink([true, true])
                                .show(ui, |ui| {
                                    for watcher in &share.watchers {
                                        ui.horizontal(|ui| {
                                            ui.add_space(12.0);
                                            ui.label(
                                                egui::RichText::new(&watcher.name)
                                                    .color(colours.text2)
                                                    .size(super::theme::TEXT_LABEL),
                                            );
                                            if watcher.removing {
                                                ui.label(
                                                    egui::RichText::new(REMOVING)
                                                        .color(colours.text2)
                                                        .size(super::theme::TEXT_LABEL),
                                                );
                                            } else if ui.small_button(REMOVE).clicked() {
                                                sends.extend(
                                                    model.remove_watcher(
                                                        &share.share_id,
                                                        &watcher.id,
                                                    ),
                                                );
                                            }
                                        });
                                    }
                                });
                        }
                    });
                });
        });
    ui_state.local[0] = Some(area.response.rect);
    ui_state.stops = stops;
    ui_state.counts = counts;
    if open_list.is_some() {
        ui_state.watchers = open_list;
    }
    sends
}

/// The watchers of one display, in a dialog of their own that scrolls: the
/// way to Remove someone when the indicator has no room for the list.
fn watcher_list(
    ctx: &egui::Context,
    model: &mut ShareModel,
    ui_state: &mut ShareUi,
) -> Vec<ShareSend> {
    ui_state.removes.clear();
    let Some(share_id) = ui_state.watchers.clone() else {
        return Vec::new();
    };
    let Some(share) = model
        .shares()
        .iter()
        .find(|share| share.share_id == share_id)
        .cloned()
    else {
        ui_state.watchers = None;
        return Vec::new();
    };
    let height = (ctx.content_rect().height() - 140.0).clamp(60.0, 300.0);
    let mut sends = Vec::new();
    let mut removes = Vec::new();
    let mut done = false;
    let dialog = egui::Modal::new(egui::Id::new("share_watchers_dialog")).show(ctx, |ui| {
        let colours = super::theme::colours(ui);
        ui.set_max_width(360.0);
        ui.label(
            egui::RichText::new(watchers_title(share.display.session_monitor_id))
                .color(colours.text)
                .size(super::theme::TEXT_BODY + 2.0)
                .strong(),
        );
        ui.add_space(8.0);
        if share.watchers_unknown {
            // The broker is gone: no name is shown and none can be removed.
            ui.label(
                egui::RichText::new(WATCHERS_UNKNOWN)
                    .color(colours.text2)
                    .size(super::theme::TEXT_LABEL),
            );
        } else {
            egui::ScrollArea::vertical()
                .id_salt("share_watchers_dialog_scroll")
                .max_height(height)
                .auto_shrink([true, true])
                .show(ui, |ui| {
                    for watcher in &share.watchers {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(&watcher.name)
                                    .color(colours.text)
                                    .size(super::theme::TEXT_LABEL),
                            );
                            if watcher.removing {
                                ui.label(
                                    egui::RichText::new(REMOVING)
                                        .color(colours.text2)
                                        .size(super::theme::TEXT_LABEL),
                                );
                            } else {
                                let remove = ui.small_button(REMOVE);
                                removes.push((watcher.name.clone(), remove.rect));
                                if remove.clicked() {
                                    sends
                                        .extend(model.remove_watcher(&share.share_id, &watcher.id));
                                }
                            }
                        });
                    }
                });
        }
        ui.add_space(12.0);
        if secondary_button(ui, CLOSE, button_width(ui, &[CLOSE])).clicked() {
            done = true;
        }
    });
    if done || dialog.should_close() {
        ui_state.watchers = None;
    }
    ui_state.removes = removes;
    sends
}

fn prompt(ctx: &egui::Context, model: &mut ShareModel) -> Vec<ShareSend> {
    let Some(question) = model
        .front_prompt()
        .map(|prompt| prompt_text(&prompt.watcher.name, prompt.monitor_id))
    else {
        return Vec::new();
    };
    let mut allow = None;
    egui::Modal::new(egui::Id::new("share_watcher_prompt")).show(ctx, |ui| {
        let colours = super::theme::colours(ui);
        ui.set_max_width(420.0);
        ui.add(
            egui::Label::new(
                egui::RichText::new(question)
                    .color(colours.text)
                    .size(super::theme::TEXT_BODY + 2.0)
                    .strong(),
            )
            .wrap(),
        );
        ui.add_space(16.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = super::theme::BUTTON_GAP;
            // Decline is the default: an answer must be chosen on purpose.
            let decline = primary_button(ui, DECLINE, button_width(ui, &[DECLINE]));
            if decline.clicked() {
                allow = Some(false);
            }
            if secondary_button(ui, ALLOW, button_width(ui, &[ALLOW])).clicked() {
                allow = Some(true);
            }
        });
    });
    allow.map(|allow| model.decide(allow)).unwrap_or_default()
}

fn picker(ctx: &egui::Context, model: &mut ShareModel, ui_state: &mut ShareUi) -> Vec<ShareSend> {
    let Some(Picker { mut picked }) = ui_state.picker else {
        return Vec::new();
    };
    let choices = model.picker_choices();
    let mut confirm = false;
    let mut cancel = false;
    let dialog = egui::Modal::new(egui::Id::new("share_picker")).show(ctx, |ui| {
        let colours = super::theme::colours(ui);
        ui.set_max_width(460.0);
        ui.label(
            egui::RichText::new(SHARE_TITLE)
                .color(colours.text)
                .size(super::theme::TEXT_BODY + 4.0)
                .strong(),
        );
        ui.add_space(10.0);
        for choice in &choices {
            let id = choice.display.session_monitor_id;
            let mut text = choice_text(&choice.display);
            if choice.busy {
                text.push_str(" – already shared");
            }
            if ui
                .add_enabled(
                    !choice.busy,
                    egui::RadioButton::new(picked == Some(id), text),
                )
                .clicked()
            {
                picked = Some(id);
            }
        }
        ui.add_space(10.0);
        ui.add(
            egui::Label::new(
                egui::RichText::new(PICKER_NOTE)
                    .color(colours.text2)
                    .size(super::theme::TEXT_LABEL),
            )
            .wrap(),
        );
        ui.add_space(16.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = super::theme::BUTTON_GAP;
            let enabled = picked.is_some_and(|id| {
                choices
                    .iter()
                    .any(|choice| !choice.busy && choice.display.session_monitor_id == id)
            });
            ui.add_enabled_ui(enabled, |ui| {
                if primary_button(ui, SHARE_CONFIRM, button_width(ui, &[SHARE_CONFIRM])).clicked() {
                    confirm = true;
                }
            });
            if secondary_button(ui, SHARE_CANCEL, button_width(ui, &[SHARE_CANCEL])).clicked() {
                cancel = true;
            }
        });
    });
    if dialog.should_close() {
        cancel = true;
    }
    if confirm && let Some(id) = picked {
        ui_state.picker = None;
        return model.start(id);
    }
    ui_state.picker = (!cancel).then_some(Picker { picked });
    Vec::new()
}

/// A refusal or a share that ended on its own, in words, until read.
fn banner(ctx: &egui::Context, model: &mut ShareModel, picker_open: bool) -> Option<egui::Rect> {
    if picker_open {
        return None;
    }
    let words = model
        .refusal()
        .or_else(|| model.notice())
        .map(str::to_owned)?;
    let mut done = false;
    let area = egui::Area::new(egui::Id::new("share_notice"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 12.0))
        .show(ctx, |ui| {
            let colours = super::theme::colours(ui);
            egui::Frame::new()
                .fill(ui.visuals().window_fill)
                .stroke(ui.visuals().window_stroke)
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_max_width(420.0);
                    ui.add(egui::Label::new(egui::RichText::new(words).color(colours.text)).wrap());
                    if ui.small_button(OK).clicked() {
                        done = true;
                    }
                });
        });
    if done {
        model.dismiss_messages();
        return None;
    }
    Some(area.response.rect)
}

#[cfg(test)]
mod tests {
    use arcen_protocol::share::{
        ShareAvailableMsg, ShareDisplay, ShareId, ShareRefusedMsg, ShareStartedMsg,
    };

    use super::*;
    use crate::share::ShareVia;

    fn display(id: u16) -> ShareDisplay {
        ShareDisplay {
            session_monitor_id: id,
            name: "Display B".to_owned(),
            width_px: 3840,
            height_px: 2160,
            codec: "hevc".to_owned(),
            chroma: "420".to_owned(),
            bit_depth: 8,
            transfer: String::new(),
            primaries: String::new(),
            range: String::new(),
        }
    }

    fn model() -> ShareModel {
        let mut model = ShareModel::new(Some(ShareVia {
            broker_id: "office".to_owned(),
            server_name: "z8.example.internal".to_owned(),
        }));
        model.set_displays(vec![display(1), display(2)]);
        model.on_available(ShareAvailableMsg::offered());
        model
    }

    fn pass(
        ctx: &egui::Context,
        model: &mut ShareModel,
        state: &mut ShareUi,
        events: Vec<egui::Event>,
    ) -> Vec<ShareSend> {
        pass_sized(ctx, model, state, events, egui::vec2(1120.0, 760.0))
    }

    fn pass_sized(
        ctx: &egui::Context,
        model: &mut ShareModel,
        state: &mut ShareUi,
        events: Vec<egui::Event>,
        size: egui::Vec2,
    ) -> Vec<ShareSend> {
        let mut sends = Vec::new();
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..egui::RawInput::default()
            },
            |ui| sends.extend(render_share(ui.ctx(), model, state, Instant::now())),
        );
        sends
    }

    #[test]
    fn every_displays_stop_stays_reachable_in_a_small_window_with_many_watchers() {
        stops_are_reachable(egui::vec2(700.0, 320.0));
    }

    #[test]
    fn every_displays_stop_stays_reachable_in_a_large_window_with_many_watchers() {
        stops_are_reachable(egui::vec2(1120.0, 760.0));
    }

    /// Four displays shared, each with 256 watchers, in a window `size`:
    /// every Stop sharing is drawn inside it, and the last one works.
    fn stops_are_reachable(size: egui::Vec2) {
        use arcen_protocol::share::BrokerShareWatcherMsg;
        let ctx = egui::Context::default();
        let mut state = ShareUi::default();
        let mut model = ShareModel::new(Some(ShareVia {
            broker_id: "office".to_owned(),
            server_name: "z8.example.internal".to_owned(),
        }));
        model.set_displays((1..=4).map(display).collect());
        model.on_available(ShareAvailableMsg::offered());
        let mut ids = Vec::new();
        for monitor in 1..=4_u8 {
            model.start(u16::from(monitor));
            let share = ShareId::from_bytes(&[monitor; 16]);
            model.on_session_message(
                &serde_json::to_value(ShareStartedMsg::new(share.clone(), u16::from(monitor)))
                    .unwrap(),
            );
            for number in 0..256 {
                model.on_watcher(BrokerShareWatcherMsg::new(
                    share.clone(),
                    format!("w{number}"),
                    "Sam",
                ));
                let allowed = model.decide(true);
                model.send_result(&allowed[0], true);
            }
            ids.push(share);
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        pass_sized(&ctx, &mut model, &mut state, Vec::new(), size);
        pass_sized(&ctx, &mut model, &mut state, Vec::new(), size);
        let area = state.local_rects()[0].expect("the indicator is drawn");
        assert!(screen.contains_rect(area), "{area:?} inside {screen:?}");
        assert_eq!(state.stop_rects().len(), 4);
        for (_, rect) in state.stop_rects() {
            assert!(
                screen.contains_rect(*rect),
                "Stop at {rect:?} inside {screen:?}"
            );
        }
        // The last display's Stop works: it is clicked, and its share stops.
        let (last, rect) = state.stop_rects()[3].clone();
        let at = rect.center();
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut sends = pass_sized(
            &ctx,
            &mut model,
            &mut state,
            vec![egui::Event::PointerMoved(at), button(true)],
            size,
        );
        sends.extend(pass_sized(
            &ctx,
            &mut model,
            &mut state,
            vec![button(false)],
            size,
        ));
        sends.extend(pass_sized(&ctx, &mut model, &mut state, Vec::new(), size));
        let stopped: Vec<_> = sends
            .iter()
            .filter_map(|send| match send {
                ShareSend::Session(value) => {
                    arcen_protocol::share::ShareStopMsg::read(&value.to_string())
                }
                ShareSend::Broker { .. } => None,
            })
            .map(|message| message.share_id)
            .collect();
        assert_eq!(stopped, [last]);
    }

    fn click_at(
        ctx: &egui::Context,
        model: &mut ShareModel,
        state: &mut ShareUi,
        at: egui::Pos2,
        size: egui::Vec2,
    ) -> Vec<ShareSend> {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut sends = pass_sized(
            ctx,
            model,
            state,
            vec![egui::Event::PointerMoved(at), button(true)],
            size,
        );
        sends.extend(pass_sized(ctx, model, state, vec![button(false)], size));
        sends.extend(pass_sized(ctx, model, state, Vec::new(), size));
        sends
    }

    #[test]
    fn a_compact_count_opens_a_list_that_removes_the_last_watcher_without_resizing() {
        use arcen_protocol::share::{BrokerShareWatcherMsg, BrokerShareWatcherRemoveMsg};
        let ctx = egui::Context::default();
        let mut state = ShareUi::default();
        let mut model = ShareModel::new(Some(ShareVia {
            broker_id: "office".to_owned(),
            server_name: "z8.example.internal".to_owned(),
        }));
        model.set_displays((1..=4).map(display).collect());
        model.on_available(ShareAvailableMsg::offered());
        let mut last = None;
        for monitor in 1..=4_u8 {
            model.start(u16::from(monitor));
            let share = ShareId::from_bytes(&[monitor; 16]);
            model.on_session_message(
                &serde_json::to_value(ShareStartedMsg::new(share.clone(), u16::from(monitor)))
                    .unwrap(),
            );
            for number in 0..3 {
                model.on_watcher(BrokerShareWatcherMsg::new(
                    share.clone(),
                    format!("w{number}"),
                    format!("Sam{number}"),
                ));
                let allowed = model.decide(true);
                model.send_result(&allowed[0], true);
            }
            last = Some(share);
        }
        let size = egui::vec2(700.0, 320.0);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        pass_sized(&ctx, &mut model, &mut state, Vec::new(), size);
        pass_sized(&ctx, &mut model, &mut state, Vec::new(), size);
        // No room for lists: a count per display, the last display's among them.
        assert_eq!(state.count_rects().len(), 4);
        let (_, count) = state.count_rects()[3].clone();
        assert!(screen.contains_rect(count), "{count:?}");
        click_at(&ctx, &mut model, &mut state, count.center(), size);
        assert!(state.modal_open(&model), "the count opened the list");
        pass_sized(&ctx, &mut model, &mut state, Vec::new(), size);
        let names: Vec<_> = state
            .remove_rects()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(names, ["Sam0", "Sam1", "Sam2"]);
        for (_, rect) in state.remove_rects() {
            assert!(
                screen.contains_rect(*rect),
                "Remove at {rect:?} inside {screen:?}"
            );
        }
        let (_, remove) = state.remove_rects()[2].clone();
        let sends = click_at(&ctx, &mut model, &mut state, remove.center(), size);
        let removed: Vec<_> = sends
            .iter()
            .filter_map(|send| match send {
                ShareSend::Broker { text, .. } => BrokerShareWatcherRemoveMsg::read(text),
                ShareSend::Session(_) => None,
            })
            .map(|message| (message.share_id, message.watcher_id))
            .collect();
        assert_eq!(removed, [(last.unwrap(), "w2".to_owned())]);
        assert!(state.dismiss_modal(), "Esc closes the list");
    }

    #[test]
    fn an_open_watcher_list_shows_no_names_once_the_broker_is_gone() {
        use arcen_protocol::share::BrokerShareWatcherMsg;
        let ctx = egui::Context::default();
        let mut state = ShareUi::default();
        let mut model = ShareModel::new(Some(ShareVia {
            broker_id: "office".to_owned(),
            server_name: "z8.example.internal".to_owned(),
        }));
        model.set_displays((1..=4).map(display).collect());
        model.on_available(ShareAvailableMsg::offered());
        for monitor in 1..=4_u8 {
            model.start(u16::from(monitor));
            let share = ShareId::from_bytes(&[monitor; 16]);
            model.on_session_message(
                &serde_json::to_value(ShareStartedMsg::new(share.clone(), u16::from(monitor)))
                    .unwrap(),
            );
            model.on_watcher(BrokerShareWatcherMsg::new(share, "w0", "Sam"));
            let allowed = model.decide(true);
            model.send_result(&allowed[0], true);
        }
        let size = egui::vec2(700.0, 320.0);
        pass_sized(&ctx, &mut model, &mut state, Vec::new(), size);
        pass_sized(&ctx, &mut model, &mut state, Vec::new(), size);
        let (_, count) = state.count_rects()[3].clone();
        click_at(&ctx, &mut model, &mut state, count.center(), size);
        pass_sized(&ctx, &mut model, &mut state, Vec::new(), size);
        assert_eq!(state.remove_rects().len(), 1, "the list is open");
        model.broker_lost();
        pass_sized(&ctx, &mut model, &mut state, Vec::new(), size);
        assert!(
            state.remove_rects().is_empty(),
            "no Remove without the broker"
        );
        assert!(
            state.modal_open(&model),
            "the dialog says why, and Close shuts it"
        );
    }

    #[test]
    fn the_words_are_plain() {
        assert_eq!(indicator_text(2), "Sharing display 2");
        assert_eq!(prompt_text("Sam", 2), "Sam wants to watch display 2");
        assert_eq!(
            choice_text(&display(2)),
            "Display 2: Display B (3840 × 2160)"
        );
    }

    #[test]
    fn the_picker_opens_only_for_an_offered_button_and_closes_when_it_goes() {
        let ctx = egui::Context::default();
        let mut state = ShareUi::default();
        let mut blocked = ShareModel::new(Some(ShareVia {
            broker_id: "office".to_owned(),
            server_name: "z8.example.internal".to_owned(),
        }));
        blocked.on_available(ShareAvailableMsg::unavailable(Some(
            "This computer's administrator has turned sharing off.".to_owned(),
        )));
        state.open_picker(&blocked);
        assert!(!state.picker_open());

        let mut model = model();
        state.open_picker(&model);
        assert!(state.picker_open());
        assert!(pass(&ctx, &mut model, &mut state, Vec::new()).is_empty());
        model.on_available(ShareAvailableMsg::unavailable(None));
        pass(&ctx, &mut model, &mut state, Vec::new());
        assert!(!state.picker_open());
    }

    #[test]
    fn the_indicator_and_the_prompt_draw_without_a_share_being_dismissable() {
        let ctx = egui::Context::default();
        let mut state = ShareUi::default();
        let mut model = model();
        model.start(2);
        let share = ShareId::from_bytes(&[1; 16]);
        model.on_session_message(
            &serde_json::to_value(ShareStartedMsg::new(share.clone(), 2)).unwrap(),
        );
        model.on_watcher(arcen_protocol::share::BrokerShareWatcherMsg::new(
            share, "w1", "Sam",
        ));
        assert!(pass(&ctx, &mut model, &mut state, Vec::new()).is_empty());
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        pass(&ctx, &mut model, &mut state, vec![escape]);
        assert!(model.is_sharing(), "nothing but Stop sharing ends it");
        assert!(model.front_prompt().is_some(), "Escape answers nothing");
    }

    #[test]
    fn a_refusal_shows_its_words_until_read() {
        let ctx = egui::Context::default();
        let mut state = ShareUi::default();
        let mut model = model();
        model.start(1);
        model.on_session_message(
            &serde_json::to_value(
                ShareRefusedMsg::new("That display is not part of this session.").unwrap(),
            )
            .unwrap(),
        );
        assert!(model.refusal().is_some());
        pass(&ctx, &mut model, &mut state, Vec::new());
        assert!(model.refusal().is_some(), "still shown until OK");
    }
}
