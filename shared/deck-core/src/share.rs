// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Deck's side of sharing one display through a paired broker (ADR 0037).
//!
//! [`ShareModel`] is the whole decision-making of the feature, with no I/O and
//! no clock of its own: a shell feeds it what the Pier said on the control
//! lane ([`ShareModel::on_session_message`]), what the broker said
//! ([`ShareModel::on_watcher`]) and what the user chose, and sends what it
//! hands back ([`ShareSend`]): a record for the session's control lane or a
//! record for the broker's conversation. Nothing here talks to a socket, so a
//! Deck on any operating system gets the same buttons, the same messages and
//! the same endings.
//!
//! A session that did not come through a broker ([`ShareVia`] is `None`) has
//! no sharing: the button is hidden and nothing is ever sent, whatever the
//! Pier says.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use arcen_protocol::messages::msg_type;
use arcen_protocol::share::{
    BrokerShareEndMsg, BrokerShareOfferMsg, BrokerShareWatcherDecisionMsg, BrokerShareWatcherMsg,
    BrokerShareWatcherRemoveMsg, SHARE_AVAILABLE, SHARE_ENDED, SHARE_REFUSED, SHARE_STARTED,
    SHARE_STATS, ShareAvailableMsg, ShareDisplay, ShareEndReason, ShareEndedMsg, ShareId,
    ShareRefusedMsg, ShareStartMsg, ShareStartedMsg, ShareStatsMsg, ShareStopMsg,
};
use serde_json::Value;

/// What the picker says under its list (ADR 0037 decision 5).
pub const PICKER_NOTE: &str =
    "People you allow will see this display. Your other displays, keyboard and mouse stay private.";

/// How long the Deck waits for the Pier to confirm Stop sharing before it
/// tells the broker the share is over anyway.
pub const STOP_ANSWER_WAIT: Duration = Duration::from_secs(5);

/// What the Deck says when the broker is lost while a display is shared.
pub const BROKER_LOST_NOTICE: &str = "The connection to your broker was lost. Stopping sharing was requested; it is not confirmed yet, and who is watching is not known.";

/// How long a start the Pier has not answered keeps its display busy.
pub const START_ANSWER_WAIT: Duration = Duration::from_secs(15);

/// What the Deck says when the Pier did not answer a start.
pub const START_UNANSWERED: &str = "The computer did not answer. Try sharing again.";

/// What the Deck says when Stop sharing has not been confirmed in time.
pub const STOP_SLOW_NOTICE: &str =
    "The computer has not confirmed that sharing stopped. Choose Stop sharing again.";

/// What the Deck says when Stop sharing did not reach the computer.
pub const STOP_FAILED: &str = "Stop sharing did not reach the computer. Choose it again.";

/// What the Deck says when Share did not reach the computer.
pub const START_FAILED: &str = "Sharing could not start: the request did not reach the computer.";

/// What the Deck says when a Pier starts a share the Deck did not ask for.
const UNASKED_SHARE_NOTICE: &str = "A share the Deck did not ask for was stopped.";

/// The most watchers the Deck keeps for one share (the broker enforces its
/// own limit; this only bounds the Deck's memory).
const MAX_WATCHERS: usize = 256;
/// The most prompts waiting for an answer at once.
const MAX_PROMPTS: usize = 32;

/// One `share_start` sent and not yet answered.
#[derive(Debug, Clone, Copy)]
struct StartRequest {
    monitor_id: u16,
    since: Instant,
    /// Gave up waiting: kept only to take its late answer.
    expired: bool,
}

/// How long a tombstone of a start that timed out keeps its place in line.
const TOMBSTONE_LIFE: Duration = Duration::from_secs(120);

/// The broker a session came through: the saved connection it is signed in
/// to and the machine's server name, as the broker listed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareVia {
    pub broker_id: String,
    pub server_name: String,
}

/// Whether and how the Share button shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareButton {
    /// No button: a direct session, a Pier that never said, or one that said
    /// sharing is not on offer and gave no reason.
    Hidden,
    /// A disabled button with the Pier's reason, in words.
    Blocked { reason: String },
    /// An enabled button.
    Offered,
}

/// A record the shell must send.
#[derive(Debug, Clone, PartialEq)]
pub enum ShareSend {
    /// On the session's control lane. Dropped by the shell when the session
    /// is already gone.
    Session(Value),
    /// On the existing broker connection of [`ShareVia::broker_id`].
    Broker { broker_id: String, text: String },
}

impl ShareSend {
    /// The record's `type`, for tests and logs.
    #[must_use]
    pub fn kind(&self) -> Option<String> {
        match self {
            Self::Session(value) => msg_type(value).map(str::to_owned),
            Self::Broker { text, .. } => serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|value| msg_type(&value).map(str::to_owned)),
        }
    }
}

/// Someone who may watch, as the broker named them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watcher {
    pub id: String,
    pub name: String,
    /// Remove was chosen and the broker has not yet been sent it.
    pub removing: bool,
}

/// A watcher waiting for Allow or Decline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatcherPrompt {
    pub share_id: ShareId,
    pub watcher: Watcher,
    /// The shared display's number, for "wants to watch display 2".
    pub monitor_id: u16,
}

/// One display being shared.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveShare {
    pub share_id: ShareId,
    pub display: ShareDisplay,
    pub watchers: Vec<Watcher>,
    /// Set once Stop sharing was chosen and the Pier has not yet confirmed.
    pub stopping_since: Option<Instant>,
    /// What the Pier last said this share's queue did.
    pub stats: Option<ShareStatsMsg>,
    /// The broker is gone, so who is watching is not known.
    pub watchers_unknown: bool,
}

/// One line of the picker.
#[derive(Debug, Clone, PartialEq)]
pub struct PickerChoice {
    pub display: ShareDisplay,
    /// Already shared, or being started: not offered again.
    pub busy: bool,
}

/// The Deck's state of sharing for one session.
#[derive(Debug, Default)]
pub struct ShareModel {
    via: Option<ShareVia>,
    availability: Option<ShareAvailableMsg>,
    displays: Vec<ShareDisplay>,
    /// Every `share_start` sent, oldest first, until it is answered. The
    /// Pier answers in order, and an answer names no request, so one that
    /// timed out stays in line as a tombstone: its late refusal is then
    /// spent on it and cannot cancel a newer start.
    starting: Vec<StartRequest>,
    shares: Vec<LiveShare>,
    prompts: VecDeque<WatcherPrompt>,
    refusal: Option<String>,
    notice: Option<String>,
    /// Watchers allowed in a decision not yet taken by the broker's link.
    allowing: Vec<(ShareId, Watcher)>,
}

fn session_record<T: serde::Serialize>(message: &T) -> Option<ShareSend> {
    serde_json::to_value(message).ok().map(ShareSend::Session)
}

impl ShareModel {
    /// A session's sharing: `via` is the broker the session came through,
    /// `None` for a direct session.
    #[must_use]
    pub fn new(via: Option<ShareVia>) -> Self {
        Self {
            via,
            ..Self::default()
        }
    }

    fn broker_record(&self, text: String) -> Option<ShareSend> {
        self.via.as_ref().map(|via| ShareSend::Broker {
            broker_id: via.broker_id.clone(),
            text,
        })
    }

    /// The broker this session came through, if any.
    #[must_use]
    pub const fn via(&self) -> Option<&ShareVia> {
        self.via.as_ref()
    }

    /// Replaces the displays the session is being served (what the picker
    /// lists), each with the contract its frames carry.
    pub fn set_displays(&mut self, displays: Vec<ShareDisplay>) {
        self.displays = displays;
    }

    /// The Share button now.
    #[must_use]
    pub fn button(&self) -> ShareButton {
        if self.via.is_none() {
            return ShareButton::Hidden;
        }
        match &self.availability {
            Some(message) if message.available => ShareButton::Offered,
            Some(ShareAvailableMsg {
                reason: Some(reason),
                ..
            }) => ShareButton::Blocked {
                reason: reason.clone(),
            },
            _ => ShareButton::Hidden,
        }
    }

    /// The picker's lines: every served display, each marked when it is
    /// already shared or being started.
    #[must_use]
    pub fn picker_choices(&self) -> Vec<PickerChoice> {
        self.displays
            .iter()
            .map(|display| PickerChoice {
                busy: self.is_shared_or_starting(display.session_monitor_id),
                display: display.clone(),
            })
            .collect()
    }

    fn is_shared_or_starting(&self, monitor_id: u16) -> bool {
        self.starting
            .iter()
            .any(|request| !request.expired && request.monitor_id == monitor_id)
            || self
                .shares
                .iter()
                .any(|share| share.display.session_monitor_id == monitor_id)
    }

    /// The displays being shared, oldest first.
    #[must_use]
    pub fn shares(&self) -> &[LiveShare] {
        &self.shares
    }

    /// Whether any display is shared (the indicator shows).
    #[must_use]
    pub fn is_sharing(&self) -> bool {
        !self.shares.is_empty()
    }

    /// Whether the shell must keep painting: something is shared, being
    /// started or being asked.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.is_sharing()
            || self.starting.iter().any(|request| !request.expired)
            || !self.prompts.is_empty()
    }

    /// The watcher waiting longest for an answer.
    #[must_use]
    pub fn front_prompt(&self) -> Option<&WatcherPrompt> {
        self.prompts.front()
    }

    /// Why the last start was refused, in the Pier's words.
    #[must_use]
    pub fn refusal(&self) -> Option<&str> {
        self.refusal.as_deref()
    }

    /// Why the last share ended, when the user did not choose it.
    #[must_use]
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// The user has read the refusal or the notice.
    pub fn dismiss_messages(&mut self) {
        self.refusal = None;
        self.notice = None;
    }

    /// What the Pier's `share_available` last said.
    pub fn on_available(&mut self, message: ShareAvailableMsg) {
        self.availability = Some(message);
    }

    /// The user chose a display in the picker. Sends `share_start` only when
    /// the button is offered, the display is served and not already shared.
    pub fn start(&mut self, monitor_id: u16) -> Vec<ShareSend> {
        if self.button() != ShareButton::Offered
            || !self
                .displays
                .iter()
                .any(|display| display.session_monitor_id == monitor_id)
            || self.is_shared_or_starting(monitor_id)
        {
            return Vec::new();
        }
        self.refusal = None;
        self.notice = None;
        self.starting.push(StartRequest {
            monitor_id,
            since: Instant::now(),
            expired: false,
        });
        session_record(&ShareStartMsg::new(monitor_id))
            .into_iter()
            .collect()
    }

    /// One record from the Pier's control lane. Anything that is not a share
    /// record, or that this session cannot use, changes nothing.
    pub fn on_session_message(&mut self, value: &Value) -> Vec<ShareSend> {
        if self.via.is_none() {
            return Vec::new();
        }
        let Ok(text) = serde_json::to_string(value) else {
            return Vec::new();
        };
        match msg_type(value) {
            Some(SHARE_AVAILABLE) => {
                if let Some(message) = ShareAvailableMsg::read(&text) {
                    self.on_available(message);
                }
                Vec::new()
            }
            Some(SHARE_STARTED) => ShareStartedMsg::read(&text)
                .map(|message| self.on_started(message))
                .unwrap_or_default(),
            Some(SHARE_REFUSED) => {
                if let Some(message) = ShareRefusedMsg::read(&text) {
                    self.on_refused(&message);
                }
                Vec::new()
            }
            Some(SHARE_ENDED) => ShareEndedMsg::read(&text)
                .map(|message| self.on_ended(&message))
                .unwrap_or_default(),
            Some(SHARE_STATS) => {
                // One row per share: a record without its share is not shown.
                if let Some(message) = ShareStatsMsg::read(&text)
                    && let Some(id) = message.share_id.clone()
                    && let Some(share) = self.shares.iter_mut().find(|share| share.share_id == id)
                {
                    share.stats = Some(message);
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn on_started(&mut self, message: ShareStartedMsg) -> Vec<ShareSend> {
        // A share the Deck already shows, told again (the Pier repeats its
        // lifecycle records after a backlog), is no news: it is neither
        // offered to the broker twice nor stopped.
        if self
            .shares
            .iter()
            .any(|share| share.share_id == message.share_id)
        {
            return Vec::new();
        }
        let monitor_id = message.session_monitor_id;
        let display = self
            .displays
            .iter()
            .find(|display| display.session_monitor_id == monitor_id)
            .cloned();
        let asked = self
            .starting
            .iter()
            .position(|request| !request.expired && request.monitor_id == monitor_id);
        if asked.is_none() {
            // The late answer of a start that timed out: it is answered now,
            // so it must not stay in line to swallow a later refusal.
            if let Some(position) = self
                .starting
                .iter()
                .position(|request| request.expired && request.monitor_id == monitor_id)
            {
                self.retire_request(position);
            }
        }
        let adopted_replay = message.replay && asked.is_none();
        let asked_and_listed = asked.is_some() && display.is_some();
        if !adopted_replay && !asked_and_listed {
            // A share the Deck did not ask for must not run unseen.
            self.notice = Some(UNASKED_SHARE_NOTICE.to_owned());
            return session_record(&ShareStopMsg::new(message.share_id))
                .into_iter()
                .collect();
        }
        if let Some(position) = asked {
            self.retire_request(position);
        }
        // A start the Pier says again for a share the Deck does not know
        // (the first answer was lost) is a live share: it is shown, so it
        // can be stopped, and offered like any other when its display is
        // known.
        let offered = display.is_some();
        let display = display.unwrap_or_else(|| ShareDisplay {
            session_monitor_id: monitor_id,
            name: format!("Display {monitor_id}"),
            width_px: 0,
            height_px: 0,
            codec: String::new(),
            chroma: String::new(),
            bit_depth: 0,
            transfer: String::new(),
            primaries: String::new(),
            range: String::new(),
        });
        let mut sends = Vec::new();
        if offered && let Some(via) = &self.via {
            let offer = BrokerShareOfferMsg::new(
                via.server_name.clone(),
                message.share_id.clone(),
                display.clone(),
            );
            sends.extend(self.broker_record(offer.to_text()));
        }
        self.shares.push(LiveShare {
            share_id: message.share_id,
            display,
            watchers: Vec::new(),
            stopping_since: None,
            stats: None,
            watchers_unknown: !offered,
        });
        sends
    }

    /// Takes the request at `position` out of line, with the requests before
    /// it that had timed out: answers come in order, so those will not be
    /// answered any more. Live requests before it keep waiting.
    fn retire_request(&mut self, position: usize) {
        let waiting = std::mem::take(&mut self.starting);
        self.starting = waiting
            .into_iter()
            .enumerate()
            .filter(|(index, request)| {
                *index != position && !(*index < position && request.expired)
            })
            .map(|(_, request)| request)
            .collect();
    }

    fn on_refused(&mut self, message: &ShareRefusedMsg) {
        // A refusal that names its display belongs to the oldest request in
        // line for that display (a start that timed out takes its own late
        // refusal), and to no other. One that names none falls back to the
        // oldest request in line, as the Pier answers in order.
        let position = match message.session_monitor_id {
            Some(monitor) => self
                .starting
                .iter()
                .position(|request| request.monitor_id == monitor),
            None => (!self.starting.is_empty()).then_some(0),
        };
        let Some(position) = position else {
            return;
        };
        let request = self.starting.remove(position);
        if !request.expired {
            self.refusal = Some(message.reason.clone());
        }
    }

    fn on_ended(&mut self, message: &ShareEndedMsg) -> Vec<ShareSend> {
        let Some(share) = self.take_share(&message.share_id) else {
            return Vec::new();
        };
        if message.reason != ShareEndReason::Stopped && share.stopping_since.is_none() {
            self.notice = Some(ended_words(
                message.reason,
                share.display.session_monitor_id,
            ));
        }
        self.broker_record(BrokerShareEndMsg::new(share.share_id).to_text())
            .into_iter()
            .collect()
    }

    fn take_share(&mut self, share_id: &ShareId) -> Option<LiveShare> {
        let position = self
            .shares
            .iter()
            .position(|share| &share.share_id == share_id)?;
        self.prompts.retain(|prompt| &prompt.share_id != share_id);
        self.allowing.retain(|(allowed, _)| allowed != share_id);
        Some(self.shares.remove(position))
    }

    /// The broker's `broker_share_watcher`: a prompt, for a live share only.
    pub fn on_watcher(&mut self, message: BrokerShareWatcherMsg) {
        let Some(share) = self
            .shares
            .iter()
            .find(|share| share.share_id == message.share_id)
        else {
            return;
        };
        let known = share
            .watchers
            .iter()
            .any(|watcher| watcher.id == message.watcher_id)
            || self.prompts.iter().any(|prompt| {
                prompt.share_id == message.share_id && prompt.watcher.id == message.watcher_id
            });
        if known || self.prompts.len() >= MAX_PROMPTS {
            return;
        }
        self.prompts.push_back(WatcherPrompt {
            monitor_id: share.display.session_monitor_id,
            share_id: message.share_id,
            watcher: Watcher {
                id: message.watcher_id,
                name: message.name,
                removing: false,
            },
        });
    }

    /// Reads a broker record that is a `broker_share_watcher`.
    pub fn on_broker_text(&mut self, text: &str) {
        if let Some(message) = BrokerShareWatcherMsg::read(text) {
            self.on_watcher(message);
        }
    }

    /// The user answered the front prompt. Someone is allowed in only when
    /// the broker is sent the answer ([`Self::send_result`]); past
    /// [`MAX_WATCHERS`] the answer sent is Decline, and the user is told.
    pub fn decide(&mut self, allow: bool) -> Vec<ShareSend> {
        let Some(prompt) = self.prompts.pop_front() else {
            return Vec::new();
        };
        let full = self
            .shares
            .iter()
            .find(|share| share.share_id == prompt.share_id)
            .is_none_or(|share| share.watchers.len() + self.allowing.len() >= MAX_WATCHERS);
        let allow = allow && !full;
        if allow {
            self.allowing
                .push((prompt.share_id.clone(), prompt.watcher.clone()));
        } else if full {
            self.notice = Some(format!(
                "Too many people are watching display {}, so {} was declined.",
                prompt.monitor_id, prompt.watcher.name
            ));
        }
        let decision =
            BrokerShareWatcherDecisionMsg::new(prompt.share_id, prompt.watcher.id, allow);
        self.broker_record(decision.to_text()).into_iter().collect()
    }

    /// The user chose Remove. The row stays, marked, until the broker is
    /// sent the request ([`Self::send_result`]).
    pub fn remove_watcher(&mut self, share_id: &ShareId, watcher_id: &str) -> Vec<ShareSend> {
        let Some(watcher) = self
            .shares
            .iter_mut()
            .find(|share| &share.share_id == share_id)
            .and_then(|share| {
                share
                    .watchers
                    .iter_mut()
                    .find(|watcher| watcher.id == watcher_id && !watcher.removing)
            })
        else {
            return Vec::new();
        };
        watcher.removing = true;
        self.broker_record(BrokerShareWatcherRemoveMsg::new(share_id.clone(), watcher_id).to_text())
            .into_iter()
            .collect()
    }

    /// The user chose Stop sharing. The indicator stays until the Pier
    /// confirms with `share_ended` or the session is torn down; it says
    /// Stopping meanwhile.
    pub fn stop(&mut self, share_id: &ShareId, now: Instant) -> Vec<ShareSend> {
        let Some(share) = self
            .shares
            .iter_mut()
            .find(|share| &share.share_id == share_id)
        else {
            return Vec::new();
        };
        if share.stopping_since.is_some() {
            return Vec::new();
        }
        share.stopping_since = Some(now);
        session_record(&ShareStopMsg::new(share_id.clone()))
            .into_iter()
            .collect()
    }

    /// A Stop sharing the Pier has not confirmed in [`STOP_ANSWER_WAIT`]
    /// leaves the indicator up, says so, and lets the user choose it again.
    pub fn tick(&mut self, now: Instant) {
        let mut gave_up = false;
        for request in &mut self.starting {
            if !request.expired && now.saturating_duration_since(request.since) >= START_ANSWER_WAIT
            {
                request.expired = true;
                gave_up = true;
            }
        }
        self.starting.retain(|request| {
            !request.expired || now.saturating_duration_since(request.since) < TOMBSTONE_LIFE
        });
        if gave_up {
            self.refusal = Some(START_UNANSWERED.to_owned());
        }
        let mut slow = false;
        for share in &mut self.shares {
            if share
                .stopping_since
                .is_some_and(|since| now.saturating_duration_since(since) >= STOP_ANSWER_WAIT)
            {
                share.stopping_since = None;
                slow = true;
            }
        }
        if slow {
            self.notice = Some(STOP_SLOW_NOTICE.to_owned());
        }
    }

    /// What became of a record [`ShareSend`] named: `accepted` is whether
    /// the session or the broker's connection took it. State that depends
    /// on a record changes only when it was accepted, and a failure is shown
    /// and undone. Returns what must be sent because of it.
    pub fn send_result(&mut self, send: &ShareSend, accepted: bool) -> Vec<ShareSend> {
        match send {
            ShareSend::Session(value) => self.session_send_result(value, accepted),
            ShareSend::Broker { text, .. } => self.broker_send_result(text, accepted),
        }
    }

    fn session_send_result(&mut self, value: &Value, accepted: bool) -> Vec<ShareSend> {
        if accepted {
            return Vec::new();
        }
        let Ok(text) = serde_json::to_string(value) else {
            return Vec::new();
        };
        if let Some(start) = ShareStartMsg::read(&text) {
            // Never sent: no answer is coming for the newest such request.
            if let Some(position) = self.starting.iter().rposition(|request| {
                !request.expired && request.monitor_id == start.session_monitor_id
            }) {
                self.starting.remove(position);
            }
            self.refusal = Some(START_FAILED.to_owned());
        } else if let Some(stop) = ShareStopMsg::read(&text)
            && let Some(share) = self
                .shares
                .iter_mut()
                .find(|share| share.share_id == stop.share_id)
        {
            share.stopping_since = None;
            self.notice = Some(STOP_FAILED.to_owned());
        }
        Vec::new()
    }

    fn broker_send_result(&mut self, text: &str, accepted: bool) -> Vec<ShareSend> {
        if let Some(offer) = BrokerShareOfferMsg::read(text) {
            // A broker that cannot take the offer cannot approve or remove
            // anyone either: the share stops.
            if accepted {
                return Vec::new();
            }
            let monitor = offer.display.session_monitor_id;
            // The session lives, so the row stays, stopping, until the Pier
            // confirms the end or the session is torn down; a Stop that is
            // refused or unconfirmed can be chosen again.
            let sends = self.begin_stop(&offer.share_id).into_iter().collect();
            if let Some(share) = self
                .shares
                .iter_mut()
                .find(|share| share.share_id == offer.share_id)
            {
                share.watchers_unknown = true;
            }
            self.notice = Some(format!(
                "Sharing display {monitor} could not start: your broker did not take it. Stopping was requested; it is not confirmed yet."
            ));
            return sends;
        }
        if let Some(decision) = BrokerShareWatcherDecisionMsg::read(text) {
            let position = self.allowing.iter().position(|(share_id, watcher)| {
                *share_id == decision.share_id && watcher.id == decision.watcher_id
            });
            if let Some(position) = position {
                let (share_id, watcher) = self.allowing.remove(position);
                if accepted {
                    if let Some(share) = self
                        .shares
                        .iter_mut()
                        .find(|share| share.share_id == share_id)
                    {
                        share.watchers.push(watcher);
                    }
                } else {
                    self.notice = Some(format!("{} could not be let in. Try again.", watcher.name));
                }
            } else if !accepted {
                self.notice = Some("Your answer did not reach your broker.".to_owned());
            }
            return Vec::new();
        }
        if let Some(remove) = BrokerShareWatcherRemoveMsg::read(text)
            && let Some(share) = self
                .shares
                .iter_mut()
                .find(|share| share.share_id == remove.share_id)
        {
            if accepted {
                share
                    .watchers
                    .retain(|watcher| watcher.id != remove.watcher_id);
            } else if let Some(watcher) = share
                .watchers
                .iter_mut()
                .find(|watcher| watcher.id == remove.watcher_id)
            {
                watcher.removing = false;
                self.notice = Some(format!("{} could not be removed. Try again.", watcher.name));
            }
        }
        Vec::new()
    }

    /// Stops every share at once: the Deck signed out, the session locked or
    /// disconnected. Each share gets `share_stop` (the shell drops it when
    /// the session is gone) and `broker_share_end`; nothing waits for an
    /// answer.
    pub fn end_all(&mut self, notice: Option<&str>) -> Vec<ShareSend> {
        let mut sends = Vec::new();
        for share in std::mem::take(&mut self.shares) {
            sends.extend(session_record(&ShareStopMsg::new(share.share_id.clone())));
            sends.extend(self.broker_record(BrokerShareEndMsg::new(share.share_id).to_text()));
        }
        self.starting.clear();
        self.prompts.clear();
        self.allowing.clear();
        if let Some(words) = notice {
            self.notice = Some(words.to_owned());
        }
        sends
    }

    /// The session is over: what the Pier said about it and what was shown
    /// are forgotten (the broker it came through is kept, a resumed session
    /// is offered sharing again when its Pier says so). Stop shares first
    /// ([`Self::end_all`]).
    pub fn forget_session(&mut self) {
        let via = self.via.take();
        *self = Self::new(via);
    }

    /// The broker connection was lost or signed out: nothing can approve or
    /// remove watchers any more, so every share stops.
    ///
    /// The session itself is still there, so this is not a teardown
    /// ([`Self::end_all`]): each share is asked to stop and its row stays,
    /// stopping, until the Pier confirms the end or the session is torn
    /// down. A Stop the session refuses, or the Pier does not confirm, is
    /// shown and can be chosen again.
    pub fn broker_lost(&mut self) -> Vec<ShareSend> {
        if !self.is_active() {
            return Vec::new();
        }
        let ids: Vec<ShareId> = self
            .shares
            .iter()
            .map(|share| share.share_id.clone())
            .collect();
        let mut sends = Vec::new();
        for id in &ids {
            sends.extend(self.begin_stop(id));
            if let Some(share) = self.shares.iter_mut().find(|share| &share.share_id == id) {
                // Nobody can be approved or removed without the broker, and
                // who is watching is not known until the share ends.
                share.watchers_unknown = true;
            }
        }
        self.starting.clear();
        self.prompts.clear();
        self.allowing.clear();
        self.notice = Some(BROKER_LOST_NOTICE.to_owned());
        sends
    }

    /// Marks `share_id` stopping and returns the `share_stop` for it; nothing
    /// when it is not live or is already stopping.
    fn begin_stop(&mut self, share_id: &ShareId) -> Option<ShareSend> {
        let share = self
            .shares
            .iter_mut()
            .find(|share| &share.share_id == share_id)?;
        if share.stopping_since.is_some() {
            return None;
        }
        share.stopping_since = Some(Instant::now());
        session_record(&ShareStopMsg::new(share_id.clone()))
    }

    /// The rows Stream Statistics shows while displays are shared: one per
    /// share, by the display's number.
    #[must_use]
    pub fn stats_rows(&self) -> Vec<String> {
        self.shares
            .iter()
            .map(|share| {
                let id = share.display.session_monitor_id;
                if share.watchers_unknown {
                    // The broker is gone: what it counted is not known, and
                    // the Pier's counters say nothing about it.
                    let stopping = if share.stopping_since.is_some() {
                        "stopping was requested, "
                    } else {
                        ""
                    };
                    return format!("Sharing display {id}: {stopping}who is watching is not known");
                }
                let people = match share.watchers.len() {
                    0 => "no one watching".to_owned(),
                    1 => "1 watching".to_owned(),
                    count => format!("{count} watching"),
                };
                let Some(stats) = &share.stats else {
                    return format!("Sharing display {id}: {people}");
                };
                let skipping = if stats.skipping { ", catching up" } else { "" };
                format!(
                    "Sharing display {id}: {people}, {} sent, {} catch-ups, {} waiting{skipping}",
                    human_bytes(stats.sent_bytes),
                    stats.dropped_to_key_frame,
                    stats.queue_depth,
                )
            })
            .collect()
    }
}

fn codec_token(codec: arcen_media::VideoCodec) -> &'static str {
    use arcen_media::VideoCodec;
    match codec {
        VideoCodec::Jpeg => "jpeg",
        VideoCodec::H264 => "h264",
        VideoCodec::H265 => "hevc",
        VideoCodec::Vp9 => "vp9",
        VideoCodec::Av1 => "av1",
    }
}

fn chroma_token(chroma: arcen_media::ChromaSubsampling) -> &'static str {
    use arcen_media::ChromaSubsampling;
    match chroma {
        ChromaSubsampling::Yuv420 => "420",
        ChromaSubsampling::Yuv422 => "422",
        ChromaSubsampling::Yuv444 => "444",
    }
}

fn transfer_token(transfer: arcen_media::TransferCharacteristics) -> &'static str {
    use arcen_media::TransferCharacteristics;
    match transfer {
        TransferCharacteristics::Bt709 => "bt709",
        TransferCharacteristics::Srgb => "srgb",
        TransferCharacteristics::Pq => "pq",
        TransferCharacteristics::Hlg => "hlg",
    }
}

fn primaries_token(primaries: arcen_media::ColorPrimaries) -> &'static str {
    use arcen_media::ColorPrimaries;
    match primaries {
        ColorPrimaries::Bt709 => "bt709",
        ColorPrimaries::Bt2020 => "bt2020",
        ColorPrimaries::DisplayP3 => "display_p3",
    }
}

fn range_token(range: arcen_media::ColorRange) -> &'static str {
    use arcen_media::ColorRange;
    match range {
        ColorRange::Limited => "limited",
        ColorRange::Full => "full",
    }
}

/// The displays a multi-monitor session is served, as the picker lists and
/// the broker is told them: each plan's size and the video contract its
/// frames carry (what the Deck received, not what it asked for).
#[must_use]
pub fn displays_from_plans(plans: &[arcen_media::RegionMediaPlan]) -> Vec<ShareDisplay> {
    plans
        .iter()
        .map(|plan| {
            let video = plan.video;
            let id = plan.session_monitor_id.get();
            ShareDisplay {
                session_monitor_id: id,
                name: format!("Display {id}"),
                width_px: plan.width,
                height_px: plan.height,
                codec: codec_token(video.codec).to_owned(),
                chroma: chroma_token(video.chroma).to_owned(),
                bit_depth: u8::try_from(video.bit_depth.bits()).unwrap_or(8),
                transfer: transfer_token(video.transfer).to_owned(),
                primaries: primaries_token(video.primaries).to_owned(),
                range: range_token(video.range).to_owned(),
            }
        })
        .collect()
}

/// The one display of a session served as a single stream, from what the
/// Pier's hello says it serves. `None` when the hello names no codec or
/// chroma this Deck knows: what is not known is not offered.
#[must_use]
pub fn display_from_hello(
    hello: &arcen_protocol::messages::ServerHelloMsg,
) -> Option<ShareDisplay> {
    let axes = arcen_media::colour_check::ColourAxes::from_hello(hello);
    let id = arcen_protocol::share::SINGLE_STREAM_SESSION_MONITOR_ID;
    let display = ShareDisplay {
        session_monitor_id: id,
        name: format!("Display {id}"),
        width_px: hello.screen_width,
        height_px: hello.screen_height,
        codec: codec_token(axes.codec?).to_owned(),
        chroma: chroma_token(axes.chroma?).to_owned(),
        bit_depth: axes
            .bit_depth
            .and_then(|depth| u8::try_from(depth.bits()).ok())
            .unwrap_or(0),
        transfer: axes
            .transfer
            .map(transfer_token)
            .unwrap_or_default()
            .to_owned(),
        primaries: axes
            .primaries
            .map(primaries_token)
            .unwrap_or_default()
            .to_owned(),
        range: axes.range.map(range_token).unwrap_or_default().to_owned(),
    };
    display.validate().ok()?;
    Some(display)
}

impl ShareVia {
    /// The broker a connection came through: its saved connection and the
    /// machine's server name. `None` for a direct connection.
    #[must_use]
    pub fn from_draft(draft: &crate::connection_draft::ConnectionDraft) -> Option<Self> {
        draft.via.as_ref()?;
        Some(Self {
            broker_id: draft.saved_connection_id.clone()?,
            server_name: draft.host.clone(),
        })
    }
}

fn human_bytes(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{} MB", bytes / MIB)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

/// The plain words for why a share ended that the user did not choose.
#[must_use]
pub fn ended_words(reason: ShareEndReason, monitor_id: u16) -> String {
    let because = match reason {
        ShareEndReason::Stopped => return format!("Sharing display {monitor_id} stopped."),
        ShareEndReason::SignedOut => "you signed out",
        ShareEndReason::Locked => "the session locked",
        ShareEndReason::Disconnected => "the Deck disconnected",
        ShareEndReason::SessionEnded => "the session ended",
        ShareEndReason::MonitorLeft => "that display is no longer part of the session",
        ShareEndReason::Blocked => "this computer's administrator turned sharing off",
        ShareEndReason::BrokerDetached => "your broker stopped watching it",
        ShareEndReason::BrokerUnpaired => "your broker is no longer paired with this computer",
        ShareEndReason::Other => "the computer ended it",
    };
    format!("Sharing display {monitor_id} stopped because {because}.")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = "z8.example.internal";
    const BROKER: &str = "office";

    fn via() -> ShareVia {
        ShareVia {
            broker_id: BROKER.to_owned(),
            server_name: SERVER.to_owned(),
        }
    }

    fn display(id: u16) -> ShareDisplay {
        ShareDisplay {
            session_monitor_id: id,
            name: format!("Display {id}"),
            width_px: 2560,
            height_px: 1440,
            codec: "hevc".to_owned(),
            chroma: "420".to_owned(),
            bit_depth: 10,
            transfer: "srgb".to_owned(),
            primaries: "bt709".to_owned(),
            range: "limited".to_owned(),
        }
    }

    fn id(seed: u8) -> ShareId {
        ShareId::from_bytes(&[seed; 16])
    }

    fn pier_says(model: &mut ShareModel, message: &impl serde::Serialize) -> Vec<ShareSend> {
        model.on_session_message(&serde_json::to_value(message).unwrap())
    }

    fn offered_model() -> ShareModel {
        let mut model = ShareModel::new(Some(via()));
        model.set_displays(vec![display(1), display(2)]);
        pier_says(&mut model, &ShareAvailableMsg::offered());
        model
    }

    fn kinds(sends: &[ShareSend]) -> Vec<String> {
        sends.iter().filter_map(ShareSend::kind).collect()
    }

    fn sharing(model: &mut ShareModel, monitor: u16, seed: u8) -> ShareId {
        model.start(monitor);
        let share = id(seed);
        pier_says(model, &ShareStartedMsg::new(share.clone(), monitor));
        share
    }

    #[test]
    fn the_button_is_hidden_until_the_pier_says_and_for_a_direct_session() {
        let mut model = ShareModel::new(Some(via()));
        assert_eq!(model.button(), ShareButton::Hidden);
        pier_says(&mut model, &ShareAvailableMsg::unavailable(None));
        assert_eq!(model.button(), ShareButton::Hidden);

        let mut direct = ShareModel::new(None);
        pier_says(&mut direct, &ShareAvailableMsg::offered());
        assert_eq!(direct.button(), ShareButton::Hidden);
    }

    #[test]
    fn a_blocked_share_shows_a_disabled_button_with_the_reason() {
        let mut model = ShareModel::new(Some(via()));
        let words = "This computer's administrator has turned sharing off.";
        pier_says(
            &mut model,
            &ShareAvailableMsg::unavailable(Some(words.to_owned())),
        );
        assert_eq!(
            model.button(),
            ShareButton::Blocked {
                reason: words.to_owned()
            }
        );
        model.set_displays(vec![display(1)]);
        assert!(model.start(1).is_empty(), "a blocked button starts nothing");
    }

    #[test]
    fn an_offered_share_enables_the_button() {
        assert_eq!(offered_model().button(), ShareButton::Offered);
    }

    #[test]
    fn nothing_is_sent_on_a_direct_session() {
        let mut model = ShareModel::new(None);
        model.set_displays(vec![display(1)]);
        pier_says(&mut model, &ShareAvailableMsg::offered());
        assert!(model.start(1).is_empty());
        let started = ShareStartedMsg::new(id(1), 1);
        assert!(pier_says(&mut model, &started).is_empty());
        model.on_watcher(BrokerShareWatcherMsg::new(id(1), "w1", "Sam"));
        assert!(model.front_prompt().is_none());
        assert!(model.decide(true).is_empty());
        assert!(model.end_all(None).is_empty());
        assert!(model.broker_lost().is_empty());
        assert!(!model.is_active());
    }

    #[test]
    fn starting_sends_share_start_for_the_chosen_display_only() {
        let mut model = offered_model();
        let sends = model.start(2);
        assert_eq!(
            sends,
            vec![ShareSend::Session(
                serde_json::json!({"type": "share_start", "session_monitor_id": 2})
            )]
        );
        assert!(model.start(2).is_empty(), "no second start while one waits");
        assert!(model.start(9).is_empty(), "a display not served");
        let choices = model.picker_choices();
        assert!(!choices[0].busy && choices[1].busy);
    }

    #[test]
    fn share_started_relays_the_offer_to_the_broker_and_shows_the_indicator() {
        let mut model = offered_model();
        model.start(2);
        let share = id(7);
        let sends = pier_says(&mut model, &ShareStartedMsg::new(share.clone(), 2));
        assert_eq!(sends.len(), 1);
        let ShareSend::Broker { broker_id, text } = &sends[0] else {
            panic!("the offer goes to the broker");
        };
        assert_eq!(broker_id, BROKER);
        let offer = BrokerShareOfferMsg::read(text).expect("a valid offer");
        assert_eq!(offer.server_name, SERVER);
        assert_eq!(offer.share_id, share);
        assert_eq!(offer.display, display(2));
        assert!(model.is_sharing());
        assert_eq!(model.shares()[0].display.session_monitor_id, 2);
    }

    #[test]
    fn a_refused_start_shows_the_reason_and_sends_nothing_to_the_broker() {
        let mut model = offered_model();
        model.start(1);
        let words = "That display is not part of this session.";
        let sends = pier_says(&mut model, &ShareRefusedMsg::new(words).unwrap());
        assert!(sends.is_empty());
        assert_eq!(model.refusal(), Some(words));
        assert!(!model.is_sharing());
        assert!(
            !model.picker_choices()[0].busy,
            "the display can be tried again"
        );
        model.dismiss_messages();
        assert_eq!(model.refusal(), None);
    }

    #[test]
    fn a_share_the_deck_did_not_ask_for_is_stopped() {
        let mut model = offered_model();
        let share = id(3);
        let sends = pier_says(&mut model, &ShareStartedMsg::new(share.clone(), 1));
        assert_eq!(
            sends,
            vec![ShareSend::Session(
                serde_json::to_value(ShareStopMsg::new(share)).unwrap()
            )]
        );
        assert!(!model.is_sharing());
    }

    #[test]
    fn stop_sharing_sends_share_stop_and_the_pier_ending_it_tells_the_broker() {
        let mut model = offered_model();
        let share = sharing(&mut model, 1, 4);
        let now = Instant::now();
        let sends = model.stop(&share, now);
        assert_eq!(
            sends,
            vec![ShareSend::Session(
                serde_json::to_value(ShareStopMsg::new(share.clone())).unwrap()
            )]
        );
        assert!(model.stop(&share, now).is_empty(), "stop is sent once");
        let ended = ShareEndedMsg::new(share.clone(), ShareEndReason::Stopped);
        let sends = pier_says(&mut model, &ended);
        assert_eq!(kinds(&sends), ["broker_share_end"]);
        let ShareSend::Broker { text, .. } = &sends[0] else {
            panic!("goes to the broker");
        };
        assert_eq!(BrokerShareEndMsg::read(text).unwrap().share_id, share);
        assert!(!model.is_sharing());
        assert_eq!(model.notice(), None, "the user chose this ending");
    }

    #[test]
    fn a_stop_the_pier_never_answers_leaves_the_indicator_up_and_says_so() {
        let mut model = offered_model();
        let share = sharing(&mut model, 1, 5);
        let now = Instant::now();
        model.stop(&share, now);
        model.tick(now + Duration::from_secs(1));
        assert_eq!(model.notice(), None);
        assert!(model.shares()[0].stopping_since.is_some());
        model.tick(now + STOP_ANSWER_WAIT);
        assert_eq!(model.notice(), Some(STOP_SLOW_NOTICE));
        assert!(model.is_sharing(), "only the Pier or a teardown ends it");
        assert!(
            model.shares()[0].stopping_since.is_none(),
            "Stop is offered again"
        );
        assert_eq!(kinds(&model.stop(&share, now)), ["share_stop"]);
    }

    #[test]
    fn every_ending_the_pier_reports_sends_broker_share_end_once_and_says_why() {
        for reason in [
            ShareEndReason::SignedOut,
            ShareEndReason::Locked,
            ShareEndReason::Disconnected,
            ShareEndReason::SessionEnded,
            ShareEndReason::MonitorLeft,
            ShareEndReason::Blocked,
            ShareEndReason::BrokerDetached,
            ShareEndReason::BrokerUnpaired,
        ] {
            let mut model = offered_model();
            let share = sharing(&mut model, 2, 6);
            let ended = ShareEndedMsg::new(share, reason);
            assert_eq!(kinds(&pier_says(&mut model, &ended)), ["broker_share_end"]);
            assert!(pier_says(&mut model, &ended).is_empty(), "{reason:?} twice");
            assert!(!model.is_sharing());
            assert!(model.notice().is_some_and(|words| words.contains('2')));
        }
    }

    #[test]
    fn sign_out_lock_and_disconnect_stop_every_share_without_waiting() {
        let mut model = offered_model();
        let first = sharing(&mut model, 1, 1);
        let second = sharing(&mut model, 2, 2);
        model.on_watcher(BrokerShareWatcherMsg::new(first.clone(), "w1", "Sam"));
        let sends = model.end_all(Some("Sharing stopped."));
        assert_eq!(
            kinds(&sends),
            [
                "share_stop",
                "broker_share_end",
                "share_stop",
                "broker_share_end"
            ]
        );
        let stopped: Vec<ShareId> = sends
            .iter()
            .filter_map(|send| match send {
                ShareSend::Session(value) => ShareStopMsg::read(&value.to_string()),
                ShareSend::Broker { .. } => None,
            })
            .map(|message| message.share_id)
            .collect();
        assert_eq!(stopped, [first, second]);
        assert!(!model.is_active());
        assert!(model.front_prompt().is_none());
    }

    #[test]
    fn a_finished_session_offers_nothing_until_its_pier_says() {
        let mut model = offered_model();
        sharing(&mut model, 1, 1);
        model.end_all(None);
        model.forget_session();
        assert_eq!(model.button(), ShareButton::Hidden);
        assert!(model.picker_choices().is_empty());
        pier_says(&mut model, &ShareAvailableMsg::offered());
        assert_eq!(model.button(), ShareButton::Offered, "its broker is kept");
    }

    /// A share whose broker is gone: by a loss, or by an offer it refused.
    fn share_without_its_broker(how: &str) -> (ShareModel, ShareId) {
        let mut model = offered_model();
        if how == "loss" {
            let share = sharing(&mut model, 1, 1);
            let sends = model.broker_lost();
            assert_eq!(
                kinds(&sends),
                ["share_stop"],
                "the broker end has no one to hear it"
            );
            return (model, share);
        }
        let sends = model.start(1);
        model.send_result(&sends[0], true);
        let share = id(1);
        let offer = pier_says(&mut model, &ShareStartedMsg::new(share.clone(), 1));
        let stop = model.send_result(&offer[0], false);
        assert_eq!(kinds(&stop), ["share_stop"]);
        (model, share)
    }

    #[test]
    fn a_replayed_start_for_a_share_the_deck_knows_is_no_news() {
        let mut model = offered_model();
        let share = sharing(&mut model, 1, 6);
        model.on_watcher(BrokerShareWatcherMsg::new(share.clone(), "w1", "Sam"));
        let allowed = model.decide(true);
        model.send_result(&allowed[0], true);
        let replay = pier_says(&mut model, &ShareStartedMsg::new(share, 1));
        assert!(replay.is_empty(), "no stop, no second offer");
        assert_eq!(model.shares().len(), 1);
        assert_eq!(model.shares()[0].watchers.len(), 1, "nothing was reset");
        assert_eq!(model.notice(), None);
    }

    #[test]
    fn a_replayed_start_for_an_unknown_share_is_adopted_and_not_stopped() {
        let mut model = offered_model();
        let share = id(8);
        let replay = pier_says(&mut model, &ShareStartedMsg::replayed(share.clone(), 2));
        assert_eq!(
            kinds(&replay),
            ["broker_share_offer"],
            "offered like any start"
        );
        assert_eq!(model.shares().len(), 1);
        assert_eq!(model.shares()[0].share_id, share);
        assert_eq!(model.notice(), None);
        // An ordinary start nobody asked for is still stopped.
        let stray = pier_says(&mut model, &ShareStartedMsg::new(id(9), 1));
        assert_eq!(kinds(&stray), ["share_stop"]);
        // A replay of a known id is no news.
        assert!(pier_says(&mut model, &ShareStartedMsg::replayed(share, 2)).is_empty());
        assert_eq!(model.shares().len(), 1);
    }

    #[test]
    fn a_replayed_start_for_a_display_not_listed_is_shown_so_it_can_be_stopped() {
        let mut model = offered_model();
        let share = id(8);
        let replay = pier_says(&mut model, &ShareStartedMsg::replayed(share.clone(), 7));
        assert!(replay.is_empty(), "nothing valid to offer the broker");
        assert!(model.is_sharing());
        let row = &model.stats_rows()[0];
        assert!(
            row.contains("not known") && !row.contains("requested"),
            "no stop was sent for it: {row}"
        );
        assert_eq!(kinds(&model.stop(&share, Instant::now())), ["share_stop"]);
    }

    #[test]
    fn a_late_refusal_of_a_start_that_timed_out_cannot_cancel_a_newer_start() {
        let mut model = offered_model();
        let now = Instant::now();
        model.start(1);
        model.tick(now + START_ANSWER_WAIT + Duration::from_secs(1));
        assert_eq!(model.refusal(), Some(START_UNANSWERED));
        model.dismiss_messages();
        // The user asks for the other display; then the first one's refusal
        // arrives late.
        assert_eq!(kinds(&model.start(2)), ["share_start"]);
        pier_says(&mut model, &ShareRefusedMsg::new("Too late.").unwrap());
        assert_eq!(model.refusal(), None, "it was display 1's");
        assert!(
            model.picker_choices()[1].busy,
            "display 2 is still being started"
        );
        // Display 2's own answer is not unsolicited.
        let started = pier_says(&mut model, &ShareStartedMsg::new(id(2), 2));
        assert_eq!(kinds(&started), ["broker_share_offer"]);
        assert!(model.is_sharing());
        assert_eq!(model.notice(), None);
    }

    #[test]
    fn a_late_success_retires_its_timed_out_request_so_a_retrys_refusal_reaches_the_retry() {
        let mut model = offered_model();
        let now = Instant::now();
        model.start(1);
        model.tick(now + START_ANSWER_WAIT + Duration::from_secs(1));
        // The success of the first attempt arrives late: it was not asked
        // for any more, so it is stopped, and its request is answered.
        let share = id(4);
        let late = pier_says(&mut model, &ShareStartedMsg::new(share.clone(), 1));
        assert_eq!(kinds(&late), ["share_stop"]);
        pier_says(
            &mut model,
            &ShareEndedMsg::new(share, ShareEndReason::Stopped),
        );
        assert!(!model.is_sharing());
        // The user tries again; the Pier refuses that one.
        model.dismiss_messages();
        assert_eq!(kinds(&model.start(1)), ["share_start"]);
        pier_says(
            &mut model,
            &ShareRefusedMsg::new("No.").unwrap().for_monitor(1),
        );
        assert_eq!(model.refusal(), Some("No."), "it reached the retry");
        assert!(!model.picker_choices()[0].busy);
    }

    #[test]
    fn a_refusal_that_names_its_display_goes_to_that_displays_request_only() {
        let mut model = offered_model();
        model.start(1);
        model.start(2);
        // Display 2's refusal comes first, out of line: it is display 2's.
        pier_says(
            &mut model,
            &ShareRefusedMsg::new("No.").unwrap().for_monitor(2),
        );
        assert_eq!(model.refusal(), Some("No."));
        assert!(model.picker_choices()[0].busy, "display 1 is still waiting");
        assert!(!model.picker_choices()[1].busy);
        // One naming a display with no request changes nothing.
        model.dismiss_messages();
        pier_says(
            &mut model,
            &ShareRefusedMsg::new("Stray.").unwrap().for_monitor(2),
        );
        assert_eq!(model.refusal(), None);
        assert!(model.picker_choices()[0].busy);
        // One naming no display falls back to the oldest in line.
        pier_says(&mut model, &ShareRefusedMsg::new("Old.").unwrap());
        assert_eq!(model.refusal(), Some("Old."));
        assert!(!model.picker_choices()[0].busy);
    }

    #[test]
    fn a_named_late_refusal_is_spent_on_its_tombstone_not_the_retry() {
        let mut model = offered_model();
        let now = Instant::now();
        model.start(1);
        model.tick(now + START_ANSWER_WAIT + Duration::from_secs(1));
        model.dismiss_messages();
        model.start(1);
        pier_says(
            &mut model,
            &ShareRefusedMsg::new("Late.").unwrap().for_monitor(1),
        );
        assert_eq!(model.refusal(), None);
        assert!(model.picker_choices()[0].busy, "the retry still waits");
    }

    #[test]
    fn a_retry_of_the_same_display_is_not_cancelled_by_the_first_attempts_late_refusal() {
        let mut model = offered_model();
        let now = Instant::now();
        model.start(1);
        model.tick(now + START_ANSWER_WAIT + Duration::from_secs(1));
        model.dismiss_messages();
        assert_eq!(kinds(&model.start(1)), ["share_start"]);
        pier_says(&mut model, &ShareRefusedMsg::new("Late.").unwrap());
        assert!(model.picker_choices()[0].busy, "the retry is still waiting");
        pier_says(&mut model, &ShareRefusedMsg::new("No.").unwrap());
        assert_eq!(
            model.refusal(),
            Some("No."),
            "the second answer is the retry's"
        );
        assert!(!model.picker_choices()[0].busy);
    }

    #[test]
    fn an_answer_to_a_later_start_retires_the_tombstones_before_it() {
        let mut model = offered_model();
        let now = Instant::now();
        model.start(1);
        model.tick(now + START_ANSWER_WAIT + Duration::from_secs(1));
        model.set_displays(vec![display(1), display(2), display(3)]);
        model.start(2);
        pier_says(&mut model, &ShareStartedMsg::new(id(2), 2));
        // Display 1's answer was lost, so a refusal now is display 3's.
        model.start(3);
        pier_says(&mut model, &ShareRefusedMsg::new("No.").unwrap());
        assert_eq!(model.refusal(), Some("No."));
    }

    #[test]
    fn a_start_the_pier_never_answers_frees_its_display_and_says_so() {
        let mut model = offered_model();
        model.start(1);
        let now = Instant::now();
        model.tick(now + Duration::from_secs(1));
        assert!(model.picker_choices()[0].busy);
        model.tick(now + START_ANSWER_WAIT + Duration::from_secs(1));
        assert!(!model.picker_choices()[0].busy);
        assert_eq!(model.refusal(), Some(START_UNANSWERED));
    }

    #[test]
    fn after_a_broker_loss_the_deck_says_stopping_was_requested_and_claims_nothing_else() {
        let mut model = offered_model();
        let share = sharing(&mut model, 1, 1);
        watcher_let_in(&mut model, &share, "w1");
        pier_says(
            &mut model,
            &ShareStatsMsg {
                share_id: Some(share.clone()),
                ..ShareStatsMsg::new(10, 3 * 1024 * 1024, 2, 40, 5, false)
            },
        );
        model.broker_lost();
        let words = model.notice().unwrap();
        assert!(
            words.contains("requested") && words.contains("not confirmed"),
            "{words}"
        );
        assert!(!words.contains("sharing stopped"), "{words}");
        assert!(model.shares()[0].watchers_unknown);
        let rows = model.stats_rows();
        assert!(
            rows[0].contains("not known") && !rows[0].contains("MB"),
            "{rows:?}"
        );
        assert!(!rows[0].contains("no one watching"), "{rows:?}");
        pier_says(
            &mut model,
            &ShareEndedMsg::new(share, ShareEndReason::Stopped),
        );
        assert!(model.stats_rows().is_empty(), "gone once the Pier confirms");
    }

    #[test]
    fn a_lost_broker_or_a_refused_offer_keeps_a_stopping_row_while_the_session_lives() {
        for how in ["loss", "offer"] {
            let (mut model, _) = share_without_its_broker(how);
            assert!(model.is_sharing(), "{how}: the row stays");
            assert!(model.shares()[0].stopping_since.is_some(), "{how}");
            assert!(model.notice().is_some(), "{how}");
            assert!(
                model.broker_lost().is_empty(),
                "{how}: nothing is asked twice"
            );
        }
    }

    #[test]
    fn after_a_broker_is_gone_a_refused_stop_leaves_the_row_and_can_be_retried() {
        for how in ["loss", "offer"] {
            let (mut model, share) = share_without_its_broker(how);
            let stop =
                ShareSend::Session(serde_json::to_value(ShareStopMsg::new(share.clone())).unwrap());
            model.send_result(&stop, false);
            assert!(model.is_sharing(), "{how}");
            assert_eq!(model.notice(), Some(STOP_FAILED), "{how}");
            assert!(model.shares()[0].stopping_since.is_none(), "{how}");
            assert_eq!(
                kinds(&model.stop(&share, Instant::now())),
                ["share_stop"],
                "{how}"
            );
        }
    }

    #[test]
    fn after_a_broker_is_gone_an_unconfirmed_stop_leaves_the_row_and_can_be_retried() {
        for how in ["loss", "offer"] {
            let (mut model, share) = share_without_its_broker(how);
            model.tick(Instant::now() + STOP_ANSWER_WAIT);
            assert!(model.is_sharing(), "{how}");
            assert_eq!(model.notice(), Some(STOP_SLOW_NOTICE), "{how}");
            assert_eq!(
                kinds(&model.stop(&share, Instant::now())),
                ["share_stop"],
                "{how}"
            );
        }
    }

    #[test]
    fn the_row_of_a_share_without_its_broker_goes_on_the_end_or_the_teardown() {
        for how in ["loss", "offer"] {
            let (mut model, share) = share_without_its_broker(how);
            pier_says(
                &mut model,
                &ShareEndedMsg::new(share, ShareEndReason::Stopped),
            );
            assert!(!model.is_sharing(), "{how}: confirmed by the Pier");
            let (mut model, _) = share_without_its_broker(how);
            model.end_all(None);
            assert!(!model.is_sharing(), "{how}: the session was torn down");
        }
    }

    #[test]
    fn a_watcher_prompts_and_allow_or_decline_is_sent_to_the_broker() {
        let mut model = offered_model();
        let share = sharing(&mut model, 2, 8);
        model.on_watcher(BrokerShareWatcherMsg::new(share.clone(), "w1", "Sam"));
        model.on_watcher(BrokerShareWatcherMsg::new(share.clone(), "w1", "Sam"));
        model.on_watcher(BrokerShareWatcherMsg::new(share.clone(), "w2", "Alex"));
        let prompt = model.front_prompt().unwrap();
        assert_eq!(
            (prompt.watcher.name.as_str(), prompt.monitor_id),
            ("Sam", 2)
        );

        let allowed = model.decide(true);
        let ShareSend::Broker { text, .. } = &allowed[0] else {
            panic!("goes to the broker");
        };
        let decision = BrokerShareWatcherDecisionMsg::read(text).unwrap();
        assert_eq!((decision.watcher_id.as_str(), decision.allow), ("w1", true));
        assert!(
            model.shares()[0].watchers.is_empty(),
            "listed only once the broker was sent the answer"
        );
        model.send_result(&allowed[0], true);
        assert_eq!(model.shares()[0].watchers.len(), 1);

        let declined = model.decide(false);
        let ShareSend::Broker { text, .. } = &declined[0] else {
            panic!("goes to the broker");
        };
        let decision = BrokerShareWatcherDecisionMsg::read(text).unwrap();
        assert_eq!(
            (decision.watcher_id.as_str(), decision.allow),
            ("w2", false)
        );
        assert_eq!(
            model.shares()[0].watchers.len(),
            1,
            "a decline is not listed"
        );
        assert!(model.decide(true).is_empty(), "nothing left to answer");
    }

    #[test]
    fn a_watcher_for_a_share_that_is_not_live_is_not_asked_about() {
        let mut model = offered_model();
        model.on_watcher(BrokerShareWatcherMsg::new(id(9), "w1", "Sam"));
        assert!(model.front_prompt().is_none());
    }

    #[test]
    fn remove_sends_broker_share_watcher_remove_and_drops_the_name() {
        let mut model = offered_model();
        let share = sharing(&mut model, 1, 2);
        model.on_watcher(BrokerShareWatcherMsg::new(share.clone(), "w1", "Sam"));
        let allowed = model.decide(true);
        model.send_result(&allowed[0], true);
        let sends = model.remove_watcher(&share, "w1");
        let ShareSend::Broker { text, .. } = &sends[0] else {
            panic!("goes to the broker");
        };
        let remove = BrokerShareWatcherRemoveMsg::read(text).unwrap();
        assert_eq!(
            (remove.share_id, remove.watcher_id.as_str()),
            (share.clone(), "w1")
        );
        assert!(
            model.shares()[0].watchers[0].removing,
            "the row stays until the broker was sent the request"
        );
        assert!(model.remove_watcher(&share, "w1").is_empty());
        model.send_result(&sends[0], true);
        assert!(model.shares()[0].watchers.is_empty());
    }

    fn watcher_let_in(model: &mut ShareModel, share: &ShareId, watcher: &str) {
        model.on_watcher(BrokerShareWatcherMsg::new(share.clone(), watcher, "Sam"));
        let allowed = model.decide(true);
        model.send_result(&allowed[0], true);
    }

    #[test]
    fn a_rejected_start_is_shown_and_the_display_can_be_tried_again() {
        let mut model = offered_model();
        let sends = model.start(1);
        assert!(model.picker_choices()[0].busy);
        model.send_result(&sends[0], false);
        assert!(!model.picker_choices()[0].busy);
        assert_eq!(model.refusal(), Some(START_FAILED));
        assert_eq!(kinds(&model.start(1)), ["share_start"]);
    }

    #[test]
    fn a_remove_that_was_not_sent_keeps_the_row_and_says_so() {
        let mut model = offered_model();
        let share = sharing(&mut model, 1, 2);
        watcher_let_in(&mut model, &share, "w1");
        let sends = model.remove_watcher(&share, "w1");
        model.send_result(&sends[0], false);
        let watcher = &model.shares()[0].watchers[0];
        assert!(!watcher.removing, "Remove can be chosen again");
        assert!(model.notice().is_some_and(|words| words.contains("Sam")));
    }

    #[test]
    fn an_allow_that_was_not_sent_lists_no_one() {
        let mut model = offered_model();
        let share = sharing(&mut model, 1, 2);
        model.on_watcher(BrokerShareWatcherMsg::new(share, "w1", "Sam"));
        let allowed = model.decide(true);
        model.send_result(&allowed[0], false);
        assert!(model.shares()[0].watchers.is_empty());
        assert!(model.notice().is_some_and(|words| words.contains("Sam")));
    }

    #[test]
    fn a_stop_that_was_not_sent_keeps_the_indicator_and_offers_stop_again() {
        let mut model = offered_model();
        let share = sharing(&mut model, 1, 4);
        let sends = model.stop(&share, Instant::now());
        model.send_result(&sends[0], false);
        assert!(model.is_sharing());
        assert!(model.shares()[0].stopping_since.is_none());
        assert_eq!(model.notice(), Some(STOP_FAILED));
    }

    #[test]
    fn past_the_most_watchers_an_allow_is_sent_as_a_decline() {
        let mut model = offered_model();
        let share = sharing(&mut model, 1, 2);
        for number in 0..MAX_WATCHERS {
            watcher_let_in(&mut model, &share, &format!("w{number}"));
        }
        model.on_watcher(BrokerShareWatcherMsg::new(share, "extra", "Alex"));
        let answer = model.decide(true);
        let ShareSend::Broker { text, .. } = &answer[0] else {
            panic!("goes to the broker");
        };
        assert!(!BrokerShareWatcherDecisionMsg::read(text).unwrap().allow);
        assert_eq!(model.shares()[0].watchers.len(), MAX_WATCHERS);
        assert!(model.notice().is_some_and(|words| words.contains("Alex")));
    }

    #[test]
    fn an_ended_share_takes_its_prompts_with_it() {
        let mut model = offered_model();
        let share = sharing(&mut model, 1, 2);
        model.on_watcher(BrokerShareWatcherMsg::new(share.clone(), "w1", "Sam"));
        pier_says(
            &mut model,
            &ShareEndedMsg::new(share, ShareEndReason::Locked),
        );
        assert!(model.front_prompt().is_none());
    }

    #[test]
    fn statistics_show_one_row_per_share_while_it_is_live() {
        let mut model = offered_model();
        assert!(model.stats_rows().is_empty());
        let first = sharing(&mut model, 1, 2);
        let second = sharing(&mut model, 2, 3);
        assert_eq!(
            model.stats_rows(),
            [
                "Sharing display 1: no one watching",
                "Sharing display 2: no one watching"
            ]
        );
        let mut stats = ShareStatsMsg::new(10, 3 * 1024 * 1024, 2, 40, 5, true);
        pier_says(&mut model, &stats);
        assert_eq!(model.stats_rows()[0], "Sharing display 1: no one watching");
        stats.share_id = Some(second.clone());
        pier_says(&mut model, &stats);
        let rows = model.stats_rows();
        assert_eq!(rows[0], "Sharing display 1: no one watching");
        assert!(
            rows[1].contains("display 2")
                && rows[1].contains("3 MB sent")
                && rows[1].contains("2 catch-ups")
                && rows[1].contains("catching up"),
            "{rows:?}"
        );
        pier_says(
            &mut model,
            &ShareEndedMsg::new(second, ShareEndReason::Stopped),
        );
        pier_says(
            &mut model,
            &ShareEndedMsg::new(first, ShareEndReason::Stopped),
        );
        assert!(model.stats_rows().is_empty());
    }

    #[test]
    fn displays_carry_the_contract_the_frames_do() {
        use arcen_media::{
            BitDepth, ChromaSubsampling, ColorMatrix, ColorPrimaries, ColorRange, MediaStreamEpoch,
            RegionMediaPlan, SessionMonitorId, TransferCharacteristics, VideoCodec,
            VideoConfiguration, video::EncoderBackend,
        };
        let plan = RegionMediaPlan::new(
            SessionMonitorId::new(3).unwrap(),
            MediaStreamEpoch::new(1).unwrap(),
            EncoderBackend::NativeNvenc,
            VideoConfiguration {
                codec: VideoCodec::H265,
                chroma: ChromaSubsampling::Yuv420,
                bit_depth: BitDepth::Ten,
                range: ColorRange::Limited,
                matrix: ColorMatrix::Bt709,
                primaries: ColorPrimaries::Bt2020,
                transfer: TransferCharacteristics::Pq,
            },
            3840,
            2160,
            60,
            arcen_media::BitrateBudgetKbps::new(20_000).unwrap(),
        )
        .unwrap();
        let displays = displays_from_plans(&[plan]);
        let display = &displays[0];
        display
            .validate()
            .expect("what the Deck lists can be offered");
        assert_eq!(
            (
                display.session_monitor_id,
                display.width_px,
                display.height_px
            ),
            (3, 3840, 2160)
        );
        assert_eq!(
            (
                display.codec.as_str(),
                display.chroma.as_str(),
                display.bit_depth,
                display.transfer.as_str(),
                display.primaries.as_str(),
                display.range.as_str()
            ),
            ("hevc", "420", 10, "pq", "bt2020", "limited")
        );
    }

    #[test]
    fn a_single_stream_session_offers_display_one_only_when_its_contract_is_known() {
        let hello = |codec: &str, pix_fmt: &str| -> arcen_protocol::messages::ServerHelloMsg {
            serde_json::from_value(serde_json::json!({
                "type": "server_hello",
                "codec": codec,
                "screen_width": 2560,
                "screen_height": 1440,
                "color_caps": {"advertised_pix_fmt": pix_fmt, "active_bit_depth": "8"},
            }))
            .unwrap()
        };
        let known = display_from_hello(&hello("h264", "yuv420p"));
        assert!(
            known.as_ref().is_some_and(|display| {
                display.session_monitor_id == 1
                    && (display.width_px, display.height_px) == (2560, 1440)
                    && display.codec == "h264"
            }),
            "{known:?}"
        );
        assert_eq!(display_from_hello(&hello("", "yuv420p")), None);
    }

    #[test]
    fn only_a_connection_through_a_broker_has_a_via() {
        use crate::config::ConnectionKind;
        let mut draft =
            crate::connection_draft::ConnectionDraft::new(ConnectionKind::DirectMachine);
        draft.host = SERVER.to_owned();
        draft.saved_connection_id = Some(BROKER.to_owned());
        assert_eq!(ShareVia::from_draft(&draft), None, "a direct connection");
        draft.via = Some(Box::new(crate::broker::BrokerRoute {
            host: "broker.example.internal".to_owned(),
            port: 18_444,
            fingerprint: None,
        }));
        assert_eq!(ShareVia::from_draft(&draft), Some(via()));
    }

    #[test]
    fn a_displays_picker_text_is_the_adr_text() {
        assert_eq!(
            PICKER_NOTE,
            "People you allow will see this display. Your other displays, keyboard and mouse stay private."
        );
    }

    #[test]
    fn records_that_are_not_share_records_change_nothing() {
        let mut model = offered_model();
        let sends = model.on_session_message(&serde_json::json!({"type": "health_stats"}));
        assert!(sends.is_empty());
        let sends = model
            .on_session_message(&serde_json::json!({"type": "share_started", "share_id": "short"}));
        assert!(sends.is_empty());
        assert!(!model.is_active());
    }
}
