// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Carries a [`ShareModel`]'s records where they go (ADR 0037): the session's
//! control lane, or the existing connection to the broker the session came
//! through ([`BrokerController::send_share`]). A shell calls these each pass
//! and owns nothing of the feature but the two places to send to.

use serde_json::Value;

use crate::runtime::broker::{BrokerController, BrokerShareEvent};
use crate::share::{ShareModel, ShareSend};

/// The most rounds of follow-up records one call carries out.
const MAX_ROUNDS: usize = 4;

/// Sends `sends`. A record for the session goes through `session` (which says
/// whether the session took it); a record for a broker goes over its
/// connection. What each record became, taken or refused, is told to the
/// model, which changes its state only for what was taken and shows and
/// undoes what was not; what that asks to be sent follows.
pub fn deliver(
    model: &mut ShareModel,
    sends: Vec<ShareSend>,
    session: &mut dyn FnMut(Value) -> bool,
    broker: &BrokerController,
) {
    let mut pending = sends;
    for _ in 0..MAX_ROUNDS {
        let mut follow_up = Vec::new();
        for send in pending {
            let accepted = match &send {
                ShareSend::Session(value) => session(value.clone()),
                ShareSend::Broker { broker_id, text } => broker.send_share(broker_id, text.clone()),
            };
            follow_up.extend(model.send_result(&send, accepted));
        }
        if follow_up.is_empty() {
            return;
        }
        pending = follow_up;
    }
}

/// What one pass over the brokers found.
#[derive(Debug)]
pub struct BrokerPump {
    /// Certificate questions the shell asks when it is on Home.
    pub prompts: Vec<crate::runtime::broker::BrokerPrompt>,
    /// What sharing must send because of what the brokers said.
    pub sends: Vec<ShareSend>,
}

/// One pass over the brokers, for every pass of a session as much as of
/// Home: it moves what the connections reported, applies what brokers said
/// about shares to the session that came through one, and hands back the
/// rest. Without it a watcher's request or a lost broker is never seen
/// while a desktop is on screen.
pub fn pump(model: &mut ShareModel, broker: &mut BrokerController) -> BrokerPump {
    let prompts = broker.poll();
    let sends = apply_broker_events(model, broker.take_share_events());
    BrokerPump { prompts, sends }
}

/// Applies what brokers said since the last pass to the session that came
/// through one of them, and returns what to send back.
pub fn apply_broker_events(
    model: &mut ShareModel,
    events: Vec<BrokerShareEvent>,
) -> Vec<ShareSend> {
    let Some(own) = model.via().map(|via| via.broker_id.clone()) else {
        return Vec::new();
    };
    let mut sends = Vec::new();
    for event in events {
        match event {
            BrokerShareEvent::Watcher { broker_id, message } if broker_id == own => {
                model.on_watcher(message);
            }
            BrokerShareEvent::Lost { broker_id } if broker_id == own => {
                sends.extend(model.broker_lost());
            }
            _ => {}
        }
    }
    sends
}

#[cfg(test)]
mod tests {
    use arcen_protocol::share::{
        BrokerShareWatcherMsg, ShareAvailableMsg, ShareDisplay, ShareId, ShareStartedMsg,
    };

    use super::*;
    use crate::share::ShareVia;

    fn display() -> ShareDisplay {
        ShareDisplay {
            session_monitor_id: 1,
            name: "Display 1".to_owned(),
            width_px: 1920,
            height_px: 1080,
            codec: "h264".to_owned(),
            chroma: "420".to_owned(),
            bit_depth: 8,
            transfer: String::new(),
            primaries: String::new(),
            range: String::new(),
        }
    }

    fn sharing_model() -> (ShareModel, ShareId) {
        let mut model = ShareModel::new(Some(ShareVia {
            broker_id: "office".to_owned(),
            server_name: "z8.example.internal".to_owned(),
        }));
        model.set_displays(vec![display()]);
        model.on_available(ShareAvailableMsg::offered());
        model.start(1);
        let share = ShareId::from_bytes(&[2; 16]);
        model.on_session_message(
            &serde_json::to_value(ShareStartedMsg::new(share.clone(), 1)).unwrap(),
        );
        (model, share)
    }

    #[test]
    fn an_offer_the_broker_cannot_take_asks_the_pier_to_stop_and_keeps_the_row_until_it_ends() {
        let mut model = ShareModel::new(Some(ShareVia {
            broker_id: "office".to_owned(),
            server_name: "z8.example.internal".to_owned(),
        }));
        model.set_displays(vec![display()]);
        model.on_available(ShareAvailableMsg::offered());
        let start = model.start(1);
        let to_session = std::cell::RefCell::new(Vec::new());
        // No broker is signed in: nothing can carry the offer. The session
        // takes everything but a stop.
        let broker = BrokerController::new();
        let mut session = |value: Value| {
            let is_stop = arcen_protocol::messages::msg_type(&value) == Some("share_stop");
            to_session.borrow_mut().push(value);
            !is_stop
        };
        deliver(&mut model, start, &mut session, &broker);
        let started = model.on_session_message(
            &serde_json::to_value(ShareStartedMsg::new(ShareId::from_bytes(&[2; 16]), 1)).unwrap(),
        );
        deliver(&mut model, started, &mut session, &broker);
        let kinds: Vec<_> = to_session
            .borrow()
            .iter()
            .filter_map(|value| arcen_protocol::messages::msg_type(value).map(str::to_owned))
            .collect();
        assert_eq!(kinds, ["share_start", "share_stop"]);
        assert!(model.is_sharing(), "a refused stop leaves the row to retry");
        assert_eq!(model.notice(), Some(crate::share::STOP_FAILED));
        let share = model.shares()[0].share_id.clone();
        let sends = model.on_session_message(
            &serde_json::to_value(arcen_protocol::share::ShareEndedMsg::new(
                share,
                arcen_protocol::share::ShareEndReason::Stopped,
            ))
            .unwrap(),
        );
        deliver(&mut model, sends, &mut session, &broker);
        assert!(!model.is_sharing(), "the Pier's end removes it");
    }

    #[test]
    fn a_start_the_session_refused_is_shown_and_can_be_tried_again() {
        let mut model = ShareModel::new(Some(ShareVia {
            broker_id: "office".to_owned(),
            server_name: "z8.example.internal".to_owned(),
        }));
        model.set_displays(vec![display()]);
        model.on_available(ShareAvailableMsg::offered());
        let start = model.start(1);
        deliver(&mut model, start, &mut |_| false, &BrokerController::new());
        assert_eq!(model.refusal(), Some(crate::share::START_FAILED));
        assert!(!model.picker_choices()[0].busy);
    }

    #[test]
    fn only_the_sessions_own_broker_is_heard() {
        let (mut model, share) = sharing_model();
        let watcher = BrokerShareWatcherMsg::new(share, "w1", "Sam");
        let other = BrokerShareEvent::Watcher {
            broker_id: "elsewhere".to_owned(),
            message: watcher.clone(),
        };
        assert!(apply_broker_events(&mut model, vec![other]).is_empty());
        assert!(model.front_prompt().is_none());
        let own = BrokerShareEvent::Watcher {
            broker_id: "office".to_owned(),
            message: watcher,
        };
        assert!(apply_broker_events(&mut model, vec![own]).is_empty());
        assert!(model.front_prompt().is_some());
        let lost = BrokerShareEvent::Lost {
            broker_id: "elsewhere".to_owned(),
        };
        assert!(apply_broker_events(&mut model, vec![lost]).is_empty());
        assert!(model.is_sharing());
        let lost = BrokerShareEvent::Lost {
            broker_id: "office".to_owned(),
        };
        assert_eq!(apply_broker_events(&mut model, vec![lost]).len(), 1);
        assert!(model.is_sharing(), "stopping, until the Pier confirms");
        assert!(model.shares()[0].stopping_since.is_some());
    }
}
