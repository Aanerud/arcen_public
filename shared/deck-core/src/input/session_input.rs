// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! One session's input: a Deck's [`DeckInputEvent`]s to the wire.
//!
//! [`SessionInput`] is what a platform shell hands each session window's
//! input adapter: [`SessionInput::sink`] gives one [`DeckInputSink`] per
//! window (per monitor), all sharing the session's sequence numbers, the
//! keyboard's timestamps and the region runtime. Keys, the host reset and
//! committed text are built as the macOS Deck builds them; pointer, wheel
//! and pen go through the shared [`DeckRegionRuntime`] (the region wire on
//! a negotiated multi-monitor session, its legacy adapter otherwise); the pen
//! takes the one pen path every Deck shares ([`super::pen_path`]).
//! Events the Deck keeps (the input method's composition, Deck shortcuts,
//! the end of a pointer lock) and the host-led cursor go to the shell's own
//! sink, never to the host.
//!
//! A multi-window session's pointer follows a held-button drag from window
//! to window ([`PointerDragCapture`]): a window reports its positions as
//! fractions of its own picture, outside `0.0..=1.0` while it holds a drag
//! that left it, and the shell publishes where each window is on the Deck's
//! desktop ([`SessionInput::set_picture_surface`]).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use arcen_input::deck_events::{DeckInputEvent, DeckInputSink, LedCursor};
use arcen_input::deck_pen::ImageRect;
use arcen_input::deck_wheel::{RegionScrollFraction, WheelScroll};
use arcen_input::keyboard::HostKeyEdge;
use arcen_input::{GestureSample, PenEvent, RegionInputWireMessage, ScrollPhase};
use arcen_media::{MonitorDesktopRect, RequestedMonitorTopology, SessionMonitorId};
use arcen_protocol::messages::{
    KeyEventMsg, KeyResetModifiersMsg, MouseMoveRelativeMsg, PointerMotionMode, ScrollUnitMsg,
    TextCommitMsg,
};

use super::pen_path::{PenOutlet, PenSend, PenSendMode, pen_wire};
use super::pointer_drag::{DragGeometry, DragRoute, PictureSurface, PointerDragCapture};
use super::region_runtime::{
    AppliedTopologyView, DeckRegionRuntime, DeckRegionRuntimeError, RegionViewport,
};
use crate::runtime::session::{SessionCommand, SessionCommandSender};

/// Why the session ended a pointer lock it could not serve: the region wire
/// has no relative motion (the macOS Deck's reason).
pub const RELATIVE_UNAVAILABLE: &str = "region_relative_input_unavailable";

/// A session's input path to the host; cheap to clone, shared by every
/// window of the session.
#[derive(Clone)]
pub struct SessionInput {
    commands: SessionCommandSender,
    local: Arc<dyn DeckInputSink + Send + Sync>,
    state: Arc<Mutex<State>>,
}

impl std::fmt::Debug for SessionInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionInput")
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts of one session's input"
)]
struct State {
    runtime: Option<DeckRegionRuntime>,
    /// The stream size of a single-monitor (legacy wire) runtime.
    legacy_size: Option<(u32, u32)>,
    region_input_confirmed: bool,
    /// The session's pen on its way to the wire.
    pen: PenOutlet,
    /// The window the pen was last in.
    pen_monitor: Option<SessionMonitorId>,
    /// What each gesture really does on the host.
    gestures: arcen_protocol::messages::GestureRoutesMsg,
    /// Pixel scroll needs an explicit native or emulated host route.
    pixel_scroll: arcen_protocol::messages::GestureRouteMsg,
    /// Five independently offered mouse buttons; unknown is not acceptance.
    mouse_buttons: arcen_protocol::messages::MouseButtonsMsg,
    sequence: u64,
    last_keyboard_ns: u64,
    /// The Deck's Caps Lock, stated on every key event (`None`: unknown).
    caps_lock: Option<bool>,
    /// The last legacy pointer position sent: normalized and host pixels.
    last_pointer: Option<(f64, f64, i32, i32)>,
    relative: bool,
    /// The held-button drag across the session's windows.
    drag: PointerDragCapture,
    /// Where each window shows its monitor on the Deck's desktop.
    surfaces: Vec<PictureSurface>,
    /// The host's applied layout, the drag's fallback geometry.
    host_layout: Vec<(SessionMonitorId, MonitorDesktopRect)>,
    scroll_fraction: RegionScrollFraction,
    scroll_monitor: Option<SessionMonitorId>,
    scroll_seen: bool,
}

/// What a pointer message does to the drag.
#[derive(Debug, Clone, Copy)]
enum PointerEdge {
    Motion,
    Button(u8, bool),
}

impl SessionInput {
    /// A session's input over its command sender; `local` receives what the
    /// Deck keeps (composition, Deck shortcuts, a pointer lock ending, the
    /// host-led cursor).
    #[must_use]
    pub fn new(
        commands: SessionCommandSender,
        local: Arc<dyn DeckInputSink + Send + Sync>,
    ) -> Self {
        Self {
            commands,
            local,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// A negotiated multi-monitor session's applied topology (the requested
    /// layout too, when the Deck asked for one); `region_input_confirmed` is
    /// the host's input-v4 (region wire) capability.
    ///
    /// # Errors
    ///
    /// The topology cannot form a region aggregate; input stays as it was.
    pub fn set_region_topology(
        &self,
        validated: &impl AppliedTopologyView,
        requested: Option<&RequestedMonitorTopology>,
        region_input_confirmed: bool,
    ) -> Result<(), DeckRegionRuntimeError> {
        let runtime = DeckRegionRuntime::from_validated_topology(validated, requested)?;
        self.release_pen();
        let mut state = self.lock();
        state.runtime = Some(runtime);
        state.legacy_size = None;
        state.region_input_confirmed = region_input_confirmed;
        state.host_layout = validated
            .applied_monitors()
            .into_iter()
            .map(|(monitor, _, rect)| (monitor, rect))
            .collect();
        state.surfaces.clear();
        state.drag.reset();
        state.scroll_fraction.clear();
        state.scroll_monitor = None;
        state.scroll_seen = false;
        Ok(())
    }

    /// A single-monitor session streaming `width`×`height` host pixels
    /// (the legacy wire).
    ///
    /// # Errors
    ///
    /// The size cannot form a region.
    pub fn set_legacy_frame(&self, width: u32, height: u32) -> Result<(), DeckRegionRuntimeError> {
        if self.lock().legacy_size != Some((width, height)) {
            self.release_pen();
        }
        let mut state = self.lock();
        if state.runtime.is_none() || state.legacy_size != Some((width, height)) {
            state.runtime = Some(DeckRegionRuntime::legacy_primary(width, height)?);
            state.legacy_size = Some((width, height));
            state.region_input_confirmed = false;
            state.host_layout.clear();
            state.surfaces.clear();
            state.drag.reset();
            state.scroll_fraction.clear();
            state.scroll_monitor = None;
            state.scroll_seen = false;
        }
        Ok(())
    }

    /// Where the session's pen goes ([`PenSendMode::for_session`]): typed
    /// samples where the host takes them (Tablet support), the Native
    /// tablet's channel, or the pointer.
    pub fn set_pen_mode(&self, mode: PenSendMode) {
        self.send_pen(|state| {
            let metadata = arcen_input::LowLatencyMetadata {
                sequence: 0,
                timestamp_ns: now_epoch_ns(),
                coalescable: false,
            };
            let (_, sends) = state.pen.set_mode(mode, metadata)?;
            Some((state.pen_monitor, sends))
        });
    }

    /// Releases a pen in range through the runtime about to be replaced,
    /// whose emitter holds what the pen pressed; the next sample enters anew.
    fn release_pen(&self) {
        self.send_pen(|state| {
            let metadata = arcen_input::LowLatencyMetadata {
                timestamp_ns: now_epoch_ns(),
                ..Default::default()
            };
            let (_, sends) = state.pen.release(metadata)?;
            Some((state.pen_monitor, sends))
        });
    }

    /// The host's layout of the pen's wire buttons (`PenButtonMap::host`),
    /// which the pointer fallback undoes.
    pub fn set_pen_host_buttons(&self, host: arcen_input::pen_buttons::HostPenButtons) {
        self.lock().pen.set_host_buttons(host);
    }

    /// The host's explicit gesture routes. Unknown/refused samples are not
    /// sent; an emulated shortcut is never described as native.
    pub fn set_gestures(&self, gestures: arcen_protocol::messages::GestureRoutesMsg) {
        self.lock().gestures = gestures;
    }

    /// The host's separately advertised Pixel scroll route.
    pub fn set_pixel_scroll_route(&self, route: arcen_protocol::messages::GestureRouteMsg) {
        self.lock().pixel_scroll = route;
    }

    /// Only explicitly accepted buttons may be pressed. A release of a
    /// button already held remains deliverable if the offer changes.
    pub fn set_mouse_buttons(&self, buttons: arcen_protocol::messages::MouseButtonsMsg) {
        self.lock().mouse_buttons = buttons;
    }

    /// Where the window showing `monitor` is on the Deck's desktop: its
    /// content area and its picture, in one space for every window
    /// (`None`: it cannot be placed now). A drag that leaves a window lands
    /// on the window under the cursor.
    pub fn set_picture_surface(
        &self,
        monitor: SessionMonitorId,
        placed: Option<(ImageRect, ImageRect)>,
    ) {
        let mut state = self.lock();
        state.surfaces.retain(|surface| surface.monitor != monitor);
        if let Some((window, picture)) = placed {
            state.surfaces.push(PictureSurface {
                monitor,
                window,
                picture,
            });
        }
    }

    /// The input sink of the window showing `monitor` (`None`: the primary,
    /// or the only, window).
    #[must_use]
    pub fn sink(&self, monitor: Option<SessionMonitorId>) -> Box<dyn DeckInputSink + Send> {
        Box::new(ViewportSink {
            input: self.clone(),
            monitor,
        })
    }

    /// One event from the window showing `monitor`.
    pub fn input(&self, monitor: Option<SessionMonitorId>, event: DeckInputEvent) {
        match event {
            DeckInputEvent::Keys(edges) => {
                self.keys(&edges);
            }
            DeckInputEvent::CapsLock(on) => self.lock().caps_lock = on,
            DeckInputEvent::Reset { reason } => {
                self.lock().scroll_fraction.clear();
                let reset = KeyResetModifiersMsg {
                    reason: reason.to_owned(),
                    ..KeyResetModifiersMsg::default()
                };
                self.send_value(serde_json::to_value(reset));
            }
            DeckInputEvent::Text(text) => {
                self.text(text);
            }
            DeckInputEvent::PointerMove { x, y } => {
                self.lock().relative = false;
                let Some((monitor, at)) = self.place(monitor, (x, y), PointerEdge::Motion) else {
                    return;
                };
                self.pointer(
                    monitor,
                    at,
                    PointerMotionMode::Absolute,
                    |runtime, viewport, at, sequence, now| {
                        runtime.pointer_motion(viewport, at, sequence, now)
                    },
                );
            }
            DeckInputEvent::Button {
                button,
                pressed,
                x,
                y,
            } => self.button(monitor, button, pressed, (x, y)),
            DeckInputEvent::Scroll { scroll, x, y } => self.scroll(monitor, scroll, (x, y)),
            DeckInputEvent::PointerRelative { dx, dy } => self.relative(dx, dy),
            DeckInputEvent::Pen(event) => self.pen(monitor, event),
            DeckInputEvent::Gesture(sample) => self.gesture(sample),
            DeckInputEvent::PointerLockReleased { .. } => {
                self.lock().relative = false;
                self.local.input(event);
            }
            DeckInputEvent::Preedit(_)
            | DeckInputEvent::Shortcut(_)
            | DeckInputEvent::DismissModal => self.local.input(event),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether every edge was handed to the session.
    fn keys(&self, edges: &[HostKeyEdge]) -> bool {
        let mut all_sent = true;
        for edge in edges {
            let message = {
                let mut state = self.lock();
                let (server_x, server_y) = state
                    .last_pointer
                    .map_or((-1, -1), |(_, _, server_x, server_y)| (server_x, server_y));
                state.sequence = state.sequence.saturating_add(1);
                state.last_keyboard_ns =
                    now_epoch_ns().max(state.last_keyboard_ns.saturating_add(1));
                KeyEventMsg {
                    scan_code: edge.qt_key,
                    pressed: edge.pressed,
                    modifiers: edge.modifiers,
                    caps_lock_on: state.caps_lock,
                    num_lock_on: None,
                    scroll_lock_on: None,
                    server_x,
                    server_y,
                    sequence: state.sequence,
                    timestamp_ns: state.last_keyboard_ns,
                    coalescable: false,
                    ..KeyEventMsg::default()
                }
            };
            all_sent &= self.send_value(serde_json::to_value(message));
        }
        all_sent
    }

    /// Sends committed text; the sequence it carries when it was sent, for
    /// matching the host's report on it.
    fn text(&self, text: String) -> Option<u64> {
        let sequence = {
            let mut state = self.lock();
            state.sequence = state.sequence.saturating_add(1);
            state.sequence
        };
        let message = TextCommitMsg::new(text, sequence);
        if message.validate().is_err() {
            tracing::debug!(
                target: crate::log_target::INPUT,
                sequence,
                "committed text not sendable; dropped"
            );
            return None;
        }
        self.send_value(serde_json::to_value(message))
            .then_some(sequence)
    }

    /// One unit of an explicit Paste as Keystrokes
    /// ([`arcen_input::text::PasteUnit`]), in the order the paste produced
    /// it: text goes as a commit (its sequence is returned, for
    /// [`crate::paste_keys::PasteKeys::sent_commit`]); a key goes as a press
    /// and its release with no modifier. A unit the session did not take is
    /// [`PasteDelivery::Rejected`], never counted as typed. Only the unit's
    /// size is logged, never what it says.
    #[must_use]
    pub fn paste_unit(&self, unit: arcen_input::text::PasteUnit) -> PasteDelivery {
        match unit {
            arcen_input::text::PasteUnit::Text(text) => self
                .text(text)
                .map_or(PasteDelivery::Rejected, PasteDelivery::Commit),
            arcen_input::text::PasteUnit::Key(key) => {
                let qt_key = key.qt_key();
                let edge = |pressed| HostKeyEdge {
                    qt_key,
                    pressed,
                    modifiers: 0,
                };
                if self.keys(&[edge(true), edge(false)]) {
                    PasteDelivery::Tapped
                } else {
                    PasteDelivery::Rejected
                }
            }
        }
    }

    fn button(&self, monitor: Option<SessionMonitorId>, button: u8, pressed: bool, at: (f64, f64)) {
        let accepted_or_held = {
            let state = self.lock();
            state.mouse_buttons.accepts(button)
                || (!pressed
                    && state.runtime.as_ref().is_some_and(|runtime| {
                        runtime
                            .input_state()
                            .held_buttons()
                            .any(|held| held == button)
                    }))
        };
        if !accepted_or_held {
            return;
        }
        if self.lock().relative {
            // Locked: the button goes where the host pointer already is.
            let messages = {
                let mut state = self.lock();
                let State {
                    runtime, sequence, ..
                } = &mut *state;
                let Some(runtime) = runtime.as_mut() else {
                    return;
                };
                runtime.pointer_button_at_latest(button, pressed, sequence, now_epoch_ns())
            };
            match messages {
                Ok(message) => {
                    self.send_region(message.as_slice(), PointerMotionMode::Relative);
                }
                Err(error) => warn_rejected(&error, "button"),
            }
            return;
        }
        let Some((monitor, at)) = self.place(monitor, at, PointerEdge::Button(button, pressed))
        else {
            return;
        };
        self.pointer(
            monitor,
            at,
            PointerMotionMode::Absolute,
            |runtime, viewport, at, sequence, now| {
                runtime.pointer_button(viewport, at, button, pressed, sequence, now)
            },
        );
    }

    /// Which window's monitor a pointer message at `at` (a fraction of the
    /// picture of the window showing `monitor`) goes to, and where on it:
    /// the drag's rule in a multi-window session, the window's own picture
    /// otherwise. `None`: nowhere (another window holds the drag).
    fn place(
        &self,
        monitor: Option<SessionMonitorId>,
        at: (f64, f64),
        edge: PointerEdge,
    ) -> Option<(Option<SessionMonitorId>, (f64, f64))> {
        let Some(source) = monitor else {
            return (at.0.is_finite() && at.1.is_finite())
                .then(|| (None, (at.0.clamp(0.0, 1.0), at.1.clamp(0.0, 1.0))));
        };
        let mut state = self.lock();
        let State {
            drag,
            surfaces,
            host_layout,
            ..
        } = &mut *state;
        let geometry = DragGeometry {
            surfaces,
            host: host_layout,
        };
        let route = match edge {
            PointerEdge::Motion => drag.motion(&geometry, source, at),
            PointerEdge::Button(button, pressed) => {
                drag.button(&geometry, source, at, button, pressed)
            }
        };
        match route {
            DragRoute::To { monitor, fraction } => Some((Some(monitor), fraction)),
            DragRoute::Ignore => None,
        }
    }

    fn scroll(&self, monitor: Option<SessionMonitorId>, scroll: WheelScroll, at: (f64, f64)) {
        if scroll.unit == ScrollUnitMsg::Pixel && !self.lock().pixel_scroll.accepted() {
            return;
        }
        if !scroll.dx.is_finite() || !scroll.dy.is_finite() {
            return;
        }
        // While locked the host scrolls where its pointer is (the macOS rule).
        let mode = if self.lock().relative {
            PointerMotionMode::Relative
        } else {
            PointerMotionMode::Absolute
        };
        let Some((monitor, at)) = self.place(monitor, at, PointerEdge::Motion) else {
            return;
        };
        match scroll.unit {
            ScrollUnitMsg::Line => {
                let (Some(dx), Some(dy)) = (whole_ticks(scroll.dx), whole_ticks(scroll.dy)) else {
                    return;
                };
                self.lock().scroll_fraction.clear();
                self.pointer(monitor, at, mode, |runtime, viewport, at, sequence, now| {
                    runtime.pointer_scroll(viewport, at, dx, dy, sequence, now)
                });
            }
            ScrollUnitMsg::Wheel | ScrollUnitMsg::Pixel => {
                let delta = {
                    let mut state = self.lock();
                    let mut fraction = if !state.scroll_seen || state.scroll_monitor != monitor {
                        RegionScrollFraction::new()
                    } else {
                        state.scroll_fraction
                    };
                    let delta = fraction.encode(scroll);
                    if delta.is_some() {
                        state.scroll_fraction = fraction;
                        state.scroll_monitor = monitor;
                        state.scroll_seen = true;
                    }
                    delta
                };
                let Some((dx, dy)) = delta else {
                    return;
                };
                if dx == 0
                    && dy == 0
                    && matches!(scroll.phase, ScrollPhase::None | ScrollPhase::Changed)
                {
                    return;
                }
                let phase = scroll.phase;
                let unit = scroll.unit.into();
                self.pointer(monitor, at, mode, |runtime, viewport, at, sequence, now| {
                    runtime.pointer_scroll_units_with_details(
                        viewport, at, dx, dy, unit, phase, sequence, now,
                    )
                });
            }
        }
    }

    fn gesture(&self, sample: GestureSample) {
        let value = {
            let mut state = self.lock();
            if !sample.route(state.gestures).accepted() {
                return;
            }
            state.sequence = state.sequence.saturating_add(1);
            sample.wire(state.sequence, now_epoch_ns()).to_value()
        };
        self.send_value(value);
    }

    fn relative(&self, dx: i32, dy: i32) {
        let region = {
            let mut state = self.lock();
            state.relative = true;
            // A locked pointer has no window to follow.
            state.drag.reset();
            // A pen holding the pointer keeps it from the mouse's motion too.
            if state
                .runtime
                .as_ref()
                .is_some_and(DeckRegionRuntime::pen_holds_pointer)
            {
                return;
            }
            state
                .runtime
                .as_ref()
                .is_some_and(DeckRegionRuntime::uses_region_wire)
        };
        if region {
            self.local.input(DeckInputEvent::PointerLockReleased {
                reason: RELATIVE_UNAVAILABLE,
            });
            return;
        }
        if dx == 0 && dy == 0 {
            return;
        }
        let sequence = {
            let mut state = self.lock();
            state.sequence = state.sequence.saturating_add(1);
            state.sequence
        };
        let message = MouseMoveRelativeMsg {
            dx,
            dy,
            sequence,
            timestamp_ns: now_epoch_ns(),
            ..MouseMoveRelativeMsg::default()
        };
        self.send_value(serde_json::to_value(message));
    }

    /// One pen event from the window showing `monitor`, through the shared
    /// pen path (the same as the macOS Deck's).
    fn pen(&self, monitor: Option<SessionMonitorId>, event: PenEvent) {
        self.send_pen(|state| {
            state.pen_monitor = monitor;
            Some((monitor, state.pen.plan(event).1))
        });
    }

    /// What the shared pen path decides (`plan`, under the same lock, so
    /// sends keep the order they were planned in), onto the session.
    fn send_pen(
        &self,
        plan: impl FnOnce(&mut State) -> Option<(Option<SessionMonitorId>, Vec<PenSend>)>,
    ) {
        let mut native = Vec::new();
        let values = {
            let mut state = self.lock();
            let Some((monitor, sends)) = plan(&mut state) else {
                return;
            };
            let State {
                runtime,
                sequence,
                region_input_confirmed,
                last_pointer,
                ..
            } = &mut *state;
            let mut values = Vec::new();
            for send in sends {
                if let PenSend::NativeTablet(event) = send {
                    native.push(event);
                    continue;
                }
                let Some(runtime) = runtime.as_mut() else {
                    break;
                };
                let Some(viewport) = viewport(runtime, monitor) else {
                    break;
                };
                match pen_wire(runtime, viewport, &send, sequence, *region_input_confirmed) {
                    Ok(wires) => {
                        for wire in wires {
                            if wire.pointer_position.is_some() {
                                *last_pointer = wire.pointer_position;
                            }
                            values.push(wire.value);
                        }
                    }
                    Err(error) => tracing::warn!(
                        target: crate::log_target::INPUT,
                        %error,
                        "pen input was rejected",
                    ),
                }
            }
            values
        };
        for value in values {
            self.send_value(Ok(value));
        }
        for event in native {
            if self
                .commands
                .send(SessionCommand::HardUsbPen(event))
                .is_err()
            {
                tracing::debug!(
                    target: crate::log_target::INPUT,
                    "pen after the session ended; dropped"
                );
            }
        }
    }

    /// A pointer message at `at` in the window showing `monitor`.
    fn pointer(
        &self,
        monitor: Option<SessionMonitorId>,
        at: (f64, f64),
        mode: PointerMotionMode,
        emit: impl FnOnce(
            &mut DeckRegionRuntime,
            RegionViewport,
            (f64, f64),
            &mut u64,
            u64,
        ) -> Result<Vec<RegionInputWireMessage>, DeckRegionRuntimeError>,
    ) {
        let messages = {
            let mut state = self.lock();
            let State {
                runtime, sequence, ..
            } = &mut *state;
            let Some(runtime) = runtime.as_mut() else {
                return;
            };
            let Some(viewport) = viewport(runtime, monitor) else {
                return;
            };
            emit(runtime, viewport, at, sequence, now_epoch_ns())
        };
        match messages {
            Ok(messages) => self.send_region(&messages, mode),
            Err(error) => warn_rejected(&error, "pointer"),
        }
    }

    /// The macOS Deck's rule: the region wire only when the host confirmed
    /// it, the legacy adapter for a single-monitor session.
    fn send_region(&self, messages: &[RegionInputWireMessage], mode: PointerMotionMode) {
        let values: Vec<serde_json::Value> = {
            let mut state = self.lock();
            let Some(runtime) = state.runtime.as_ref() else {
                return;
            };
            if runtime.uses_region_wire() {
                if !state.region_input_confirmed {
                    tracing::error!(
                        target: crate::log_target::INPUT,
                        "region input send blocked because region-input capability was not negotiated",
                    );
                    return;
                }
                messages
                    .iter()
                    .filter_map(|message| message.to_json_value().ok())
                    .collect()
            } else {
                let mut values = Vec::with_capacity(messages.len());
                let mut last_pointer = None;
                for message in messages {
                    match runtime.adapt_legacy(message, mode) {
                        Ok(Some(adapted)) => {
                            last_pointer = adapted.pointer_position.or(last_pointer);
                            values.push(adapted.value);
                        }
                        Ok(None) => {}
                        Err(error) => warn_rejected(&error, "legacy adapter"),
                    }
                }
                if last_pointer.is_some() {
                    state.last_pointer = last_pointer;
                }
                values
            }
        };
        for value in values {
            self.send_value(Ok(value));
        }
    }

    /// Whether the record was handed to the session.
    fn send_value(&self, value: Result<serde_json::Value, serde_json::Error>) -> bool {
        let Ok(value) = value else {
            return false;
        };
        if self.commands.send(SessionCommand::Json(value)).is_err() {
            tracing::debug!(
                target: crate::log_target::INPUT,
                "input after the session ended; dropped"
            );
            return false;
        }
        true
    }
}

/// What became of one unit of a paste ([`SessionInput::paste_unit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteDelivery {
    /// Text was sent as the commit with this sequence.
    Commit(u64),
    /// A key press and release were sent.
    Tapped,
    /// The session did not take it.
    Rejected,
}

/// The input sink of one session window.
struct ViewportSink {
    input: SessionInput,
    monitor: Option<SessionMonitorId>,
}

impl DeckInputSink for ViewportSink {
    fn input(&self, event: DeckInputEvent) {
        self.input.input(self.monitor, event);
    }

    fn led_cursor(&self, led: Option<LedCursor>) {
        self.input.local.led_cursor(led);
    }
}

fn viewport(
    runtime: &DeckRegionRuntime,
    monitor: Option<SessionMonitorId>,
) -> Option<RegionViewport> {
    match monitor {
        Some(monitor) => runtime.viewport_for_monitor(monitor),
        None => Some(runtime.primary_viewport()),
    }
}

fn whole_ticks(value: f64) -> Option<i32> {
    let rounded = value.round();
    if !rounded.is_finite() || rounded.abs() > f64::from(i32::MAX) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, reason = "range-checked above")]
    Some(rounded as i32)
}

fn warn_rejected(error: &DeckRegionRuntimeError, what: &str) {
    tracing::warn!(
        target: crate::log_target::INPUT,
        %error,
        what,
        "session input was rejected",
    );
}

fn now_epoch_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_nanos()).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use arcen_input::deck_wheel::{WheelAccumulator, WheelAxis, region_scroll_to_single};
    use arcen_input::host_scroll::{HostScroll, HostScrollTranslator};
    use arcen_input::keyboard::DeckShortcut;
    use arcen_input::{LowLatencyMetadata, PenTool};
    use arcen_media::video::EncoderBackend;
    use arcen_media::{
        BitrateBudgetKbps, DesktopRect, MediaStreamEpoch, MonitorDesktopRect, RegionMediaPlan,
        RegionMediaRoster, ResolvedAppliedMonitor, TopologyGeneration, ValidatedAppliedTopology,
        VideoConfiguration,
    };
    use arcen_protocol::messages::{
        GestureRouteMsg, MouseScrollMsg, MultiMonitorCarrierMsg, RegionPointerScrollMsg,
        ScrollPhaseMsg,
    };
    use serde_json::Value;
    use tokio::sync::mpsc;

    #[derive(serde::Deserialize)]
    struct ReadinessFixture {
        cases: Vec<ReadinessRoute>,
    }

    #[derive(serde::Deserialize)]
    struct ReadinessRoute {
        deck: String,
        pier: String,
        scroll: Option<ReadinessScroll>,
    }

    #[derive(serde::Deserialize)]
    struct ReadinessScroll {
        display: String,
        device: String,
        samples: Vec<i32>,
        scale: Option<f64>,
        precise: bool,
        pixel_route: Option<String>,
        unit: String,
        phase: String,
        wire: [f64; 2],
        host_kind: String,
        host: [i64; 2],
    }

    fn fixture_scroll(case: &ReadinessScroll, pixel_route: GestureRouteMsg) -> WheelScroll {
        if case.device.starts_with("mac_") {
            use crate::input::window_scroll::{WindowScroll, WindowWheelEvent, WindowWheelUnit};
            let unit = match case.device.as_str() {
                "mac_line" => WindowWheelUnit::Line,
                "mac_point" => WindowWheelUnit::Point,
                other => panic!("unexpected Mac source: {other}"),
            };
            let scroll = WindowScroll::for_host(case.precise, pixel_route)
                .scroll(
                    WindowWheelEvent {
                        unit,
                        content_x: f64::from(case.samples[0]),
                        content_y: f64::from(case.samples[1]),
                        phase: ScrollPhase::Began,
                    },
                    case.scale.unwrap_or(1.0),
                )
                .expect("one Mac scroll");
            let unit = ScrollUnitMsg::from(scroll.unit);
            WheelScroll {
                dx: region_scroll_to_single(scroll.dx, unit),
                dy: region_scroll_to_single(scroll.dy, unit),
                unit,
                phase: scroll.phase,
            }
        } else {
            let axis = match case.device.as_str() {
                "windows_wheel_x" => WheelAxis::Horizontal,
                "windows_wheel_y" => WheelAxis::Vertical,
                other => panic!("unexpected Windows source: {other}"),
            };
            let mut wheel = WheelAccumulator::new(case.precise);
            let emitted: Vec<_> = case
                .samples
                .iter()
                .filter_map(|delta| wheel.wheel(axis, *delta))
                .collect();
            assert_eq!(emitted.len(), 1, "partial wheel travel must be conserved");
            emitted[0]
        }
    }

    fn fixture_setup(
        case: &ReadinessRoute,
        scroll: &ReadinessScroll,
    ) -> (GestureRouteMsg, WheelScroll, ScrollUnitMsg, ScrollPhaseMsg) {
        let mac_source = match case.deck.as_str() {
            "macos" => true,
            "windows" => false,
            other => panic!("unexpected Deck: {other}"),
        };
        assert_eq!(scroll.device.starts_with("mac_"), mac_source);
        let pixel_route = match scroll.pixel_route.as_deref() {
            None => GestureRouteMsg::Unknown,
            Some("native") => GestureRouteMsg::Native,
            Some("emulated") => GestureRouteMsg::Emulated,
            other => panic!("unexpected host Pixel route: {other:?}"),
        };
        let generated = fixture_scroll(scroll, pixel_route);
        let expected_unit = match scroll.unit.as_str() {
            "line" => ScrollUnitMsg::Line,
            "wheel" => ScrollUnitMsg::Wheel,
            "pixel" => ScrollUnitMsg::Pixel,
            other => panic!("unexpected scroll unit: {other}"),
        };
        let expected_phase = match scroll.phase.as_str() {
            "none" => ScrollPhaseMsg::None,
            "began" => ScrollPhaseMsg::Began,
            other => panic!("unexpected scroll phase: {other}"),
        };
        assert_eq!(
            generated.unit, expected_unit,
            "{} → {}",
            case.deck, case.pier
        );
        assert_eq!(generated.phase, expected_phase.into());
        (pixel_route, generated, expected_unit, expected_phase)
    }

    #[test]
    #[expect(
        clippy::float_cmp,
        reason = "The fixture requires exact scroll values, with signed zeros equivalent"
    )]
    fn admitted_deck_input_converts_independent_scroll_oracles_for_each_pier_pair() {
        // Fixture capabilities are synthetic; native capture/injection needs platform runs.
        let fixture: ReadinessFixture = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/runtime/session_readiness.json"
        ))
        .expect("valid conformance fixture");
        let mut pairs = std::collections::BTreeSet::new();
        for case in fixture.cases {
            let Some(scroll) = &case.scroll else {
                continue;
            };
            let pier = case.pier.split('_').next().unwrap();
            pairs.insert((pier.to_owned(), case.deck.clone()));
            let (pixel_route, generated, expected_unit, expected_phase) =
                fixture_setup(&case, scroll);
            let (input, mut receiver, _) = session();
            input.set_pixel_scroll_route(pixel_route);
            let regional = scroll.display == "region";
            if regional {
                input
                    .set_region_topology(&two_monitors(), None, false)
                    .unwrap();
            } else {
                assert_eq!(scroll.display, "legacy");
                input.set_legacy_frame(1920, 1080).unwrap();
            }
            let sink = input.sink(regional.then(|| SessionMonitorId::new(2).unwrap()));
            let event = DeckInputEvent::Scroll {
                scroll: generated,
                x: 0.5,
                y: 0.5,
            };
            if regional {
                sink.input(event.clone());
                assert!(sent(&mut receiver).is_empty(), "unadmitted display");
                input
                    .set_region_topology(&two_monitors(), None, true)
                    .unwrap();
            }
            sink.input(event);
            let sent = sent(&mut receiver);
            let name = if regional {
                "region_pointer_scroll"
            } else {
                "mouse_scroll"
            };
            let matching: Vec<_> = sent.iter().filter(|value| kind(value) == name).collect();
            assert_eq!(matching.len(), 1, "{} → {}: {sent:?}", case.deck, case.pier);
            let mut host = HostScrollTranslator::new();
            let (wire, applied) = if regional {
                let wire: RegionPointerScrollMsg =
                    serde_json::from_value(matching[0].clone()).unwrap();
                assert_eq!(wire.position.region_id, 2);
                assert_eq!(wire.unit, expected_unit);
                assert_eq!(wire.phase, expected_phase);
                let applied = host
                    .region(
                        wire.unit.into(),
                        wire.phase.into(),
                        wire.delta_x,
                        wire.delta_y,
                        pixel_route,
                    )
                    .unwrap();
                (
                    [
                        f64::from(i32::try_from(wire.delta_x).unwrap()),
                        f64::from(i32::try_from(wire.delta_y).unwrap()),
                    ],
                    applied,
                )
            } else {
                let wire: MouseScrollMsg = serde_json::from_value(matching[0].clone()).unwrap();
                assert_eq!(wire.unit, expected_unit);
                assert_eq!(wire.phase, expected_phase);
                let applied = host.single(&wire, pixel_route).unwrap();
                ([wire.dx, wire.dy], applied)
            };
            assert_eq!(wire, scroll.wire, "{} → {}", case.deck, case.pier);
            let expected_host = match scroll.host_kind.as_str() {
                "wheel" => HostScroll::Wheel {
                    horizontal: scroll.host[0],
                    vertical: scroll.host[1],
                    source: expected_unit.into(),
                    phase: expected_phase.into(),
                },
                "native_pixels" => HostScroll::NativePixels {
                    horizontal: scroll.host[0],
                    vertical: scroll.host[1],
                    phase: expected_phase.into(),
                },
                other => panic!("unexpected host conversion: {other}"),
            };
            assert_eq!(applied, expected_host, "{} → {}", case.deck, case.pier);
        }
        assert_eq!(pairs.len(), 6, "all three Piers × both Decks");
    }

    #[derive(Default)]
    struct Local(Mutex<Vec<DeckInputEvent>>);

    impl DeckInputSink for Local {
        fn input(&self, event: DeckInputEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn session() -> (
        SessionInput,
        mpsc::UnboundedReceiver<SessionCommand>,
        Arc<Local>,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let local = Arc::new(Local::default());
        let input = SessionInput::new(SessionCommandSender::for_test(sender), local.clone());
        input.set_pixel_scroll_route(arcen_protocol::messages::GestureRouteMsg::Native);
        input.set_mouse_buttons(arcen_protocol::messages::MouseButtonsMsg {
            left: arcen_protocol::messages::InputCapabilityAvailability::Available,
            middle: arcen_protocol::messages::InputCapabilityAvailability::Available,
            right: arcen_protocol::messages::InputCapabilityAvailability::Available,
            back: arcen_protocol::messages::InputCapabilityAvailability::Available,
            forward: arcen_protocol::messages::InputCapabilityAvailability::Available,
        });
        (input, receiver, local)
    }

    #[test]
    fn pixel_route_and_side_button_offer_gate_input_but_not_held_releases() {
        use arcen_protocol::messages::{
            GestureRouteMsg, InputCapabilityAvailability, MouseButtonsMsg,
        };
        let (input, mut receiver, _) = session();
        input.set_legacy_frame(1920, 1080).unwrap();
        input.set_pixel_scroll_route(GestureRouteMsg::Unknown);
        input.input(
            None,
            DeckInputEvent::Scroll {
                scroll: WheelScroll {
                    dx: 0.0,
                    dy: 2.0,
                    unit: ScrollUnitMsg::Pixel,
                    phase: ScrollPhase::Began,
                },
                x: 0.5,
                y: 0.5,
            },
        );
        assert!(sent(&mut receiver).is_empty());
        input.set_pixel_scroll_route(GestureRouteMsg::Emulated);
        input.input(
            None,
            DeckInputEvent::Scroll {
                scroll: WheelScroll {
                    dx: 0.0,
                    dy: 2.0,
                    unit: ScrollUnitMsg::Pixel,
                    phase: ScrollPhase::Began,
                },
                x: 0.5,
                y: 0.5,
            },
        );
        assert_eq!(
            sent(&mut receiver)
                .iter()
                .filter(|value| kind(value) == "mouse_scroll")
                .count(),
            1
        );
        let button = |button, pressed| DeckInputEvent::Button {
            button,
            pressed,
            x: 0.5,
            y: 0.5,
        };
        input.input(None, button(4, true));
        assert!(sent(&mut receiver).iter().any(|value| {
            kind(value) == "mouse_button" && value["button"] == 4 && value["pressed"] == true
        }));
        input.set_mouse_buttons(MouseButtonsMsg {
            left: InputCapabilityAvailability::Available,
            ..Default::default()
        });
        input.input(None, button(4, false));
        input.input(None, button(5, true));
        let released = sent(&mut receiver);
        assert!(released.iter().any(|value| {
            kind(value) == "mouse_button" && value["button"] == 4 && value["pressed"] == false
        }));
        assert!(!released.iter().any(|value| value["button"] == 5));
    }

    fn sent(receiver: &mut mpsc::UnboundedReceiver<SessionCommand>) -> Vec<Value> {
        let mut values = Vec::new();
        while let Ok(command) = receiver.try_recv() {
            if let SessionCommand::Json(value) = command {
                values.push(value);
            }
        }
        values
    }

    fn kind(value: &Value) -> &str {
        value["type"].as_str().unwrap_or_default()
    }

    fn plan(monitor: u16, width: u32, height: u32) -> RegionMediaPlan {
        RegionMediaPlan::new(
            SessionMonitorId::new(monitor).unwrap(),
            MediaStreamEpoch::new(u64::from(monitor) + 40).unwrap(),
            EncoderBackend::OpenH264,
            VideoConfiguration::legacy_h264(),
            width,
            height,
            60,
            BitrateBudgetKbps::nominal_for_geometry(width, height, 60),
        )
        .unwrap()
    }

    /// Two 1920×1080 monitors side by side.
    fn two_monitors() -> ValidatedAppliedTopology<u32> {
        let monitor = |id: u16, x: i64| ResolvedAppliedMonitor {
            session_monitor_id: SessionMonitorId::new(id).unwrap(),
            native_display_id: u32::from(id) + 10,
            rect: MonitorDesktopRect {
                x,
                y: 0,
                width_px: 1920,
                height_px: 1080,
            },
        };
        ValidatedAppliedTopology {
            generation: TopologyGeneration::new(3).unwrap(),
            carrier: MultiMonitorCarrierMsg::MuxedReliableStream,
            monitors: vec![monitor(1, 0), monitor(2, 1920)],
            media_roster: Box::new(
                RegionMediaRoster::new(vec![plan(1, 1920, 1080), plan(2, 1920, 1080)]).unwrap(),
            ),
            desktop: DesktopRect {
                x: 0,
                y: 0,
                width_px: 3840,
                height_px: 1080,
            },
        }
    }

    fn edge(qt_key: u32, pressed: bool) -> HostKeyEdge {
        HostKeyEdge {
            qt_key,
            pressed,
            modifiers: 0,
        }
    }

    #[test]
    fn a_pasted_unit_is_a_commit_with_its_sequence_or_a_key_tap() {
        use arcen_input::text::{PasteKey, PasteUnit};
        let (input, mut receiver, _local) = session();
        let first = input.paste_unit(PasteUnit::Text("ab".to_owned()));
        let tap = input.paste_unit(PasteUnit::Key(PasteKey::Return));
        let second = input.paste_unit(PasteUnit::Text("c".to_owned()));
        let values = sent(&mut receiver);
        assert_eq!(
            values.iter().map(kind).collect::<Vec<_>>(),
            ["text_commit", "key_event", "key_event", "text_commit"]
        );
        assert_eq!(
            tap,
            PasteDelivery::Tapped,
            "a key tap has no commit to report on"
        );
        assert_eq!(values[1]["pressed"], true);
        assert_eq!(values[2]["pressed"], false);
        assert_eq!(values[1]["scan_code"], values[2]["scan_code"]);
        // The sequences the host answers on are the ones the commits carry.
        let sequence = |delivery| match delivery {
            PasteDelivery::Commit(sequence) => Some(sequence),
            _ => None,
        };
        assert_eq!(sequence(first), values[0]["sequence"].as_u64());
        assert_eq!(sequence(second), values[3]["sequence"].as_u64());
        assert!(second != first);
        // Nothing is reported as sent once the session has ended: neither
        // text nor a key tap counts as typed.
        drop(receiver);
        assert_eq!(
            input.paste_unit(PasteUnit::Text("d".to_owned())),
            PasteDelivery::Rejected
        );
        assert_eq!(
            input.paste_unit(PasteUnit::Key(PasteKey::Return)),
            PasteDelivery::Rejected
        );
    }

    #[test]
    fn a_single_monitor_session_speaks_the_legacy_wire_in_order() {
        let (input, mut receiver, local) = session();
        input.set_legacy_frame(1920, 1080).unwrap();
        let sink = input.sink(None);
        sink.input(DeckInputEvent::PointerMove { x: 0.5, y: 0.5 });
        sink.input(DeckInputEvent::Keys(vec![
            edge(0x41, true),
            edge(0x41, false),
        ]));
        sink.input(DeckInputEvent::Reset {
            reason: "focus_out",
        });
        sink.input(DeckInputEvent::Text("é".to_owned()));
        sink.input(DeckInputEvent::Button {
            button: 1,
            pressed: true,
            x: 0.5,
            y: 0.5,
        });
        sink.input(DeckInputEvent::Scroll {
            scroll: WheelScroll {
                dx: 0.0,
                dy: 1.0,
                unit: ScrollUnitMsg::Line,
                phase: ScrollPhase::None,
            },
            x: 0.5,
            y: 0.5,
        });
        let values = sent(&mut receiver);
        let kinds: Vec<&str> = values.iter().map(kind).collect();
        assert_eq!(
            kinds,
            [
                "mouse_move",
                "key_event",
                "key_event",
                "key_reset_modifiers",
                "text_commit",
                "mouse_button",
                "mouse_scroll"
            ]
        );
        // Keys carry where the pointer is, as the macOS Deck's do.
        assert_eq!(values[1]["server_x"], values[0]["server_x"]);
        assert_eq!(values[1]["scan_code"], 0x41);
        assert_eq!(values[3]["reason"], "focus_out");
        assert_eq!(values[4]["text"], "é");
        assert!(values[6]["dy"].as_f64().unwrap() > 0.0, "{}", values[6]);
        let sequences: Vec<u64> = values
            .iter()
            .filter_map(|value| value["sequence"].as_u64())
            .collect();
        assert!(
            sequences.windows(2).all(|pair| pair[0] < pair[1]),
            "{sequences:?}"
        );
        assert!(values[1]["timestamp_ns"].as_u64() < values[2]["timestamp_ns"].as_u64());
        assert!(local.0.lock().unwrap().is_empty());
    }

    #[test]
    fn key_events_state_the_decks_caps_lock_once_it_is_known() {
        let (input, mut receiver, _local) = session();
        input.set_legacy_frame(1920, 1080).unwrap();
        let sink = input.sink(None);
        sink.input(DeckInputEvent::Keys(vec![edge(0x41, true)]));
        sink.input(DeckInputEvent::CapsLock(Some(true)));
        sink.input(DeckInputEvent::Keys(vec![
            edge(0x41, false),
            edge(0x42, true),
        ]));
        sink.input(DeckInputEvent::CapsLock(Some(false)));
        sink.input(DeckInputEvent::Keys(vec![edge(0x42, false)]));
        let values = sent(&mut receiver);
        let caps: Vec<Option<bool>> = values
            .iter()
            .map(|value| {
                value
                    .get("caps_lock_on")
                    .and_then(serde_json::Value::as_bool)
            })
            .collect();
        // Unknown is omitted, never sent as off.
        assert_eq!(caps, [None, Some(true), Some(true), Some(false)]);
    }

    #[test]
    fn what_the_deck_keeps_never_reaches_the_host() {
        let (input, mut receiver, local) = session();
        input.set_legacy_frame(1920, 1080).unwrap();
        let sink = input.sink(None);
        sink.input(DeckInputEvent::Preedit(Some("にほ".to_owned())));
        sink.input(DeckInputEvent::Shortcut(DeckShortcut::Disconnect));
        sink.input(DeckInputEvent::PointerLockReleased { reason: "panic_f9" });
        assert!(sent(&mut receiver).is_empty());
        assert_eq!(local.0.lock().unwrap().len(), 3);
    }

    #[test]
    fn each_window_points_into_its_own_monitor_once_the_host_confirms_regions() {
        let (input, mut receiver, _) = session();
        input
            .set_region_topology(&two_monitors(), None, false)
            .unwrap();
        let second = input.sink(Some(SessionMonitorId::new(2).unwrap()));
        second.input(DeckInputEvent::PointerMove { x: 0.5, y: 0.5 });
        assert!(
            sent(&mut receiver).is_empty(),
            "region input before its capability was confirmed"
        );

        input
            .set_region_topology(&two_monitors(), None, true)
            .unwrap();
        second.input(DeckInputEvent::PointerMove { x: 0.5, y: 0.5 });
        let values = sent(&mut receiver);
        assert!(!values.is_empty());
        assert!(
            values
                .iter()
                .all(|value| kind(value).starts_with("region_"))
        );
        assert_eq!(kind(&values[0]), "region_pointer_enter", "{values:?}");
        assert_eq!(values[0]["region_id"], 2, "{values:?}");

        // The region wire has no relative motion: the Deck ends the lock.
        second.input(DeckInputEvent::PointerRelative { dx: 3, dy: 4 });
        assert!(sent(&mut receiver).is_empty());
    }

    /// The host lays monitor 2 to the right of monitor 1, the Deck shows
    /// it on a display to the left: the drag follows the Deck's displays.
    #[test]
    fn a_held_drag_crosses_into_the_window_under_the_cursor_and_is_released_there() {
        let (input, mut receiver, _) = session();
        input
            .set_region_topology(&two_monitors(), None, true)
            .unwrap();
        let (one, two) = (
            SessionMonitorId::new(1).unwrap(),
            SessionMonitorId::new(2).unwrap(),
        );
        let area = |left: f64| ImageRect {
            left,
            top: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        input.set_picture_surface(one, Some((area(0.0), area(0.0))));
        input.set_picture_surface(two, Some((area(-1920.0), area(-1920.0))));
        let (first, second) = (input.sink(Some(one)), input.sink(Some(two)));
        let regions = |values: &[Value], kind_of: &str| -> Vec<u64> {
            values
                .iter()
                .filter(|value| kind(value) == kind_of)
                .filter_map(|value| value["region_id"].as_u64())
                .collect()
        };

        first.input(DeckInputEvent::Button {
            button: 1,
            pressed: true,
            x: 0.1,
            y: 0.5,
        });
        let pressed = sent(&mut receiver);
        assert_eq!(
            regions(&pressed, "region_pointer_button"),
            vec![1],
            "{pressed:?}"
        );

        // Window 1 holds the drag and reports a position left of itself.
        first.input(DeckInputEvent::PointerMove { x: -0.5, y: 0.5 });
        let crossed = sent(&mut receiver);
        assert_eq!(
            regions(&crossed, "region_pointer_leave"),
            vec![1],
            "{crossed:?}"
        );
        assert_eq!(
            regions(&crossed, "region_pointer_enter"),
            vec![2],
            "{crossed:?}"
        );
        // Window 2 sees the pointer too: it sends nothing during the drag.
        second.input(DeckInputEvent::PointerMove { x: 0.5, y: 0.5 });
        assert!(sent(&mut receiver).is_empty());

        first.input(DeckInputEvent::Button {
            button: 1,
            pressed: false,
            x: -0.5,
            y: 0.5,
        });
        let released = sent(&mut receiver);
        assert_eq!(
            regions(&released, "region_pointer_button"),
            vec![2],
            "{released:?}"
        );

        // Free again: window 2 points into its own monitor.
        second.input(DeckInputEvent::PointerMove { x: 0.25, y: 0.5 });
        assert!(!sent(&mut receiver).is_empty());
    }

    #[test]
    fn relative_motion_goes_as_such_on_the_legacy_wire_and_ends_the_lock_on_regions() {
        let (input, mut receiver, local) = session();
        input.set_legacy_frame(1920, 1080).unwrap();
        input.input(None, DeckInputEvent::PointerRelative { dx: 3, dy: -4 });
        input.input(
            None,
            DeckInputEvent::Scroll {
                scroll: WheelScroll {
                    dx: 0.0,
                    dy: 1.0,
                    unit: ScrollUnitMsg::Line,
                    phase: ScrollPhase::None,
                },
                x: 0.5,
                y: 0.5,
            },
        );
        let values = sent(&mut receiver);
        assert_eq!(kind(&values[0]), "mouse_move_relative");
        assert_eq!(
            (values[0]["dx"].as_i64(), values[0]["dy"].as_i64()),
            (Some(3), Some(-4))
        );
        // A wheel under the lock scrolls where the host pointer is: no move first.
        let scrolls: Vec<&Value> = values
            .iter()
            .filter(|value| kind(value) == "mouse_scroll")
            .collect();
        assert_eq!(scrolls.len(), 1, "{values:?}");
        assert_eq!(scrolls[0]["motion_mode"], "relative", "{}", scrolls[0]);

        input
            .set_region_topology(&two_monitors(), None, true)
            .unwrap();
        input.input(None, DeckInputEvent::PointerRelative { dx: 3, dy: 4 });
        assert!(sent(&mut receiver).is_empty());
        assert_eq!(
            local.0.lock().unwrap().as_slice(),
            [DeckInputEvent::PointerLockReleased {
                reason: RELATIVE_UNAVAILABLE
            }]
        );
    }

    fn pen(touching: bool, in_proximity: bool) -> PenEvent {
        PenEvent {
            x: 0.25,
            y: 0.75,
            pressure: if touching { 0.5 } else { 0.0 },
            tilt_x_degrees: 30.0,
            tilt_y_degrees: -20.0,
            rotation_degrees: 90.0,
            tool: PenTool::Tip,
            in_proximity,
            touching,
            buttons: 0,
            metadata: LowLatencyMetadata::default(),
        }
    }

    #[test]
    fn a_pen_is_typed_where_the_host_takes_it_and_the_pointer_where_it_does_not() {
        let (input, mut receiver, _) = session();
        input.set_legacy_frame(1920, 1080).unwrap();
        for event in [
            pen(false, true),
            pen(true, true),
            pen(false, true),
            pen(false, false),
        ] {
            input.input(None, DeckInputEvent::Pen(event));
        }
        let kinds: Vec<String> = sent(&mut receiver)
            .iter()
            .map(|value| kind(value).to_owned())
            .collect();
        assert_eq!(
            kinds,
            ["mouse_move", "mouse_button", "mouse_button",],
            "unmoved repeats are not sent; the tip is the left button"
        );

        input.set_pen_mode(PenSendMode::Typed);
        input.input(None, DeckInputEvent::Pen(pen(true, true)));
        let values = sent(&mut receiver);
        assert_eq!(values.len(), 1);
        assert_eq!(kind(&values[0]), "pen_event", "{}", values[0]);
        assert!((values[0]["pressure"].as_f64().unwrap() - 0.5).abs() < 1e-6);
    }

    /// #948: while a pen is in range no window's mouse moves the host's
    /// pointer or presses button 1 (a Linux Pier would switch the X
    /// pointer's source device mid-stroke); scrolling stays the mouse's
    /// (ED-0001).
    #[test]
    fn no_window_moves_or_presses_the_pointer_while_a_pen_is_in_range() {
        let (one, two) = (
            SessionMonitorId::new(1).unwrap(),
            SessionMonitorId::new(2).unwrap(),
        );
        let move_and_press = |sink: &dyn DeckInputSink| {
            sink.input(DeckInputEvent::PointerMove { x: 0.9, y: 0.9 });
            sink.input(DeckInputEvent::Button {
                button: 1,
                pressed: true,
                x: 0.9,
                y: 0.9,
            });
        };
        let scroll = DeckInputEvent::Scroll {
            scroll: WheelScroll {
                dx: 0.0,
                dy: 1.0,
                unit: ScrollUnitMsg::Line,
                phase: ScrollPhase::None,
            },
            x: 0.5,
            y: 0.5,
        };
        for mode in [PenSendMode::Typed, PenSendMode::Pointer] {
            // One window.
            let (input, mut receiver, _) = session();
            input.set_legacy_frame(1920, 1080).unwrap();
            input.set_pen_mode(mode);
            let sink = input.sink(None);
            sink.input(DeckInputEvent::PointerMove { x: 0.1, y: 0.1 });
            sink.input(DeckInputEvent::Pen(pen(false, true)));
            let _ = sent(&mut receiver);
            move_and_press(sink.as_ref());
            assert!(sent(&mut receiver).is_empty(), "{mode:?}");
            // The wheel never moves the pointer: the fallback's pen is the
            // pointer, so it scrolls there; a typed pen is elsewhere, so the
            // wheel waits for it to leave.
            sink.input(scroll.clone());
            let scrolled = sent(&mut receiver);
            if mode == PenSendMode::Typed {
                assert!(scrolled.is_empty(), "{scrolled:?}");
            } else {
                assert_eq!(scrolled.len(), 1, "{mode:?}: {scrolled:?}");
                assert_eq!(kind(&scrolled[0]), "mouse_scroll", "{mode:?}");
            }

            // Two windows: the pen over the first, the mouse in the second.
            let (input, mut receiver, _) = session();
            input
                .set_region_topology(&two_monitors(), None, true)
                .unwrap();
            input.set_pen_mode(mode);
            let (first, second) = (input.sink(Some(one)), input.sink(Some(two)));
            first.input(DeckInputEvent::Pen(pen(false, true)));
            assert!(!sent(&mut receiver).is_empty(), "{mode:?}");
            move_and_press(second.as_ref());
            move_and_press(first.as_ref());
            assert!(sent(&mut receiver).is_empty(), "{mode:?}");

            // The pen leaves: the mouse has the pointer back.
            first.input(DeckInputEvent::Pen(pen(false, false)));
            let _ = sent(&mut receiver);
            move_and_press(second.as_ref());
            let kinds: Vec<String> = sent(&mut receiver)
                .iter()
                .map(|value| kind(value).to_owned())
                .collect();
            assert!(
                kinds.iter().any(|kind| kind == "region_pointer_button"),
                "{mode:?}: {kinds:?}"
            );
        }
    }

    /// The wheel between a typed pen's samples sends nothing (no pointer
    /// enter, motion or scroll): the host's pointer stays with the pen, in
    /// one window or across two (ED-0001).
    #[test]
    fn the_wheel_never_moves_the_pointer_between_typed_pen_samples() {
        let (one, two) = (
            SessionMonitorId::new(1).unwrap(),
            SessionMonitorId::new(2).unwrap(),
        );
        let (input, mut receiver, _) = session();
        input
            .set_region_topology(&two_monitors(), None, true)
            .unwrap();
        input.set_pen_mode(PenSendMode::Typed);
        let (first, second) = (input.sink(Some(one)), input.sink(Some(two)));
        second.input(DeckInputEvent::PointerMove { x: 0.5, y: 0.5 });
        let _ = sent(&mut receiver);
        let scroll = |x| DeckInputEvent::Scroll {
            scroll: WheelScroll {
                dx: 0.0,
                dy: 1.0,
                unit: ScrollUnitMsg::Line,
                phase: ScrollPhase::None,
            },
            x,
            y: 0.5,
        };
        first.input(DeckInputEvent::Pen(pen(false, true)));
        first.input(scroll(0.9));
        second.input(scroll(0.5));
        first.input(DeckInputEvent::Pen(pen(true, true)));
        let kinds: Vec<String> = sent(&mut receiver)
            .iter()
            .map(|value| kind(value).to_owned())
            .collect();
        assert_eq!(kinds, ["region_pen_event", "region_pen_event"]);
    }

    /// A pen mode that changes under a pen (Pointer to Typed, Typed to
    /// Native tablet) releases it on its old path: no button stays down on
    /// the host and the mouse is not locked out.
    #[test]
    fn a_pen_mode_change_in_range_leaves_nothing_held() {
        let (input, mut receiver, _) = session();
        input.set_legacy_frame(1920, 1080).unwrap();
        let sink = input.sink(None);
        sink.input(DeckInputEvent::Pen(pen(true, true)));
        let _ = sent(&mut receiver);
        input.set_pen_mode(PenSendMode::Typed);
        let released = sent(&mut receiver);
        assert!(
            released
                .iter()
                .any(|value| kind(value) == "mouse_button" && value["pressed"] == false),
            "{released:?}"
        );
        sink.input(DeckInputEvent::Pen(pen(false, true)));
        assert_eq!(kind(&sent(&mut receiver)[0]), "pen_event");
        input.set_pen_mode(PenSendMode::NativeTablet);
        let left = sent(&mut receiver);
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0]["in_proximity"], false);
        sink.input(DeckInputEvent::PointerMove { x: 0.9, y: 0.9 });
        assert_eq!(kind(&sent(&mut receiver)[0]), "mouse_move");
    }

    /// A new runtime (a resize, a new layout) under a fallback pen whose
    /// tip is down: the host's button is released through the old one, so
    /// the new emitter, which never saw the press, cannot strand it.
    #[test]
    fn a_runtime_change_under_a_pressed_fallback_pen_releases_its_button() {
        let (input, mut receiver, _) = session();
        input.set_legacy_frame(1920, 1080).unwrap();
        let sink = input.sink(None);
        sink.input(DeckInputEvent::Pen(pen(true, true)));
        let _ = sent(&mut receiver);
        input.set_legacy_frame(1280, 720).unwrap();
        sink.input(DeckInputEvent::Pen(pen(false, true)));
        let released = sent(&mut receiver)
            .iter()
            .filter(|value| kind(value) == "mouse_button" && value["pressed"] == false)
            .count();
        assert_eq!(released, 1);
    }

    /// A pointer lock's relative motion is the mouse's: it waits while a
    /// pen holds the pointer.
    #[test]
    fn relative_motion_waits_while_a_pen_holds_the_pointer() {
        let (input, mut receiver, _) = session();
        input.set_legacy_frame(1920, 1080).unwrap();
        input.set_pen_mode(PenSendMode::Typed);
        input.input(None, DeckInputEvent::Pen(pen(false, true)));
        let _ = sent(&mut receiver);
        input.input(None, DeckInputEvent::PointerRelative { dx: 3, dy: 4 });
        assert!(sent(&mut receiver).is_empty());
    }

    #[test]
    fn a_touchpad_scroll_keeps_its_phases_and_a_pinch_goes_only_where_taken() {
        use arcen_input::GestureSample;
        use arcen_protocol::messages::ScrollPhaseMsg;
        let (input, mut receiver, _) = session();
        input.set_legacy_frame(1920, 1080).unwrap();
        let scroll = |dy: f64, phase: ScrollPhase| DeckInputEvent::Scroll {
            scroll: WheelScroll {
                dx: 0.0,
                dy,
                unit: ScrollUnitMsg::Pixel,
                phase,
            },
            x: 0.5,
            y: 0.5,
        };
        input.input(None, scroll(12.0, ScrollPhase::Began));
        input.input(None, scroll(3.0, ScrollPhase::Changed));
        input.input(None, scroll(0.0, ScrollPhase::Changed));
        input.input(None, scroll(0.0, ScrollPhase::Ended));
        let values = sent(&mut receiver);
        let phases: Vec<&str> = values
            .iter()
            .filter(|value| kind(value) == "mouse_scroll")
            .map(|value| value["phase"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(phases, ["began", "changed", "ended"], "{values:?}");
        let ended = values
            .iter()
            .find(|value| value["phase"] == "ended")
            .unwrap();
        assert_eq!(
            (ended["dx"].as_f64(), ended["dy"].as_f64()),
            (Some(0.0), Some(0.0))
        );
        input.input(None, scroll(0.0, ScrollPhase::Began));
        input.input(None, scroll(0.0, ScrollPhase::Cancelled));
        let boundaries = sent(&mut receiver);
        let phases: Vec<_> = boundaries
            .iter()
            .filter(|value| kind(value) == "mouse_scroll")
            .map(|value| (value["phase"].as_str(), value["dy"].as_f64()))
            .collect();
        assert_eq!(
            phases,
            [(Some("began"), Some(0.0)), (Some("cancelled"), Some(0.0))]
        );
        input.input(None, scroll(0.004, ScrollPhase::Changed));
        input.input(None, scroll(f64::MAX, ScrollPhase::Changed));
        input.input(None, scroll(0.005, ScrollPhase::Changed));
        let accepted: Vec<_> = sent(&mut receiver)
            .into_iter()
            .filter(|value| kind(value) == "mouse_scroll")
            .collect();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0]["unit"], "pixel");
        assert!(
            (accepted[0]["dy"].as_f64().unwrap() - 1.0 / 120.0).abs() < 1e-9,
            "{accepted:?}"
        );
        let pinch = DeckInputEvent::Gesture(GestureSample::Magnify {
            scale_delta: 0.1,
            phase: ScrollPhaseMsg::Began,
        });
        input.input(None, pinch.clone());
        assert!(sent(&mut receiver).is_empty(), "no gestures advertised");
        input.set_gestures(arcen_protocol::messages::GestureRoutesMsg {
            magnify: arcen_protocol::messages::GestureRouteMsg::Emulated,
            ..Default::default()
        });
        input.input(None, pinch);
        let values = sent(&mut receiver);
        assert_eq!(values.len(), 1);
        assert_eq!(kind(&values[0]), "gesture_magnify");
        assert!(values[0]["sequence"].as_u64().unwrap() > 0);
        input.input(None, DeckInputEvent::Gesture(GestureSample::SmartZoom));
        assert!(
            sent(&mut receiver).is_empty(),
            "unadvertised gesture is refused"
        );
    }
}
