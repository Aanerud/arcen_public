// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The session's events toward the media worker, with what the Pier sends
//! bounded.
//!
//! One ordered channel carries every [`SessionEvent`]; the media worker
//! consumes it on the same thread that decodes video, so while decoding
//! lags, events wait. What the Deck itself produces (lifecycle, media
//! wake-ups, endings) is small and bounded by nature. What the Pier drives
//! is bounded here:
//!
//! - **Pointer positions** ([`SessionEvent::CursorPosition`]) are latest
//!   wins: at most one waits per input/cursor lane, and the worker receives
//!   the newest position that arrived before it took that one.
//! - **Host messages and cursor images** ([`SessionEvent::Json`],
//!   [`SessionEvent::CursorUpdate`]) are kept in order and never dropped:
//!   a cursor image defines a cache entry the Pier's mirror relies on. Each
//!   source ([`PeerSource`]: the control lane, the input/cursor lane) has
//!   its own budget of [`PEER_EVENT_LIMIT`] events and
//!   [`PEER_EVENT_BYTE_LIMIT`] bytes waiting, so one lane held at its bound
//!   never takes the other's room. Past it [`PeerEventSender::try_send`]
//!   refuses and the producer applies backpressure (the input/cursor lane
//!   stops being read) or ends the session (the control lane).
//! - **Lane resets** ([`SessionEvent::CursorLaneReset`]) keep their place
//!   between the positions and images of the two lanes.
//! - **Replaceable status** is latest wins: at most one sign-in result
//!   ([`SessionEvent::Authenticated`]) and one connection hint
//!   ([`SessionEvent::ConnectionStatusHint`]) wait, the newest handed out in
//!   its place, and at most one [`SessionEvent::PresentationRecoveryRequested`]
//!   from a lane waits.
//!
//! Every other event a Pier's input can cause is bounded by what causes it:
//! [`SessionEvent::MediaReady`] is coalesced by the media inbox,
//! [`SessionEvent::MicrophoneActive`] follows one host message that is
//! itself bounded here, [`SessionEvent::CursorLaneReset`] and lane-disabled
//! hints follow lane replacements, and the rest happen once per connection.
//!
//! The ledger is settled when [`SessionEvents`] hands an event out.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{Notify, mpsc};

use super::session::SessionEvent;

/// Host messages and cursor images of one [`PeerSource`] that may wait for
/// the media worker.
pub const PEER_EVENT_LIMIT: usize = 1024;

/// Bytes of host messages and cursor images (as received) of one
/// [`PeerSource`] that may wait for the media worker.
pub const PEER_EVENT_BYTE_LIMIT: usize = 16 * 1024 * 1024;

/// Where a host message or cursor image came from. Each source has its own
/// budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerSource {
    /// The control lane (the session loop).
    ControlLane,
    /// The input/cursor lane (its lane worker).
    InputLane,
}

impl PeerSource {
    const fn index(self) -> usize {
        match self {
            Self::ControlLane => 0,
            Self::InputLane => 1,
        }
    }
}

/// What one source has waiting.
#[derive(Debug, Default, Clone, Copy)]
struct Budget {
    events: usize,
    bytes: usize,
}

#[derive(Debug, Default)]
struct Ledger {
    /// The source and charge of every waiting host message and cursor
    /// image, in channel order.
    charges: VecDeque<(PeerSource, usize)>,
    budgets: [Budget; 2],
    /// Lane resets sent and handed out: the input/cursor lane a position
    /// belongs to on each side.
    sent_resets: u64,
    handed_resets: u64,
    /// The lane whose one position event is waiting in the channel.
    position_waiting: Option<u64>,
    /// A newer position of that lane, handed out in place of the waiting one.
    newest_position: Option<(u64, Vec<u8>)>,
    /// Replaceable status: the newest sign-in result and connection hint.
    authenticated: LatestSlot,
    status_hint: LatestSlot,
    /// A presentation recovery request is waiting; another adds nothing.
    recovery_waiting: bool,
}

/// One replaceable event: at most one waits in the channel, and a newer one
/// is handed out in its place.
#[derive(Debug, Default)]
struct LatestSlot {
    waiting: bool,
    newest: Option<SessionEvent>,
}

impl LatestSlot {
    /// Whether `event` must be sent (nothing of its kind waits); otherwise
    /// it is kept as the newest.
    fn offer(&mut self, event: SessionEvent) -> Option<SessionEvent> {
        if self.waiting {
            self.newest = Some(event);
            return None;
        }
        self.waiting = true;
        Some(event)
    }

    /// The waiting event was handed out: the newest replaces it.
    fn settle(&mut self, event: SessionEvent) -> SessionEvent {
        self.waiting = false;
        self.newest.take().unwrap_or(event)
    }
}

#[derive(Debug, Default)]
struct Shared {
    ledger: Mutex<Ledger>,
    room: Notify,
}

impl Shared {
    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Sends what the Pier drives into the session's event channel, within the
/// bounds of this module.
#[derive(Debug, Clone)]
pub struct PeerEventSender {
    shared: Arc<Shared>,
    events: mpsc::UnboundedSender<SessionEvent>,
}

/// The session's event channel: the plain sender (Deck-side events), the
/// sender for what the Pier drives, and the receiving end.
#[must_use]
pub fn session_events() -> (
    mpsc::UnboundedSender<SessionEvent>,
    PeerEventSender,
    SessionEvents,
) {
    let (events, receiver) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared::default());
    (
        events.clone(),
        PeerEventSender {
            shared: Arc::clone(&shared),
            events,
        },
        SessionEvents {
            receiver,
            peer: Some(shared),
        },
    )
}

impl PeerEventSender {
    /// Queues a host message (`bytes` long as received) or a cursor image
    /// record, in order. Hands `event` back when the bounds are reached; the
    /// caller waits for [`Self::room`] or ends the session. Any other event
    /// is sent as is.
    ///
    /// # Errors
    ///
    /// The event itself, when `source` has [`PEER_EVENT_LIMIT`] events or
    /// [`PEER_EVENT_BYTE_LIMIT`] bytes waiting.
    #[allow(
        clippy::result_large_err,
        reason = "the refused event is handed straight back to be retried, never propagated"
    )]
    pub fn try_send(
        &self,
        source: PeerSource,
        event: SessionEvent,
        bytes: usize,
    ) -> Result<(), SessionEvent> {
        if !is_charged(&event) {
            let _ = self.events.send(event);
            return Ok(());
        }
        let mut ledger = self.shared.ledger();
        let budget = ledger.budgets[source.index()];
        if budget.events >= PEER_EVENT_LIMIT
            || budget
                .bytes
                .checked_add(bytes)
                .is_none_or(|total| total > PEER_EVENT_BYTE_LIMIT)
        {
            return Err(event);
        }
        // Charged before it is sent, under the same lock the receiver
        // settles with, so the charges stay in channel order.
        if self.events.send(event).is_ok() {
            ledger.charges.push_back((source, bytes));
            let budget = &mut ledger.budgets[source.index()];
            budget.events += 1;
            budget.bytes += bytes;
        }
        Ok(())
    }

    /// Resolves after the receiver has taken a host message or cursor
    /// image since the last refusal; try again then.
    pub async fn room(&self) {
        self.shared.room.notified().await;
    }

    /// Sends a host pointer position, latest wins: while this lane's
    /// previous position is still waiting, this one replaces it.
    pub fn send_cursor_position(&self, record: Vec<u8>) {
        let mut ledger = self.shared.ledger();
        let lane = ledger.sent_resets;
        if ledger.position_waiting == Some(lane) {
            ledger.newest_position = Some((lane, record));
            return;
        }
        if self
            .events
            .send(SessionEvent::CursorPosition(record))
            .is_ok()
        {
            ledger.position_waiting = Some(lane);
        }
    }

    /// Sends [`SessionEvent::CursorLaneReset`]: positions after it belong
    /// to the new lane.
    pub fn send_cursor_lane_reset(&self) {
        let mut ledger = self.shared.ledger();
        ledger.sent_resets += 1;
        ledger.newest_position = None;
        let _ = self.events.send(SessionEvent::CursorLaneReset);
    }

    /// Sends replaceable status, latest wins: a sign-in result
    /// ([`SessionEvent::Authenticated`]) or a connection hint
    /// ([`SessionEvent::ConnectionStatusHint`]). While one of its kind waits,
    /// this one replaces it. Every event of these two kinds goes through
    /// here. Any other event is sent as is.
    pub fn send_latest(&self, event: SessionEvent) {
        let mut ledger = self.shared.ledger();
        let slot = match &event {
            SessionEvent::Authenticated(_) => &mut ledger.authenticated,
            SessionEvent::ConnectionStatusHint(_) => &mut ledger.status_hint,
            _ => {
                let _ = self.events.send(event);
                return;
            }
        };
        if let Some(event) = slot.offer(event)
            && self.events.send(event).is_err()
        {
            slot.waiting = false;
        }
    }

    /// Asks the media worker for a presentation recovery; while one is
    /// waiting, another adds nothing.
    pub fn request_presentation_recovery(&self) {
        let mut ledger = self.shared.ledger();
        if ledger.recovery_waiting {
            return;
        }
        if self
            .events
            .send(SessionEvent::PresentationRecoveryRequested)
            .is_ok()
        {
            ledger.recovery_waiting = true;
        }
    }
}

const fn is_charged(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::Json(_) | SessionEvent::CursorUpdate(_))
}

/// The receiving end of the session's events. Same methods as the Tokio
/// receiver it wraps; each hands out the next event in order and settles
/// the bounds of what the Pier drove.
#[derive(Debug)]
pub struct SessionEvents {
    receiver: mpsc::UnboundedReceiver<SessionEvent>,
    peer: Option<Arc<Shared>>,
}

impl From<mpsc::UnboundedReceiver<SessionEvent>> for SessionEvents {
    /// A receiver without bounds of its own (tests, injected streams).
    fn from(receiver: mpsc::UnboundedReceiver<SessionEvent>) -> Self {
        Self {
            receiver,
            peer: None,
        }
    }
}

impl SessionEvents {
    /// Receives the next event.
    pub async fn recv(&mut self) -> Option<SessionEvent> {
        let event = self.receiver.recv().await?;
        Some(self.settle(event))
    }

    /// Receives the next event if one is waiting.
    ///
    /// # Errors
    ///
    /// As [`mpsc::UnboundedReceiver::try_recv`].
    pub fn try_recv(&mut self) -> Result<SessionEvent, mpsc::error::TryRecvError> {
        let event = self.receiver.try_recv()?;
        Ok(self.settle(event))
    }

    /// Blocks the current (non-async) thread for the next event.
    pub fn blocking_recv(&mut self) -> Option<SessionEvent> {
        let event = self.receiver.blocking_recv()?;
        Some(self.settle(event))
    }

    fn settle(&self, event: SessionEvent) -> SessionEvent {
        let Some(shared) = &self.peer else {
            return event;
        };
        match event {
            SessionEvent::Json(_) | SessionEvent::CursorUpdate(_) => {
                let mut ledger = shared.ledger();
                if let Some((source, bytes)) = ledger.charges.pop_front() {
                    let budget = &mut ledger.budgets[source.index()];
                    budget.events -= 1;
                    budget.bytes -= bytes;
                    drop(ledger);
                    if source == PeerSource::InputLane {
                        shared.room.notify_one();
                    }
                }
                event
            }
            SessionEvent::CursorPosition(record) => {
                let mut ledger = shared.ledger();
                let lane = ledger.handed_resets;
                if ledger.position_waiting == Some(lane) {
                    ledger.position_waiting = None;
                }
                let newest = ledger
                    .newest_position
                    .take_if(|(newest_lane, _)| *newest_lane == lane)
                    .map(|(_, newest)| newest);
                SessionEvent::CursorPosition(newest.unwrap_or(record))
            }
            SessionEvent::CursorLaneReset => {
                shared.ledger().handed_resets += 1;
                event
            }
            SessionEvent::Authenticated(_) => shared.ledger().authenticated.settle(event),
            SessionEvent::ConnectionStatusHint(_) => shared.ledger().status_hint.settle(event),
            SessionEvent::PresentationRecoveryRequested => {
                shared.ledger().recovery_waiting = false;
                event
            }
            other => other,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::time::Duration;

    fn json_event(value: Value) -> SessionEvent {
        SessionEvent::Json(value)
    }

    fn position(byte: u8) -> Vec<u8> {
        vec![byte; 4]
    }

    fn take_all(events: &mut SessionEvents) -> Vec<SessionEvent> {
        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    fn label(event: &SessionEvent) -> String {
        match event {
            SessionEvent::CursorPosition(record) => format!("position {}", record[0]),
            SessionEvent::CursorUpdate(record) => format!("image {}", record[0]),
            SessionEvent::CursorLaneReset => "reset".to_owned(),
            SessionEvent::Json(value) => format!("json {value}"),
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn a_lagging_worker_gets_only_the_newest_position() {
        let (_, peer, mut events) = session_events();
        for byte in 1..=100 {
            peer.send_cursor_position(position(byte));
        }
        let handed: Vec<String> = take_all(&mut events).iter().map(label).collect();
        assert_eq!(handed, vec!["position 100"]);
        peer.send_cursor_position(position(101));
        let handed: Vec<String> = take_all(&mut events).iter().map(label).collect();
        assert_eq!(handed, vec!["position 101"]);
    }

    #[test]
    fn a_lane_reset_keeps_each_lanes_positions_and_images_on_its_side() {
        let (_, peer, mut events) = session_events();
        peer.send_cursor_position(position(1));
        peer.try_send(
            PeerSource::InputLane,
            SessionEvent::CursorUpdate(vec![7]),
            1,
        )
        .unwrap();
        peer.send_cursor_position(position(2));
        peer.send_cursor_lane_reset();
        peer.send_cursor_position(position(10));
        peer.send_cursor_position(position(11));
        peer.try_send(
            PeerSource::InputLane,
            SessionEvent::CursorUpdate(vec![8]),
            1,
        )
        .unwrap();
        let handed: Vec<String> = take_all(&mut events).iter().map(label).collect();
        assert_eq!(
            handed,
            vec!["position 1", "image 7", "reset", "position 11", "image 8"]
        );
    }

    #[test]
    fn host_messages_and_images_are_bounded_and_never_dropped() {
        let (_, peer, mut events) = session_events();
        for index in 0..PEER_EVENT_LIMIT {
            peer.try_send(PeerSource::InputLane, json_event(Value::from(index)), 1)
                .unwrap();
        }
        let refused = peer
            .try_send(
                PeerSource::InputLane,
                SessionEvent::CursorUpdate(vec![1]),
                1,
            )
            .expect_err("full");
        assert!(matches!(refused, SessionEvent::CursorUpdate(_)));
        // The worker takes one; there is room for exactly one more.
        assert!(matches!(events.try_recv(), Ok(SessionEvent::Json(_))));
        peer.try_send(PeerSource::InputLane, refused, 1).unwrap();
        assert!(
            peer.try_send(PeerSource::InputLane, json_event(Value::Null), 1)
                .is_err(),
            "still bounded"
        );
        let handed = take_all(&mut events);
        assert_eq!(handed.len(), PEER_EVENT_LIMIT);
        assert!(matches!(handed.last(), Some(SessionEvent::CursorUpdate(_))));
    }

    #[test]
    fn the_byte_bound_counts_what_waits() {
        let (_, peer, mut events) = session_events();
        peer.try_send(
            PeerSource::InputLane,
            json_event(Value::Null),
            PEER_EVENT_BYTE_LIMIT - 10,
        )
        .unwrap();
        assert!(
            peer.try_send(PeerSource::InputLane, json_event(Value::Null), 11)
                .is_err()
        );
        peer.try_send(PeerSource::InputLane, json_event(Value::Null), 10)
            .unwrap();
        let _ = events.try_recv();
        peer.try_send(
            PeerSource::InputLane,
            json_event(Value::Null),
            PEER_EVENT_BYTE_LIMIT - 10,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn room_wakes_a_refused_producer() {
        let (_, peer, mut events) = session_events();
        for _ in 0..PEER_EVENT_LIMIT {
            peer.try_send(PeerSource::InputLane, json_event(Value::Null), 1)
                .unwrap();
        }
        let waiting = {
            let peer = peer.clone();
            tokio::spawn(async move {
                let mut pending = SessionEvent::CursorUpdate(vec![1]);
                loop {
                    match peer.try_send(PeerSource::InputLane, pending, 1) {
                        Ok(()) => return,
                        Err(event) => pending = event,
                    }
                    peer.room().await;
                }
            })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        let _ = events.recv().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("woken")
            .unwrap();
    }

    fn authenticated(index: usize) -> SessionEvent {
        SessionEvent::Authenticated(super::super::session::SessionAuthentication {
            kind: super::super::session::AuthenticationKind::Refresh,
            resume_grant: None,
            resume_window: None,
            resumed: false,
            session_log_id: index.to_string(),
        })
    }

    #[test]
    fn a_flood_of_sign_in_refreshes_leaves_only_the_newest_waiting() {
        let (_, peer, mut events) = session_events();
        for index in 0..10_000 {
            peer.send_latest(authenticated(index));
        }
        let handed = take_all(&mut events);
        assert_eq!(handed.len(), 1);
        assert!(matches!(
            &handed[0],
            SessionEvent::Authenticated(authentication) if authentication.session_log_id == "9999"
        ));
        peer.send_latest(authenticated(10_000));
        assert_eq!(take_all(&mut events).len(), 1, "the slot is free again");
    }

    #[test]
    fn a_flood_of_connection_hints_leaves_only_the_newest_waiting() {
        let (_, peer, mut events) = session_events();
        for index in 0..10_000 {
            peer.send_latest(SessionEvent::ConnectionStatusHint(Some(index.to_string())));
        }
        peer.send_latest(SessionEvent::ConnectionStatusHint(None));
        let handed = take_all(&mut events);
        assert_eq!(handed.len(), 1);
        assert!(matches!(
            handed[0],
            SessionEvent::ConnectionStatusHint(None)
        ));
    }

    #[test]
    fn a_flood_of_recovery_requests_leaves_one_waiting() {
        let (_, peer, mut events) = session_events();
        for _ in 0..10_000 {
            peer.request_presentation_recovery();
        }
        assert_eq!(take_all(&mut events).len(), 1);
        peer.request_presentation_recovery();
        assert_eq!(take_all(&mut events).len(), 1, "the next one is sent again");
    }

    /// The input/cursor lane held at its bound, refilling every slot the
    /// worker frees, as its lane worker does, while the control lane carries
    /// a health answer on every tick of a slow worker: no control message is
    /// ever refused (which would end the session), and every one is delivered
    /// in order. With one budget for both lanes the first answer is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_messages_get_through_while_the_input_lane_is_held_at_its_bound() {
        let (_, peer, mut events) = session_events();
        let input = {
            let peer = peer.clone();
            tokio::spawn(async move {
                loop {
                    let mut pending = SessionEvent::CursorUpdate(vec![1]);
                    loop {
                        match peer.try_send(PeerSource::InputLane, pending, 1024) {
                            Ok(()) => break,
                            Err(event) => pending = event,
                        }
                        peer.room().await;
                    }
                    tokio::task::yield_now().await;
                }
            })
        };
        let mut sent = Vec::new();
        let mut handed = Vec::new();
        for tick in 0..3_u64 {
            // A slow worker: it takes two events every 250 ms.
            tokio::time::sleep(Duration::from_millis(250)).await;
            for _ in 0..2 {
                if let Ok(SessionEvent::Json(value)) = events.try_recv() {
                    handed.push(value["sequence"].as_u64().unwrap());
                }
            }
            let pong = serde_json::json!({ "type": "health_pong", "sequence": tick });
            peer.try_send(PeerSource::ControlLane, SessionEvent::Json(pong), 64)
                .expect("a control message is never refused while the input lane is full");
            sent.push(tick);
        }
        input.abort();
        let _ = input.await;
        while let Ok(event) = events.try_recv() {
            if let SessionEvent::Json(value) = event {
                handed.push(value["sequence"].as_u64().unwrap());
            }
        }
        assert_eq!(sent, vec![0, 1, 2]);
        assert_eq!(handed, sent, "every control message, in order");
    }

    #[test]
    fn each_source_has_its_own_budget() {
        let (_, peer, mut events) = session_events();
        for _ in 0..PEER_EVENT_LIMIT {
            peer.try_send(
                PeerSource::InputLane,
                SessionEvent::CursorUpdate(vec![1]),
                1,
            )
            .unwrap();
        }
        assert!(
            peer.try_send(
                PeerSource::InputLane,
                SessionEvent::CursorUpdate(vec![1]),
                1
            )
            .is_err()
        );
        for _ in 0..PEER_EVENT_LIMIT {
            peer.try_send(PeerSource::ControlLane, json_event(Value::Null), 1)
                .unwrap();
        }
        assert!(
            peer.try_send(PeerSource::ControlLane, json_event(Value::Null), 1)
                .is_err()
        );
        // Taking an input event frees input room only.
        assert!(matches!(
            events.try_recv(),
            Ok(SessionEvent::CursorUpdate(_))
        ));
        assert!(
            peer.try_send(PeerSource::ControlLane, json_event(Value::Null), 1)
                .is_err()
        );
        peer.try_send(
            PeerSource::InputLane,
            SessionEvent::CursorUpdate(vec![1]),
            1,
        )
        .unwrap();
    }

    #[test]
    fn deck_side_events_are_never_bounded() {
        let (plain, peer, mut events) = session_events();
        for _ in 0..PEER_EVENT_LIMIT {
            peer.try_send(PeerSource::InputLane, json_event(Value::Null), 1)
                .unwrap();
        }
        plain.send(SessionEvent::MediaReady).unwrap();
        peer.try_send(
            PeerSource::InputLane,
            SessionEvent::PresentationRecoveryRequested,
            0,
        )
        .unwrap();
        let handed = take_all(&mut events);
        assert_eq!(handed.len(), PEER_EVENT_LIMIT + 2);
    }
}
