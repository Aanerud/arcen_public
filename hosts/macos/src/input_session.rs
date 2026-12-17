// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Applying a client's input to the local desktop.
//!
//! This is what turns a picture into a desktop someone can use. Messages
//! arrive as the same JSON the other hosts receive, are ordered through the
//! shared sequence tracker, and are injected with [`InputController`].
//!
//! Ordering matters more than it looks. Input arrives over a stream that can
//! reorder nothing but can certainly deliver a burst, and a button release
//! applied before its press leaves a button stuck down on someone's machine.
//! The shared tracker rejects anything that is not a strict advance, and
//! everything held is released when the session ends.

use std::collections::BTreeMap;

use arcen_input::{
    InputSequenceTracker, KeyboardEvent, LowLatencyMetadata, ModifierMask, PointerButton,
    PointerMotion, PointerScroll, RegionInputPipeline, RegionInputPipelineError, RegionPointMapper,
};
use arcen_protocol::messages::{
    GESTURE_MAGNIFY, GESTURE_ROTATE, GESTURE_SMART_ZOOM, GESTURE_SWIPE, GestureMagnifyMsg,
    GestureRotateMsg, GestureSmartZoomMsg, GestureSwipeMsg, KEY_RESET_MODIFIERS, KeyEventMsg,
    MOUSE_SCROLL, MouseButtonMsg, MouseMoveMsg, MouseScrollMsg, PEN_EVENT, PenEventMsg,
    REGION_PEN_EVENT, REGION_POINTER_BUTTON, REGION_POINTER_ENTER, REGION_POINTER_LEAVE,
    REGION_POINTER_MOTION, REGION_POINTER_SCROLL, RegionPenEventMsg, RegionPointerButtonMsg,
    RegionPointerEnterMsg, RegionPointerLeaveMsg, RegionPointerMotionMsg, RegionPointerScrollMsg,
    TEXT_COMMIT, TextCommitMsg, TextCommitResultMsg, TextRefusalReason,
};

/// Wire names the shared crate does not expose as constants.
const MOUSE_MOVE: &str = "mouse_move";
const MOUSE_BUTTON: &str = "mouse_button";
const KEY_EVENT: &str = "key_event";
use serde::Serialize;

use crate::input::{DesktopBounds, InputController, InputError, KeyOutcome, NativePoint};

/// Which input coordinate contract this stream accepts.
#[derive(Debug, Clone)]
pub enum InputMode {
    /// Legacy normalized full-desktop input.
    Legacy(DesktopBounds),
    /// Region-scoped input from multi-monitor-v1.
    Region(RegionInputSession),
}

impl InputMode {
    /// Starts the selected input session.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] when the native injector cannot be created.
    pub fn start(self) -> Result<InputSession, InputError> {
        match self {
            Self::Legacy(bounds) => InputSession::new(bounds),
            Self::Region(region) => InputSession::new_region(region),
        }
    }
}

/// Region-scoped multi-monitor input contract for one stream.
#[derive(Debug, Clone)]
pub struct RegionInputSession {
    applied_regions: arcen_media::AppliedRegionSet,
    bounds_by_region: BTreeMap<u32, DesktopBounds>,
}

impl RegionInputSession {
    #[must_use]
    pub fn new(
        applied_regions: arcen_media::AppliedRegionSet,
        bounds: Vec<(arcen_media::SessionMonitorId, DesktopBounds)>,
    ) -> Self {
        let bounds_by_region = bounds
            .into_iter()
            .map(|(monitor_id, bounds)| (u32::from(monitor_id.get()), bounds))
            .collect();
        Self {
            applied_regions,
            bounds_by_region,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MacRegionPointMapper {
    regions: [Option<MacRegionNativeMap>; arcen_media::MAX_MULTI_MONITOR_COUNT],
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MacRegionNativeMap {
    left: i64,
    top: i64,
    width: u32,
    height: u32,
    bounds: DesktopBounds,
}

impl MacRegionPointMapper {
    fn new(
        applied_regions: &arcen_media::AppliedRegionSet,
        bounds_by_region: &BTreeMap<u32, DesktopBounds>,
    ) -> Self {
        let mut regions = [None; arcen_media::MAX_MULTI_MONITOR_COUNT];
        for (index, region) in applied_regions.regions().iter().enumerate() {
            let rect = region.applied_rect();
            let origin = rect.origin();
            let size = rect.size();
            regions[index] = bounds_by_region
                .get(&region.id().get())
                .copied()
                .map(|bounds| MacRegionNativeMap {
                    left: origin.x,
                    top: origin.y,
                    width: size.width(),
                    height: size.height(),
                    bounds,
                });
        }
        Self { regions }
    }
}

impl RegionPointMapper for MacRegionPointMapper {
    type Point = NativePoint;
    type Error = RegionMappingError;

    fn map_applied(
        &self,
        point: arcen_media::AppliedPoint,
    ) -> Result<NativePoint, RegionMappingError> {
        for region in self.regions.into_iter().flatten() {
            let right = region.left + i64::from(region.width);
            let bottom = region.top + i64::from(region.height);
            if point.x >= region.left
                && point.y >= region.top
                && point.x < right
                && point.y < bottom
            {
                let local_x = (point.x - region.left) as f64;
                let local_y = (point.y - region.top) as f64;
                return Ok(NativePoint {
                    x: region.bounds.origin_x
                        + local_x * region.bounds.width / f64::from(region.width),
                    y: region.bounds.origin_y
                        + local_y * region.bounds.height / f64::from(region.height),
                });
            }
        }
        Err(RegionMappingError::PointOutsideDisplays(point))
    }
}

/// macOS-specific mapping failure for one region input point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionMappingError {
    PointOutsideDisplays(arcen_media::AppliedPoint),
}

impl std::fmt::Display for RegionMappingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PointOutsideDisplays(point) => {
                write!(
                    formatter,
                    "mapped region point {point:?} is outside the virtual displays"
                )
            }
        }
    }
}

impl std::error::Error for RegionMappingError {}

/// What a session did with the input it was sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct InputStats {
    /// Messages injected.
    pub applied: u64,
    /// Messages dropped because they arrived out of order.
    pub out_of_order: u64,
    /// Messages this host does not handle.
    pub unsupported: u64,
    /// Messages that were not valid JSON for their declared type.
    pub malformed: u64,
    /// Pen samples injected with their tablet surface intact.
    ///
    /// Counted separately from `applied` because a pen that is being received
    /// but not injected, and a pen that is not arriving at all, are different
    /// faults with the same symptom on screen.
    pub pen_samples: u64,
    /// Pen proximity transitions posted.
    pub pen_proximity_edges: u64,
    /// Keys this host has no macOS equivalent for.
    ///
    /// The controller refuses these rather than pressing the key that occupies
    /// the same physical position, so they must be reported: `applied` counted
    /// them as successes, which made a keyboard that silently drops a key look
    /// identical to one that works.
    pub unmapped_keys: u64,
    /// Pen samples refused because a field was outside its physical range.
    pub pen_rejected: u64,
    /// Scroll events posted to the desktop.
    ///
    /// Reported separately because `applied` counts every kind of input
    /// together, so a session where scrolling never arrives looks exactly like
    /// one where it works — which is not a distinction anyone can make from a
    /// total.
    pub scroll_events: u64,
    /// Committed-text characters typed.
    pub text_chars: u64,
    /// Committed-text characters refused (invalid text, or no way to type).
    pub text_refused: u64,
    /// Committed-text messages received (the session summary's count; never
    /// their text).
    pub text_commits: u64,
    /// Whether any key event reported Caps Lock on.
    pub caps_lock_used: bool,
}

/// The mouse buttons this host injects: the wire's 1 left, 2 middle, 3 right,
/// 4 back and 5 forward, through `CGEvent` on a desktop and through the
/// virtual pointer's five buttons at the login window. The hello advertises
/// exactly this, and nothing outside it is injected.
pub const ADVERTISED_MOUSE_BUTTONS: arcen_protocol::messages::MouseButtonsMsg = {
    use arcen_protocol::messages::InputCapabilityAvailability::Available;
    arcen_protocol::messages::MouseButtonsMsg {
        left: Available,
        middle: Available,
        right: Available,
        back: Available,
        forward: Available,
    }
};

/// What each gesture becomes on this host, for the hello.
///
/// None is native: AppKit has no public constructor for a pinch, rotation or
/// swipe event. A pinch and a smart zoom are the Control-scroll zoom
/// shortcut, a swipe is the Control-arrow Spaces shortcut (`Emulated`), and a
/// rotation has no equivalent at all (`Refused`). The login window creates no
/// `CGEvent`, so every gesture is refused there.
#[must_use]
pub const fn advertised_gesture_routes(
    login_window: bool,
) -> arcen_protocol::messages::GestureRoutesMsg {
    use arcen_protocol::messages::GestureRouteMsg::{Emulated, Refused};
    if login_window {
        return arcen_protocol::messages::GestureRoutesMsg {
            magnify: Refused,
            rotate: Refused,
            smart_zoom: Refused,
            swipe: Refused,
        };
    }
    arcen_protocol::messages::GestureRoutesMsg {
        magnify: Emulated,
        rotate: Refused,
        smart_zoom: Emulated,
        swipe: Emulated,
    }
}

/// Applies client input to the local desktop.
pub struct InputSession {
    controller: InputController,
    sequence: InputSequenceTracker,
    region: Option<RegionInputPipeline<MacRegionPointMapper>>,
    stats: InputStats,
    /// The `text_commit_result`s owed to the client, in order: draining held
    /// input can owe several.
    replies: std::collections::VecDeque<String>,
    /// Input held while this session's lock screen brings its password
    /// field up (shared `InputHold`): the key that woke it, then every
    /// message after it, in order.
    held: arcen_input::keyboard::InputHold<HeldInput>,
    /// Whether input was ever held this session (the session-end summary
    /// says only that, never how much: that would be a password's length).
    held_any: bool,
    /// The shared conversion of every scroll, single-display and region, to
    /// what this host injects; one per session, cleared with the rest of the
    /// held state.
    scroll: arcen_input::host_scroll::HostScrollTranslator,
    /// The region the last accepted pointer message was for: another one is a
    /// retarget, which clears what was gathered.
    scroll_region: Option<u32>,
}

/// One item of [`InputSession::held`].
#[derive(Debug, Clone)]
enum HeldInput {
    /// The key that woke the lock screen, already accepted in sequence.
    WokenKey(KeyboardEvent),
    /// A message that arrived while input was held.
    Message(String),
}

impl std::fmt::Debug for InputSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InputSession")
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl InputSession {
    /// Creates a session mapping normalized coordinates onto `bounds`.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] when no event source is available.
    pub fn new(bounds: DesktopBounds) -> Result<Self, InputError> {
        Ok(Self {
            controller: InputController::new(bounds)?,
            sequence: InputSequenceTracker::default(),
            region: None,
            stats: InputStats::default(),
            replies: std::collections::VecDeque::new(),
            held: arcen_input::keyboard::InputHold::default(),
            held_any: false,
            scroll: arcen_input::host_scroll::HostScrollTranslator::new(),
            scroll_region: None,
        })
    }

    /// Creates a session accepting region-scoped multi-monitor input.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] when no event source is available.
    pub fn new_region(region: RegionInputSession) -> Result<Self, InputError> {
        let bounds = region
            .bounds_by_region
            .values()
            .next()
            .copied()
            .ok_or(InputError::NoDesktopBounds)?;
        Ok(Self {
            controller: InputController::new(bounds)?,
            sequence: InputSequenceTracker::default(),
            region: Some(RegionInputPipeline::new(
                region.applied_regions.clone(),
                MacRegionPointMapper::new(&region.applied_regions, &region.bounds_by_region),
            )),
            stats: InputStats::default(),
            replies: std::collections::VecDeque::new(),
            held: arcen_input::keyboard::InputHold::default(),
            held_any: false,
            scroll: arcen_input::host_scroll::HostScrollTranslator::new(),
            scroll_region: None,
        })
    }

    /// Returns what has happened so far.
    #[must_use]
    pub fn stats(&self) -> InputStats {
        // The controller owns the pen counters because it is what posts the
        // events; reading them here keeps one source of truth rather than two
        // counters that can disagree.
        let controller = self.controller.stats();
        InputStats {
            pen_samples: controller.pen_samples,
            pen_proximity_edges: controller.pen_proximity_edges,
            unmapped_keys: controller.unmapped_keys,
            scroll_events: controller.scroll_events,
            text_chars: controller.text_chars,
            ..self.stats
        }
    }

    /// Whether this session can type committed text.
    #[must_use]
    pub const fn types_text(&self) -> bool {
        self.controller.types_text()
    }

    /// Takes the session layout's latest `host_keymap` notice
    /// ([`InputController::set_host_keymap`]).
    pub fn set_host_keymap(&mut self, notice: &arcen_protocol::messages::HostKeymapMsg) {
        self.controller.set_host_keymap(notice);
    }

    /// Takes the oldest reply owed to the client, if any. Call until it
    /// returns `None`: [`Self::apply_held`] can owe several.
    pub fn take_reply(&mut self) -> Option<String> {
        self.replies.pop_front()
    }

    /// Applies one message.
    ///
    /// Unknown message types and malformed payloads are counted and ignored
    /// rather than ending the session: a client sending something this host
    /// does not implement should lose that feature, not its desktop.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] only when injection itself fails.
    pub fn apply(&mut self, json: &str) -> Result<(), InputError> {
        if self.held.due().is_some() {
            let _ = self.held.defer(HeldInput::Message(json.to_owned()));
            return Ok(());
        }
        self.apply_now(json)
    }

    /// When held input is due ([`Self::apply_held`]), if any is held.
    #[must_use]
    pub const fn held_input_due(&self) -> Option<std::time::Instant> {
        self.held.due()
    }

    /// Applies the input held for the lock screen once it is due at `now`,
    /// in the order it arrived. The session loop calls this from a timer at
    /// [`Self::held_input_due`]; nothing waits on the loop.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] only when injection itself fails.
    pub fn apply_held(&mut self, now: std::time::Instant) -> Result<(), InputError> {
        while let Some(item) = self.held.next_due(now) {
            match item {
                HeldInput::WokenKey(event) => {
                    let before_unmapped = self.controller.stats().unmapped_keys;
                    self.controller.key_event_after_wake(&event)?;
                    if self.controller.stats().unmapped_keys == before_unmapped {
                        self.stats.applied += 1;
                    }
                }
                HeldInput::Message(json) => self.apply_now(&json)?,
            }
        }
        Ok(())
    }

    fn apply_now(&mut self, json: &str) -> Result<(), InputError> {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
            self.stats.malformed += 1;
            return Ok(());
        };
        let Some(kind) = value.get("type").and_then(serde_json::Value::as_str) else {
            self.stats.malformed += 1;
            return Ok(());
        };

        match kind {
            REGION_POINTER_ENTER
            | REGION_POINTER_LEAVE
            | REGION_POINTER_MOTION
            | REGION_POINTER_BUTTON
            | REGION_POINTER_SCROLL
            | REGION_PEN_EVENT => self.apply_region(kind, &value),
            MOUSE_MOVE => self.apply_move(&value),
            MOUSE_BUTTON => self.apply_button(&value),
            MOUSE_SCROLL => self.apply_scroll(&value),
            KEY_EVENT => self.apply_key(&value),
            TEXT_COMMIT => {
                self.apply_text(&value);
                Ok(())
            }
            PEN_EVENT => self.apply_pen(&value),
            GESTURE_MAGNIFY => self.apply_gesture_magnify(&value),
            GESTURE_ROTATE => self.apply_gesture_rotate(&value),
            GESTURE_SMART_ZOOM => self.apply_gesture_smart_zoom(&value),
            GESTURE_SWIPE => self.apply_gesture_swipe(&value),
            // A client that has lost track of what it is holding asks for
            // everything to be let go. Honouring it is what keeps a modifier
            // from sticking after an alt-tab away from the client window.
            KEY_RESET_MODIFIERS => {
                // What a gesture left half-gathered belongs to no screen now.
                self.clear_scroll();
                self.controller.release_all()?;
                self.stats.applied += 1;
                Ok(())
            }
            _ => {
                self.stats.unsupported += 1;
                Ok(())
            }
        }
    }

    fn apply_gesture_magnify(&mut self, value: &serde_json::Value) -> Result<(), InputError> {
        let Ok(message) = serde_json::from_value::<GestureMagnifyMsg>(value.clone()) else {
            self.stats.malformed += 1;
            return Ok(());
        };
        if !self.accepts(message.sequence) {
            return Ok(());
        }
        let posted = self.controller.gesture_magnify(&message)?;
        self.count_gesture(posted);
        Ok(())
    }

    /// Forgets every fraction of a notch or pixel, in the session's shared
    /// converter and in the injector's own: a gesture's leftover is never
    /// posted at another screen, after a reset or a retarget.
    fn clear_scroll(&mut self) {
        self.scroll.clear();
        self.controller.clear_scroll();
        self.scroll_region = None;
    }

    /// A gesture this host declined, or could not post, is not applied: the
    /// Deck is told what is carried out by the hello's routes, and this
    /// count must say what really was.
    fn count_gesture(&mut self, posted: bool) {
        if posted {
            self.stats.applied += 1;
        } else {
            self.stats.unsupported += 1;
        }
    }

    fn apply_gesture_rotate(&mut self, value: &serde_json::Value) -> Result<(), InputError> {
        let Ok(message) = serde_json::from_value::<GestureRotateMsg>(value.clone()) else {
            self.stats.malformed += 1;
            return Ok(());
        };
        if !self.accepts(message.sequence) {
            return Ok(());
        }
        let posted = self.controller.gesture_rotate(&message)?;
        self.count_gesture(posted);
        Ok(())
    }

    fn apply_gesture_smart_zoom(&mut self, value: &serde_json::Value) -> Result<(), InputError> {
        let Ok(message) = serde_json::from_value::<GestureSmartZoomMsg>(value.clone()) else {
            self.stats.malformed += 1;
            return Ok(());
        };
        if !self.accepts(message.sequence) {
            return Ok(());
        }
        let posted = self.controller.gesture_smart_zoom(&message)?;
        self.count_gesture(posted);
        Ok(())
    }

    fn apply_gesture_swipe(&mut self, value: &serde_json::Value) -> Result<(), InputError> {
        let Ok(message) = serde_json::from_value::<GestureSwipeMsg>(value.clone()) else {
            self.stats.malformed += 1;
            return Ok(());
        };
        if !self.accepts(message.sequence) {
            return Ok(());
        }
        self.controller.gesture_swipe(&message)?;
        self.stats.applied += 1;
        Ok(())
    }

    /// Types committed text. Not ordered against key and pointer input: a
    /// commit's sequence numbers commits, as on the other hosts. A commit
    /// that cannot be typed is refused to the client, never ends the session.
    fn apply_text(&mut self, value: &serde_json::Value) {
        let Ok(message) = serde_json::from_value::<TextCommitMsg>(value.clone()) else {
            self.stats.malformed += 1;
            return;
        };
        self.stats.text_commits += 1;
        // Control characters would act as keys (a Unicode CR is Return to
        // many applications): keys go as key events.
        let refusal = if message.validate().is_err() {
            Some(TextRefusalReason::InvalidText)
        } else {
            match self.controller.text_commit(&message.text) {
                Ok(_) => None,
                Err(InputError::VirtualHidUnavailable) => Some(TextRefusalReason::HostUnsupported),
                Err(error) => {
                    tracing::debug!(
                        target: arcen_telemetry::names::target::HID,
                        %error,
                        "text_commit could not be typed"
                    );
                    Some(TextRefusalReason::InputUnavailable)
                }
            }
        };
        let Some(reason) = refusal else {
            self.stats.applied += 1;
            return;
        };
        let report = arcen_input::text::TextDeliveryReport::refused(&message.text, reason);
        self.stats.text_refused += u64::from(report.refused_chars);
        let reply = serde_json::to_string(&TextCommitResultMsg {
            sequence: message.sequence,
            refused_chars: report.refused_chars,
            refused_text: report.refused_text,
            reason,
            ..TextCommitResultMsg::default()
        })
        .ok();
        if let Some(reply) = reply {
            self.replies.push_back(reply);
        }
    }

    /// Returns whether `sequence` may be applied, counting it if not.
    fn accepts(&mut self, sequence: u64) -> bool {
        if self.sequence.accept(sequence) {
            true
        } else {
            self.stats.out_of_order += 1;
            false
        }
    }

    fn apply_move(&mut self, value: &serde_json::Value) -> Result<(), InputError> {
        let Ok(message) = serde_json::from_value::<MouseMoveMsg>(value.clone()) else {
            self.stats.malformed += 1;
            return Ok(());
        };
        if !self.accepts(message.sequence) {
            return Ok(());
        }
        self.controller.pointer_motion(&PointerMotion {
            x: message.x,
            y: message.y,
            server_x: None,
            server_y: None,
            metadata: metadata(message.sequence, message.timestamp_ns),
        })?;
        self.stats.applied += 1;
        Ok(())
    }

    fn apply_button(&mut self, value: &serde_json::Value) -> Result<(), InputError> {
        let Ok(message) = serde_json::from_value::<MouseButtonMsg>(value.clone()) else {
            self.stats.malformed += 1;
            return Ok(());
        };
        if !self.accepts(message.sequence) {
            return Ok(());
        }
        if !ADVERTISED_MOUSE_BUTTONS.accepts(message.button) {
            self.stats.unsupported += 1;
            return Ok(());
        }
        self.controller.pointer_button(&pointer_button(&message))?;
        self.stats.applied += 1;
        Ok(())
    }

    fn apply_scroll(&mut self, value: &serde_json::Value) -> Result<(), InputError> {
        let Ok(message) = serde_json::from_value::<MouseScrollMsg>(value.clone()) else {
            self.stats.malformed += 1;
            return Ok(());
        };
        if !self.accepts(message.sequence) {
            return Ok(());
        }
        let route = self.controller.pixel_scroll_route();
        let host = match self.scroll.single(&message, route) {
            Ok(host) => host,
            Err(error) => {
                // A refused route or an unusable sample moves nothing and
                // leaves the converter as it was.
                tracing::debug!(
                    target: arcen_telemetry::names::target::HID,
                    %error,
                    "scroll refused"
                );
                self.stats.malformed += 1;
                return Ok(());
            }
        };
        self.controller
            .pointer_scroll(&pointer_scroll(&message), host)?;
        self.stats.applied += 1;
        Ok(())
    }

    fn apply_key(&mut self, value: &serde_json::Value) -> Result<(), InputError> {
        let Ok(message) = serde_json::from_value::<KeyEventMsg>(value.clone()) else {
            self.stats.malformed += 1;
            return Ok(());
        };
        if !self.accepts(message.sequence) {
            return Ok(());
        }
        self.stats.caps_lock_used |= message.caps_lock_on == Some(true);
        let before_unmapped = self.controller.stats().unmapped_keys;
        let event = KeyboardEvent {
            key_id: message.scan_code,
            pressed: message.pressed,
            modifiers: ModifierMask(message.modifiers),
            caps_lock_on: message.caps_lock_on,
            num_lock_on: None,
            scroll_lock_on: None,
            metadata: metadata(message.sequence, message.timestamp_ns),
        };
        if self.controller.key_event(&event)? == KeyOutcome::HoldForWake {
            self.held.hold(
                std::time::Instant::now() + arcen_input::keyboard::LOCK_SCREEN_WAKE_SETTLE,
                HeldInput::WokenKey(event),
            );
            self.held_any = true;
            return Ok(());
        }
        // Only if a key was actually posted. The controller refuses a key it
        // has no macOS equivalent for, and counting that as applied made a
        // keyboard silently dropping keys indistinguishable from one that
        // works. The controller's own counter is the evidence.
        if self.controller.stats().unmapped_keys == before_unmapped {
            self.stats.applied += 1;
        }
        Ok(())
    }

    /// Applies a pen sample.
    ///
    /// The sample is validated before injection rather than trusted. A pen
    /// carries more fields than a mouse and each is a physical quantity with a
    /// range; a value outside it is a bug or a hostile peer, and injecting it
    /// puts an impossible pressure or tilt in front of a drawing application.
    fn apply_pen(&mut self, value: &serde_json::Value) -> Result<(), InputError> {
        let Ok(message) = serde_json::from_value::<PenEventMsg>(value.clone()) else {
            self.stats.malformed += 1;
            return Ok(());
        };
        if message.validate().is_err() {
            // Counted as a pen rejection rather than as generic malformed
            // input: a client whose pen is out of range is a different report
            // from one sending unparseable JSON.
            self.stats.pen_rejected += 1;
            return Ok(());
        }
        if !self.accepts(message.sequence) {
            return Ok(());
        }
        self.controller.pen_event(&message)?;
        self.stats.applied += 1;
        Ok(())
    }

    /// Applies a pen sample this host read from a bridged tablet itself
    /// (Native tablet, ADR 0022 §14). It is not part of the Deck's
    /// sequenced stream, so it bypasses sequencing, but it is validated like
    /// any other sample and mapped onto the whole desktop the way a tablet in
    /// absolute mode maps onto the screen.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] only when injection itself fails.
    pub fn apply_host_pen(&mut self, message: &PenEventMsg) -> Result<(), InputError> {
        if message.validate().is_err() {
            self.stats.pen_rejected += 1;
            return Ok(());
        }
        self.controller.pen_event(message)?;
        self.stats.applied += 1;
        Ok(())
    }

    fn apply_region(&mut self, kind: &str, value: &serde_json::Value) -> Result<(), InputError> {
        let Some(pipeline) = self.region.as_mut() else {
            self.stats.unsupported += 1;
            return Ok(());
        };
        let mut region_id = None;
        let result = match kind {
            REGION_POINTER_ENTER => {
                let Ok(message) = serde_json::from_value::<RegionPointerEnterMsg>(value.clone())
                else {
                    self.stats.malformed += 1;
                    return Ok(());
                };
                region_id = Some(message.position.region_id);
                pipeline
                    .pointer_enter(&message)
                    .map(|point| RegionAction::Motion(point))
            }
            REGION_POINTER_LEAVE => {
                let Ok(message) = serde_json::from_value::<RegionPointerLeaveMsg>(value.clone())
                else {
                    self.stats.malformed += 1;
                    return Ok(());
                };
                region_id = Some(message.position.region_id);
                pipeline
                    .pointer_leave(&message)
                    .map(|point| RegionAction::Motion(point))
            }
            REGION_POINTER_MOTION => {
                let Ok(message) = serde_json::from_value::<RegionPointerMotionMsg>(value.clone())
                else {
                    self.stats.malformed += 1;
                    return Ok(());
                };
                region_id = Some(message.position.region_id);
                pipeline
                    .pointer_motion(&message)
                    .map(|point| RegionAction::Motion(point))
            }
            REGION_POINTER_BUTTON => {
                let Ok(message) = serde_json::from_value::<RegionPointerButtonMsg>(value.clone())
                else {
                    self.stats.malformed += 1;
                    return Ok(());
                };
                pipeline.pointer_button(&message).map(RegionAction::Button)
            }
            REGION_POINTER_SCROLL => {
                let Ok(message) = serde_json::from_value::<RegionPointerScrollMsg>(value.clone())
                else {
                    self.stats.malformed += 1;
                    return Ok(());
                };
                region_id = Some(message.position.region_id);
                pipeline.pointer_scroll(&message).map(RegionAction::Scroll)
            }
            REGION_PEN_EVENT => {
                let Ok(message) = serde_json::from_value::<RegionPenEventMsg>(value.clone()) else {
                    self.stats.malformed += 1;
                    return Ok(());
                };
                pipeline.pen(&message).map(RegionAction::Pen)
            }
            _ => unreachable!("region kind was prefiltered"),
        };
        match result {
            Ok(action) => {
                // The pointer entering or leaving, or any accepted message for
                // another region, retargets: what a gesture left gathered
                // never reaches another screen.
                if matches!(kind, REGION_POINTER_ENTER | REGION_POINTER_LEAVE) {
                    self.clear_scroll();
                }
                if let Some(region) = region_id {
                    if self.scroll_region != Some(region) {
                        self.clear_scroll();
                        self.scroll_region = Some(region);
                    }
                }
                self.inject_region_action(action)
            }
            Err(RegionInputPipelineError::State(_)) => {
                self.stats.out_of_order += 1;
                Ok(())
            }
            Err(RegionInputPipelineError::Wire(_) | RegionInputPipelineError::Contract(_)) => {
                self.stats.malformed += 1;
                Ok(())
            }
            Err(RegionInputPipelineError::Transform(_) | RegionInputPipelineError::Mapping(_)) => {
                self.stats.malformed += 1;
                Ok(())
            }
        }
    }

    fn inject_region_action(&mut self, action: RegionAction) -> Result<(), InputError> {
        match action {
            RegionAction::Motion(point) => {
                self.controller.post_native_motion(point)?;
                self.stats.applied += 1;
            }
            RegionAction::Button(button) => {
                if !ADVERTISED_MOUSE_BUTTONS.accepts(button.button) {
                    self.stats.unsupported += 1;
                    return Ok(());
                }
                self.controller.native_pointer_button(
                    button.button,
                    button.pressed,
                    button.position,
                )?;
                self.stats.applied += 1;
            }
            RegionAction::Scroll(scroll) => {
                // One conversion for both wires: wheel units, or native
                // pixels only because the route says so.
                let route = self.controller.pixel_scroll_route();
                let host = match self.scroll.region(
                    scroll.unit,
                    scroll.phase,
                    scroll.delta_x,
                    scroll.delta_y,
                    route,
                ) {
                    Ok(host) => host,
                    Err(error) => {
                        tracing::debug!(
                            target: arcen_telemetry::names::target::HID,
                            %error,
                            "region scroll refused"
                        );
                        self.stats.malformed += 1;
                        return Ok(());
                    }
                };
                self.controller
                    .native_pointer_scroll(scroll.position, host)?;
                self.stats.applied += 1;
            }
            RegionAction::Pen(pen) => {
                let message = PenEventMsg {
                    x: 0.0,
                    y: 0.0,
                    pressure: pen.sample.pressure,
                    tilt_x_degrees: pen.sample.tilt_x_degrees,
                    tilt_y_degrees: pen.sample.tilt_y_degrees,
                    rotation_degrees: pen.sample.rotation_degrees,
                    tool: arcen_input::wire_pen_tool(pen.sample.tool),
                    in_proximity: pen.sample.in_proximity,
                    touching: pen.sample.touching,
                    buttons: pen.sample.buttons,
                    sequence: 0,
                    ..PenEventMsg::default()
                };
                self.controller.native_pen_event(&message, pen.position)?;
                self.stats.applied += 1;
            }
        }
        Ok(())
    }

    /// Releases everything this session is holding.
    ///
    /// Called when the session ends, so a dropped client never leaves a key or
    /// button down on the physical machine.
    ///
    /// # Errors
    ///
    /// Returns the first [`InputError`] encountered, after attempting all
    /// releases.
    pub fn release_all(&mut self) -> Result<(), InputError> {
        // Nothing held was posted, so dropping it leaves nothing down; what
        // was posted before the hold is released below.
        let held_dropped = self.held.clear() > 0;
        let lock_screen = self.controller.stats();
        // Wakes and submits are per visit to the lock screen and per
        // attempt, never per key; whether input was held or dropped is a
        // yes or no. Nothing here may grow with what was typed.
        if lock_screen.lock_screen_wakes + lock_screen.lock_screen_submits > 0 {
            tracing::info!(
                target: arcen_telemetry::names::target::HID,
                lock_screen_wakes = lock_screen.lock_screen_wakes,
                submit_declarations = lock_screen.lock_screen_submits,
                input_held = self.held_any,
                held_dropped,
                "lock screen typing this session"
            );
        }
        self.scroll.clear();
        self.controller.release_all()
    }
}

enum RegionAction {
    Motion(NativePoint),
    Button(arcen_input::MappedRegionButton<NativePoint>),
    Scroll(arcen_input::MappedRegionScroll<NativePoint>),
    Pen(arcen_input::MappedRegionPen<NativePoint>),
}

fn metadata(sequence: u64, timestamp_ns: u64) -> LowLatencyMetadata {
    LowLatencyMetadata {
        sequence,
        timestamp_ns,
        ..LowLatencyMetadata::default()
    }
}

fn pointer_motion(x: f64, y: f64, sequence: u64, timestamp_ns: u64) -> PointerMotion {
    PointerMotion {
        x,
        y,
        server_x: None,
        server_y: None,
        metadata: metadata(sequence, timestamp_ns),
    }
}

fn pointer_button(message: &MouseButtonMsg) -> PointerButton {
    PointerButton {
        button: message.button,
        pressed: message.pressed,
        motion_mode: pointer_motion_mode(message.motion_mode),
        position: pointer_motion(message.x, message.y, message.sequence, message.timestamp_ns),
    }
}

fn pointer_scroll(message: &MouseScrollMsg) -> PointerScroll {
    PointerScroll {
        delta_x: message.dx,
        delta_y: message.dy,
        unit: message.unit.into(),
        phase: match message.phase {
            arcen_protocol::messages::ScrollPhaseMsg::None => arcen_input::ScrollPhase::None,
            arcen_protocol::messages::ScrollPhaseMsg::Began => arcen_input::ScrollPhase::Began,
            arcen_protocol::messages::ScrollPhaseMsg::Changed => arcen_input::ScrollPhase::Changed,
            arcen_protocol::messages::ScrollPhaseMsg::Ended => arcen_input::ScrollPhase::Ended,
            arcen_protocol::messages::ScrollPhaseMsg::Cancelled => {
                arcen_input::ScrollPhase::Cancelled
            }
        },
        motion_mode: pointer_motion_mode(message.motion_mode),
        position: pointer_motion(message.x, message.y, message.sequence, message.timestamp_ns),
    }
}

const fn pointer_motion_mode(
    mode: arcen_protocol::messages::PointerMotionMode,
) -> arcen_input::PointerMotionMode {
    match mode {
        arcen_protocol::messages::PointerMotionMode::Absolute => {
            arcen_input::PointerMotionMode::Absolute
        }
        arcen_protocol::messages::PointerMotionMode::Relative => {
            arcen_input::PointerMotionMode::Relative
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_key_with_no_mac_equivalent_is_reported_not_substituted() {
        // Insert used to be translated to Help, which occupies the same
        // physical position and is a different key. That does not give the
        // person Insert; it presses something else. And the unmapped result
        // was counted as `applied`, so a keyboard silently dropping keys
        // looked exactly like one that works.
        let Some(mut session) = session() else {
            return;
        };
        const QT_INSERT: u32 = 0x0100_0006;
        let event = serde_json::json!({
            "type": "key_event",
            "scan_code": QT_INSERT,
            "pressed": true,
            "modifiers": 0,
            "caps_lock_on": false,
            "sequence": 1,
            "timestamp_ns": 0,
        })
        .to_string();
        session.apply(&event).expect("no panic");
        let stats = session.stats();
        assert_eq!(stats.unmapped_keys, 1, "the gap must be visible");
        assert_eq!(stats.applied, 0, "nothing was pressed, so nothing applied");
    }
    use super::*;
    use serde_json::json;

    fn bounds() -> DesktopBounds {
        DesktopBounds::new(0.0, 0.0, 1920.0, 1080.0)
    }

    fn session() -> Option<InputSession> {
        // Without an event source there is nothing to test against; that is a
        // machine without Accessibility, not a failing assertion.
        InputSession::new(bounds()).ok()
    }

    fn applied_regions_for_mapping() -> arcen_media::AppliedRegionSet {
        let generation = arcen_media::RegionGeneration::new(1).expect("generation");
        let descriptor = |id: u32, primary: bool| {
            arcen_media::RegionDescriptor::new(
                arcen_media::RegionId::new(id).expect("region id"),
                arcen_media::OutputIdentity::new(format!("display-{id}")).expect("identity"),
                arcen_media::LogicalRect::new(
                    arcen_media::LogicalPoint::from_pixels(0, 0).expect("origin"),
                    arcen_media::LogicalSize::from_pixels(1920, 1080).expect("size"),
                )
                .expect("logical rect"),
                arcen_media::PhysicalSize::new(1920, 1080).expect("physical"),
                arcen_media::Scale120::new(120).expect("scale"),
                arcen_media::OutputTransform::Normal,
                primary,
            )
        };
        let first = descriptor(1, true);
        let second = descriptor(2, false);
        arcen_media::AppliedRegionSet::new(
            generation,
            vec![
                arcen_media::AppliedRegionDescriptor::new(
                    first,
                    arcen_media::AppliedRect::new(
                        arcen_media::AppliedPoint::new(0, 0),
                        arcen_media::AppliedSize::new(1920, 1080).expect("size"),
                    )
                    .expect("rect"),
                )
                .expect("first"),
                arcen_media::AppliedRegionDescriptor::new(
                    second,
                    arcen_media::AppliedRect::new(
                        arcen_media::AppliedPoint::new(1920, 0),
                        arcen_media::AppliedSize::new(1920, 1080).expect("size"),
                    )
                    .expect("rect"),
                )
                .expect("second"),
            ],
        )
        .expect("applied regions")
    }

    #[test]
    fn region_coordinate_mapping_targets_the_matching_global_display() {
        let regions = applied_regions_for_mapping();
        let mut bounds = BTreeMap::new();
        bounds.insert(1, DesktopBounds::new(-1920.0, 0.0, 1920.0, 1080.0));
        bounds.insert(2, DesktopBounds::new(0.0, 0.0, 1920.0, 1080.0));
        let mapper = MacRegionPointMapper::new(&regions, &bounds);

        let left = mapper
            .map_applied(arcen_media::AppliedPoint::new(100, 50))
            .expect("left display");
        let right = mapper
            .map_applied(arcen_media::AppliedPoint::new(2020, 50))
            .expect("right display");

        assert_eq!(
            left,
            NativePoint {
                x: -1820.0,
                y: 50.0
            }
        );
        assert_eq!(right, NativePoint { x: 100.0, y: 50.0 });
    }

    #[test]
    fn relative_button_motion_mode_survives_wire_decode() {
        let Ok(message) = serde_json::from_value::<MouseButtonMsg>(json!({
            "type": MOUSE_BUTTON,
            "x": -12.0,
            "y": 7.0,
            "button": 1,
            "pressed": true,
            "motion_mode": "relative",
            "sequence": 42,
            "timestamp_ns": 99
        })) else {
            panic!("button message");
        };

        let event = pointer_button(&message);

        assert_eq!(event.motion_mode, arcen_input::PointerMotionMode::Relative);
        assert!((event.position.x + 12.0).abs() < f64::EPSILON);
        assert!((event.position.y - 7.0).abs() < f64::EPSILON);
    }

    #[test]
    fn scroll_position_and_motion_mode_survive_wire_decode() {
        let Ok(message) = serde_json::from_value::<MouseScrollMsg>(json!({
            "type": MOUSE_SCROLL,
            "x": 0.75,
            "y": 0.25,
            "dx": 1.0,
            "dy": -3.0,
            "motion_mode": "absolute",
            "sequence": 43,
            "timestamp_ns": 100
        })) else {
            panic!("scroll message");
        };

        let event = pointer_scroll(&message);

        assert_eq!(event.motion_mode, arcen_input::PointerMotionMode::Absolute);
        assert!((event.position.x - 0.75).abs() < f64::EPSILON);
        assert!((event.position.y - 0.25).abs() < f64::EPSILON);
        assert_eq!(event.position.metadata.sequence, 43);
        assert_eq!(event.unit, arcen_input::ScrollUnit::Line, "the default");
    }

    #[test]
    fn each_wire_scroll_unit_keeps_its_own_meaning_through_decode() {
        let unit = |name: &str| {
            let message = serde_json::from_value::<MouseScrollMsg>(json!({
                "type": MOUSE_SCROLL, "x": 0.5, "y": 0.5, "dx": 0.0, "dy": 30.0,
                "unit": name, "phase": "began", "sequence": 1, "timestamp_ns": 0
            }))
            .expect("scroll message");
            pointer_scroll(&message)
        };
        assert_eq!(unit("wheel").unit, arcen_input::ScrollUnit::Wheel);
        assert_eq!(unit("pixel").unit, arcen_input::ScrollUnit::Pixel);
        assert_eq!(unit("pixel").phase, arcen_input::ScrollPhase::Began);
        assert!((unit("wheel").delta_y - 30.0).abs() < f64::EPSILON);
        // The retired point unit is not read as any of them.
        assert!(
            serde_json::from_value::<MouseScrollMsg>(json!({
                "type": MOUSE_SCROLL, "x": 0.5, "y": 0.5, "dx": 0.0, "dy": 1.0,
                "unit": "point", "sequence": 1, "timestamp_ns": 0
            }))
            .is_err()
        );
    }

    #[test]
    fn region_scroll_follows_this_hosts_pixel_route() {
        use arcen_input::host_scroll::{HostScroll, HostScrollError, HostScrollTranslator};
        use arcen_input::{
            ScrollPhase::Changed,
            ScrollUnit::{Line, Pixel, Wheel},
        };
        use arcen_protocol::messages::GestureRouteMsg::Unknown;
        // A desktop injects logical pixels natively; a notch and a wheel
        // fraction stay wheel travel in 120ths whatever the pixel route.
        let native = crate::input::pixel_scroll_route(false);
        let mut host = HostScrollTranslator::new();
        assert_eq!(
            host.region(Pixel, Changed, -240, 360, native),
            Ok(HostScroll::NativePixels {
                horizontal: -240,
                vertical: 360,
                phase: Changed
            })
        );
        assert_eq!(
            host.region(Line, Changed, 0, 120, native),
            Ok(HostScroll::Wheel {
                horizontal: 0,
                vertical: 120,
                source: Line,
                phase: Changed
            })
        );
        assert_eq!(
            host.region(Wheel, Changed, 0, 30, native),
            Ok(HostScroll::Wheel {
                horizontal: 0,
                vertical: 30,
                source: Wheel,
                phase: Changed
            })
        );
        // The login window's virtual pointer: a pixel is one wheel unit.
        let emulated = crate::input::pixel_scroll_route(true);
        let mut host = HostScrollTranslator::new();
        assert_eq!(
            host.region(Pixel, Changed, 0, 360, emulated),
            Ok(HostScroll::Wheel {
                horizontal: 0,
                vertical: 3,
                source: Pixel,
                phase: Changed
            })
        );
        // A route that is not stated authorizes no pixel at all.
        assert_eq!(
            host.region(Pixel, Changed, 0, 120, Unknown),
            Err(HostScrollError::PixelRouteUnavailable(Unknown))
        );
    }

    #[test]
    fn the_hello_offers_exactly_the_buttons_that_are_injected() {
        assert!((1..=5).all(|button| ADVERTISED_MOUSE_BUTTONS.accepts(button)));
        assert!(!ADVERTISED_MOUSE_BUTTONS.accepts(0));
        assert!(!ADVERTISED_MOUSE_BUTTONS.accepts(6));
    }

    #[test]
    fn gestures_are_emulated_or_refused_and_none_is_native() {
        use arcen_protocol::messages::GestureRouteMsg::{Emulated, Native, Refused};
        let desktop = advertised_gesture_routes(false);
        assert_eq!(
            [
                desktop.magnify,
                desktop.rotate,
                desktop.smart_zoom,
                desktop.swipe
            ],
            [Emulated, Refused, Emulated, Emulated]
        );
        let login = advertised_gesture_routes(true);
        for route in [login.magnify, login.rotate, login.smart_zoom, login.swipe] {
            assert_eq!(route, Refused, "the login window creates no CGEvent");
        }
        assert!(
            [
                desktop.magnify,
                desktop.rotate,
                desktop.smart_zoom,
                desktop.swipe
            ]
            .iter()
            .all(|route| *route != Native)
        );
    }

    #[test]
    fn unknown_message_types_are_counted_rather_than_fatal() {
        let Some(mut session) = session() else {
            return;
        };
        session
            .apply(&json!({"type": "something_else", "sequence": 1}).to_string())
            .expect("an unknown type must not end the session");
        assert_eq!(session.stats().unsupported, 1);
        assert_eq!(session.stats().applied, 0);
    }

    #[test]
    fn malformed_payloads_are_counted_rather_than_fatal() {
        let Some(mut session) = session() else {
            return;
        };
        session.apply("not json at all").expect("no panic");
        session
            .apply(&json!({"no_type": true}).to_string())
            .expect("no panic");
        // Right type, wrong shape.
        session
            .apply(&json!({"type": MOUSE_MOVE, "x": "left"}).to_string())
            .expect("no panic");
        assert_eq!(session.stats().malformed, 3);
    }

    #[test]
    fn out_of_order_input_is_rejected_rather_than_applied() {
        // A release applied before its press leaves a button stuck down on
        // someone's machine.
        let Some(mut session) = session() else {
            return;
        };
        let move_at = |sequence: u64| {
            json!({
                "type": MOUSE_MOVE,
                "x": 0.5, "y": 0.5,
                "server_x": 0, "server_y": 0,
                "sequence": sequence,
                "timestamp_ns": 0
            })
            .to_string()
        };
        session.apply(&move_at(10)).expect("first");
        session.apply(&move_at(5)).expect("stale");
        session.apply(&move_at(10)).expect("replay");
        assert_eq!(session.stats().applied, 1);
        assert_eq!(session.stats().out_of_order, 2);
    }

    #[test]
    fn invalid_committed_text_is_refused_to_the_client_and_never_typed() {
        // Validation runs before any event is created, so nothing reaches
        // the desktop this runs on.
        let Some(mut session) = session() else {
            return;
        };
        session
            .apply(&json!({"type": TEXT_COMMIT, "text": "a\rb", "sequence": 7}).to_string())
            .expect("an invalid commit must not end the session");
        let reply = session.take_reply().expect("the client is told");
        let result: TextCommitResultMsg = serde_json::from_str(&reply).expect("a result");
        assert_eq!(result.sequence, 7);
        assert_eq!(result.delivered_chars, 0);
        assert_eq!(result.refused_chars, 3);
        assert_eq!(result.reason, TextRefusalReason::InvalidText);
        assert_eq!(session.stats().text_chars, 0);
        assert_eq!(session.stats().text_refused, 3);
        assert_eq!(session.stats().applied, 0);
        assert!(session.take_reply().is_none(), "one reply per commit");
        session
            .apply(&json!({"type": TEXT_COMMIT, "text": 5}).to_string())
            .expect("no panic");
        assert_eq!(session.stats().malformed, 1);
    }

    #[test]
    fn every_refused_commit_drained_from_a_hold_gets_its_own_reply() {
        let Some(mut session) = session() else {
            return;
        };
        let commit = |sequence: u64| {
            json!({"type": TEXT_COMMIT, "text": "a\rb", "sequence": sequence}).to_string()
        };
        // As a lock-screen wake leaves it: two commits arrive while held.
        let due = std::time::Instant::now();
        session.held.hold(due, HeldInput::Message(commit(1)));
        session.apply(&commit(2)).expect("held");
        assert!(session.take_reply().is_none(), "nothing applied while held");
        session.apply_held(due).expect("drained");
        let sequences: Vec<u64> = std::iter::from_fn(|| session.take_reply())
            .map(|reply| {
                serde_json::from_str::<TextCommitResultMsg>(&reply)
                    .expect("a result")
                    .sequence
            })
            .collect();
        assert_eq!(sequences, [1, 2]);
    }

    #[test]
    fn committed_text_is_typed_including_surrogate_pairs() {
        // Types into whatever has focus on the desktop this runs on.
        if !crate::desktop_tests_allowed() {
            return;
        }
        let Some(mut session) = session() else {
            return;
        };
        let text = format!("æøå 😀 {}", "x".repeat(40));
        session
            .apply(&json!({"type": TEXT_COMMIT, "text": text, "sequence": 1}).to_string())
            .expect("text applies");
        assert!(session.take_reply().is_none());
        assert_eq!(session.stats().text_chars, 46);
        assert_eq!(session.stats().applied, 1);
    }

    #[test]
    fn a_reset_request_releases_everything() {
        let Some(mut session) = session() else {
            return;
        };
        session
            .apply(&json!({"type": KEY_RESET_MODIFIERS}).to_string())
            .expect("reset applies");
        assert_eq!(session.stats().applied, 1);
    }

    #[test]
    fn pointer_and_key_messages_are_accepted() {
        // Warps the pointer and scrolls the desktop this runs on.
        if !crate::desktop_tests_allowed() {
            return;
        }
        let Some(mut session) = session() else {
            return;
        };
        session
            .apply(
                &json!({
                    "type": MOUSE_MOVE, "x": 0.25, "y": 0.25,
                    "server_x": 0, "server_y": 0, "sequence": 1, "timestamp_ns": 0
                })
                .to_string(),
            )
            .expect("move");
        session
            .apply(
                &json!({
                    "type": MOUSE_SCROLL, "x": 0.25, "y": 0.25, "dx": 0.0, "dy": 3.0,
                    "server_x": 0, "server_y": 0, "sequence": 2, "timestamp_ns": 0
                })
                .to_string(),
            )
            .expect("scroll");
        assert_eq!(session.stats().applied, 2);
        assert_eq!(session.stats().malformed, 0);

        // Release anything the test may have left held.
        session.release_all().expect("release");
    }

    #[test]
    fn a_pen_sample_outside_its_physical_range_is_refused_not_injected() {
        // Pressure above one, or a tilt beyond ninety degrees, is not a
        // quantity a digitizer can produce. Injecting it would put an
        // impossible value in front of a drawing application; counting it as a
        // pen rejection rather than as malformed JSON keeps the two reports
        // distinguishable in a log.
        let Ok(mut session) = InputSession::new(DesktopBounds::new(0.0, 0.0, 100.0, 100.0)) else {
            // No event source on this machine; the mapping is covered by the
            // pen module's own tests.
            return;
        };
        let out_of_range = json!({
            "type": PEN_EVENT, "x": 0.5, "y": 0.5, "pressure": 4.0,
            "tilt_x_degrees": 0.0, "tilt_y_degrees": 0.0, "rotation_degrees": 0.0,
            "tool": "tip", "in_proximity": true, "touching": true, "buttons": 0,
            "server_x": 0, "server_y": 0, "sequence": 1, "timestamp_ns": 0
        })
        .to_string();
        session
            .apply(&out_of_range)
            .expect("refusal is not an error");
        assert_eq!(session.stats().pen_rejected, 1, "counted as a pen refusal");
        assert_eq!(session.stats().applied, 0, "and never injected");
        assert_eq!(session.stats().malformed, 0, "not confused with bad JSON");
        session.release_all().expect("release");
    }
}
