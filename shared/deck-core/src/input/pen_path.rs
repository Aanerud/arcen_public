// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The one pen send path of every Deck (ED-0001).
//!
//! A Deck's platform adapter reads its operating system's pen into an
//! `arcen_input::deck_pen::DeckPenSample` and turns it into a
//! [`PenEvent`] with `arcen_input::deck_pen::DeckPen`, stamped by
//! `arcen_input::deck_pen::PenClock`. From there everything is decided
//! here, the same way for the macOS and the Windows Deck:
//!
//! - **Which path** ([`PenSendMode::for_session`]): the typed pen where the
//!   host takes it (Tablet support), the Native tablet bridge's own channel,
//!   or the pointer fallback.
//! - **What is an edge** ([`PenOutlet`]): proximity, tool, contact and
//!   button changes are never coalescable; motion is, so only real lane
//!   back-pressure folds it (`arcen_input::InputLaneOutbox`).
//! - **The pointer fallback**: the pen moves the pointer, its tip is the
//!   left button, and its right and middle clicks are those mouse buttons.
//! - **The wire** ([`pen_wire`]): through the session's region runtime,
//!   sequenced from the session's own counter as it is sent, on the region
//!   wire once the host confirmed it, the legacy wire otherwise.
//! - **Who owns the pointer**: a pen in range holds it in the region runtime
//!   ([`DeckRegionRuntime::pen_holds_pointer`]), so no window's mouse moves
//!   or presses it meanwhile.

use arcen_input::pen_buttons::HostPenButtons;
use arcen_input::{LowLatencyMetadata, PenEvent, PenForwardingDispatcher, RegionInputWireMessage};
use arcen_protocol::messages::{
    PEN_BUTTON_MIDDLE_CLICK, PEN_BUTTON_RIGHT_CLICK, PointerMotionMode, TabletModeMsg,
};

use super::region_runtime::{DeckRegionRuntime, DeckRegionRuntimeError, RegionViewport};

/// Where a session's pen goes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PenSendMode {
    /// Typed pen samples (Tablet support).
    Typed,
    /// The Native tablet bridge carries the pen; samples the Deck still
    /// reads go to the bridge's own channel, and the mouse keeps the
    /// pointer.
    NativeTablet,
    /// The host takes no typed pen: the pen is the pointer.
    #[default]
    Pointer,
}

impl PenSendMode {
    /// The mode for a session whose pen mode in force is `active`
    /// (`crate::settings::session_pen_mode`, or the host's tablet-mode
    /// result through `arcen_input::deck_pen_mode`) and whose host takes a
    /// typed pen when `typed_pen_negotiated`.
    #[must_use]
    pub const fn for_session(active: TabletModeMsg, typed_pen_negotiated: bool) -> Self {
        match active {
            TabletModeMsg::UsbTabletBridge => Self::NativeTablet,
            TabletModeMsg::LocalTermination if typed_pen_negotiated => Self::Typed,
            _ => Self::Pointer,
        }
    }

    /// Whether a pen in range owns the pointer, and with it the clicks its
    /// tablet driver performs as mouse clicks.
    #[must_use]
    pub const fn owns_pointer(self) -> bool {
        !matches!(self, Self::NativeTablet)
    }
}

/// One thing to send for a pen event, in order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PenSend {
    /// A typed pen sample.
    Typed(PenEvent),
    /// A sample for the Native tablet bridge's channel.
    NativeTablet(PenEvent),
    /// The pointer fallback moves the pointer.
    PointerMove {
        /// Normalized X in the window's picture.
        x: f64,
        /// Normalized Y.
        y: f64,
        /// The sample's time.
        timestamp_ns: u64,
    },
    /// The pointer fallback presses or releases a mouse button.
    PointerButton {
        /// 1 left (the tip), 2 middle, 3 right.
        button: u8,
        /// Pressed or released.
        pressed: bool,
        /// Normalized X.
        x: f64,
        /// Normalized Y.
        y: f64,
        /// The sample's time.
        timestamp_ns: u64,
    },
    /// The pointer fallback's pen left: the mouse has the pointer back.
    PointerFreed,
}

/// A session's pen on its way to the wire: the path, the edge
/// classification and the pointer fallback's held buttons.
#[derive(Debug, Clone, Default)]
pub struct PenOutlet {
    mode: PenSendMode,
    dispatcher: PenForwardingDispatcher,
    /// The host's layout of the pen's wire buttons, which the pointer
    /// fallback undoes: a mouse button means what it says on every host.
    host_buttons: HostPenButtons,
    /// The fallback's left, middle and right button, as pressed on the host.
    pointer_held: [bool; 3],
    /// Buttons whose press began outside the picture: not the host's until
    /// they are let go.
    pointer_outside: [bool; 3],
    /// Whether the sample being planned is inside the picture.
    inside: bool,
}

impl PenOutlet {
    /// A session's pen, on the pointer fallback until the host's pen is
    /// known.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The path in force.
    #[must_use]
    pub const fn mode(&self) -> PenSendMode {
        self.mode
    }

    /// Follows the session's pen mode. A pen in range is released through
    /// the path it was on first (its held buttons, the pointer claim), so a
    /// mode that changes under it never leaves a button down or the mouse
    /// locked out; the caller sends what this returns before anything else.
    #[must_use = "the release of the pen on its old path must be sent"]
    pub fn set_mode(
        &mut self,
        mode: PenSendMode,
        metadata: LowLatencyMetadata,
    ) -> Option<(PenEvent, Vec<PenSend>)> {
        if mode == self.mode {
            return None;
        }
        let release = self.release(metadata);
        self.mode = mode;
        release
    }

    /// The host's layout of the pen's wire buttons (the session's
    /// `PenButtonMap::host`, from its hello).
    pub const fn set_host_buttons(&mut self, host: HostPenButtons) {
        self.host_buttons = host;
    }

    /// Whether the last event sent left a pen in range.
    #[must_use]
    pub fn in_proximity(&self) -> bool {
        self.dispatcher.in_proximity()
    }

    /// Whether a pen in range owns the pointer now.
    #[must_use]
    pub fn owns_pointer(&self) -> bool {
        self.mode.owns_pointer() && self.in_proximity()
    }

    /// The edge classifier, for its counters.
    #[must_use]
    pub const fn dispatcher(&self) -> &PenForwardingDispatcher {
        &self.dispatcher
    }

    /// The edge classifier, to restore or reset its state.
    pub const fn dispatcher_mut(&mut self) -> &mut PenForwardingDispatcher {
        &mut self.dispatcher
    }

    /// What to send for `event`, and the event as classified (its
    /// `coalescable` set).
    pub fn plan(&mut self, event: PenEvent) -> (PenEvent, Vec<PenSend>) {
        self.plan_at(event, true)
    }

    /// As [`Self::plan`], for a sample `inside` the picture or not: the
    /// pointer fallback starts no press outside it (a tap on the Deck's own
    /// toolbar), and still releases one that began inside.
    pub fn plan_at(&mut self, event: PenEvent, inside: bool) -> (PenEvent, Vec<PenSend>) {
        let event = self.dispatcher.forward(event);
        self.inside = inside;
        (event, self.sends(event))
    }

    /// A final out-of-proximity release when a pen is still in range (focus
    /// loss, a gate that closed, a disconnect), so the host is never left
    /// with a pen held down; `None` when none is.
    pub fn release(&mut self, metadata: LowLatencyMetadata) -> Option<(PenEvent, Vec<PenSend>)> {
        let event = self.dispatcher.release_event(metadata)?;
        Some((event, self.sends(event)))
    }

    /// Forgets the pen (a new session, or after a fail-closed reset).
    pub fn reset(&mut self) {
        self.dispatcher.reset();
        self.pointer_held = [false; 3];
    }

    fn sends(&mut self, event: PenEvent) -> Vec<PenSend> {
        match self.mode {
            PenSendMode::Typed => vec![PenSend::Typed(event)],
            PenSendMode::NativeTablet => vec![PenSend::NativeTablet(event)],
            PenSendMode::Pointer => self.pointer(event),
        }
    }

    /// The pointer fallback: move, then each button edge; on leaving, the
    /// releases of what it held, then the pointer back to the mouse.
    fn pointer(&mut self, event: PenEvent) -> Vec<PenSend> {
        let (x, y, timestamp_ns) = (event.x, event.y, event.metadata.timestamp_ns);
        // The wire layout swaps the clicks for an older Linux Pier's pen
        // device; a mouse button is not swapped (the swap is its own inverse).
        let actions = self.host_buttons.wire(event.buttons);
        let wanted = if event.in_proximity {
            [
                event.touching,
                actions & PEN_BUTTON_MIDDLE_CLICK != 0,
                actions & PEN_BUTTON_RIGHT_CLICK != 0,
            ]
        } else {
            [false; 3]
        };
        let mut sends = Vec::new();
        if event.in_proximity {
            sends.push(PenSend::PointerMove { x, y, timestamp_ns });
        }
        for (((held, wanted), button), outside) in self
            .pointer_held
            .iter_mut()
            .zip(wanted)
            .zip(1u8..)
            .zip(self.pointer_outside.iter_mut())
        {
            *outside = wanted && (*outside || !*held && !self.inside);
            if *held != wanted && !*outside {
                *held = wanted;
                sends.push(PenSend::PointerButton {
                    button,
                    pressed: wanted,
                    x,
                    y,
                    timestamp_ns,
                });
            }
        }
        if !event.in_proximity {
            sends.push(PenSend::PointerFreed);
        }
        sends
    }
}

/// One message for the host.
#[derive(Debug, Clone, PartialEq)]
pub struct PenWire {
    /// The JSON message.
    pub value: serde_json::Value,
    /// Its `type`.
    pub input_type: &'static str,
    /// Where the legacy wire put the pointer: normalized and host pixels.
    pub pointer_position: Option<(f64, f64, i32, i32)>,
}

/// Why a pen send could not be built.
#[derive(Debug)]
pub enum PenWireError {
    /// The region runtime refused it.
    Runtime(DeckRegionRuntimeError),
    /// A region session whose host has not confirmed the region wire.
    RegionInputUnconfirmed,
    /// A message that did not serialize.
    Serialize(serde_json::Error),
}

impl std::fmt::Display for PenWireError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Runtime(error) => write!(formatter, "{error}"),
            Self::RegionInputUnconfirmed => write!(
                formatter,
                "region input send blocked because region-input capability was not negotiated"
            ),
            Self::Serialize(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for PenWireError {}

impl From<DeckRegionRuntimeError> for PenWireError {
    fn from(error: DeckRegionRuntimeError) -> Self {
        Self::Runtime(error)
    }
}

/// The messages for one [`PenSend`] in the window showing `viewport`,
/// taking sequence numbers from the session's `sequence`. A typed sample
/// is the region pen event (the legacy `pen_event` on a single-monitor
/// session); the pointer fallback the mouse's messages. Nothing for the
/// Native tablet's channel, which the caller sends itself.
///
/// # Errors
///
/// The runtime refused the send, a region session's host has not
/// confirmed the region wire, or a message did not serialize.
pub fn pen_wire(
    runtime: &mut DeckRegionRuntime,
    viewport: RegionViewport,
    send: &PenSend,
    sequence: &mut u64,
    region_input_confirmed: bool,
) -> Result<Vec<PenWire>, PenWireError> {
    let messages: Vec<RegionInputWireMessage> = match *send {
        PenSend::Typed(mut event) => {
            *sequence = sequence.saturating_add(1);
            event.metadata.sequence = *sequence;
            vec![runtime.pen(viewport, event)?]
        }
        PenSend::NativeTablet(_) => return Ok(Vec::new()),
        PenSend::PointerMove { x, y, timestamp_ns } => {
            runtime.set_pen_is_pointer();
            runtime.pen_pointer_motion(viewport, (x, y), sequence, timestamp_ns)?
        }
        PenSend::PointerButton {
            button,
            pressed,
            x,
            y,
            timestamp_ns,
        } => {
            runtime.pen_pointer_button(viewport, (x, y), button, pressed, sequence, timestamp_ns)?
        }
        PenSend::PointerFreed => {
            runtime.set_pen_holds_pointer(false);
            return Ok(Vec::new());
        }
    };
    if runtime.uses_region_wire() {
        if !region_input_confirmed {
            return Err(PenWireError::RegionInputUnconfirmed);
        }
        return messages
            .iter()
            .map(|message| {
                Ok(PenWire {
                    value: message.to_json_value().map_err(PenWireError::Serialize)?,
                    input_type: message.input_type(),
                    pointer_position: None,
                })
            })
            .collect();
    }
    let mut wires = Vec::with_capacity(messages.len());
    for message in &messages {
        if let Some(adapted) = runtime.adapt_legacy(message, PointerMotionMode::Absolute)? {
            wires.push(PenWire {
                value: adapted.value,
                input_type: adapted.input_type,
                pointer_position: adapted.pointer_position,
            });
        }
    }
    Ok(wires)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use arcen_input::PenTool;
    use arcen_input::deck_pen::{
        APPKIT_PEN_LOWER_SIDE, APPKIT_PEN_TIP, AppKitPenPoint, AppKitPenProximity, DeckPen,
        DeckPenSample, ImageRect, PEN_FLAG_BARREL, PEN_FLAG_INVERTED, PEN_MASK_PRESSURE,
        PEN_MASK_ROTATION, PEN_MASK_TILT_X, PEN_MASK_TILT_Y, POINTER_FLAG_INCONTACT,
        POINTER_FLAG_INRANGE, PenClock, WindowsInkSample,
    };
    use arcen_input::pen_buttons::DriverClick;
    use serde_json::Value;

    /// The window and its picture: 1000×500, the picture filling it.
    const WINDOW_HEIGHT: f64 = 500.0;
    const IMAGE: ImageRect = ImageRect {
        left: 0.0,
        top: 0.0,
        width: 1000.0,
        height: 500.0,
    };
    const START_NS: u64 = 1_700_000_000_000_000_000;

    /// One Deck's pen path to the wire, as both Decks run it: its own
    /// model and clock, the shared outlet and wire, one session sequence.
    struct Deck {
        pen: DeckPen,
        clock: PenClock,
        outlet: PenOutlet,
        runtime: DeckRegionRuntime,
        sequence: u64,
    }

    impl Deck {
        fn new(mode: PenSendMode) -> Self {
            let mut outlet = PenOutlet::new();
            let _ = outlet.set_mode(mode, LowLatencyMetadata::default());
            Self {
                pen: DeckPen::new(),
                clock: PenClock::default(),
                outlet,
                runtime: DeckRegionRuntime::legacy_primary(1920, 1080).unwrap(),
                sequence: 0,
            }
        }

        fn send(&mut self, event: Option<PenEvent>) -> Vec<Value> {
            let Some(event) = event else {
                return Vec::new();
            };
            let (_, sends) = self.outlet.plan(event);
            self.wire(&sends)
        }

        /// The session's pen layout for an older Linux Pier (`buttons`
        /// bit 0 is its middle click), on the model and the outlet.
        fn older_linux_pier(mut self) -> Self {
            let host = arcen_input::pen_buttons::HostPenButtons::LinuxLegacy;
            self.pen
                .set_button_map(arcen_input::pen_buttons::PenButtonMap {
                    host,
                    ..arcen_input::pen_buttons::PenButtonMap::default()
                });
            self.outlet.set_host_buttons(host);
            self
        }

        fn set_mode(&mut self, mode: PenSendMode, at_ns: u64) -> Vec<Value> {
            let metadata = self.metadata(at_ns);
            match self.outlet.set_mode(mode, metadata) {
                Some((_, sends)) => self.wire(&sends),
                None => Vec::new(),
            }
        }

        fn wire(&mut self, sends: &[PenSend]) -> Vec<Value> {
            let viewport = self.runtime.primary_viewport();
            sends
                .iter()
                .flat_map(|send| {
                    pen_wire(&mut self.runtime, viewport, send, &mut self.sequence, false).unwrap()
                })
                .map(|wire| wire.value)
                .collect()
        }

        fn metadata(&mut self, at_ns: u64) -> LowLatencyMetadata {
            LowLatencyMetadata {
                sequence: 0,
                timestamp_ns: self.clock.stamp(at_ns, 0),
                coalescable: false,
            }
        }

        fn sample(&mut self, sample: DeckPenSample, at_ns: u64) -> Vec<Value> {
            let metadata = self.metadata(at_ns);
            let event = self.pen.on_sample(sample, IMAGE, metadata);
            self.send(event)
        }

        fn driver_click(&mut self, click: DriverClick, pressed: bool, at_ns: u64) -> Vec<Value> {
            let metadata = self.metadata(at_ns);
            let event = self.pen.on_driver_click(click, pressed, metadata);
            self.send(event)
        }

        /// A mouse move and left press from the window system (`AppKit`'s
        /// emulation of the pen, or another mouse).
        fn mouse(&mut self) -> Vec<Value> {
            let viewport = self.runtime.primary_viewport();
            let mut messages = self
                .runtime
                .pointer_motion(viewport, (0.9, 0.9), &mut self.sequence, START_NS)
                .unwrap();
            messages.extend(
                self.runtime
                    .pointer_button(viewport, (0.9, 0.9), 1, true, &mut self.sequence, START_NS)
                    .unwrap(),
            );
            messages
                .iter()
                .filter_map(|message| {
                    self.runtime
                        .adapt_legacy(message, PointerMotionMode::Absolute)
                        .unwrap()
                })
                .map(|adapted| adapted.value)
                .collect()
        }
    }

    /// One logical stroke: the pen enters at (250, 125) of the window, tilts
    /// and touches down, presses harder, holds its lower side switch (the
    /// Windows Ink barrel), lets go, the driver performs a middle click,
    /// then the eraser end enters and the pen leaves.
    #[derive(Clone, Copy)]
    enum Step {
        Enter,
        Hover,
        Touch(f32),
        Barrel,
        Lift,
        DriverMiddle(bool),
        EraserEnter,
        Leave,
    }

    const STROKE: [Step; 10] = [
        Step::Enter,
        Step::Hover,
        Step::Touch(0.25),
        Step::Touch(0.75),
        Step::Barrel,
        Step::Lift,
        Step::DriverMiddle(true),
        Step::DriverMiddle(false),
        Step::EraserEnter,
        Step::Leave,
    ];

    /// What `AppKit` reports for `step` (bottom-left origin, unit tilt,
    /// `buttonMask`), through the macOS Deck's reading.
    fn on_mac(deck: &mut Deck, step: Step, at_ns: u64) -> Vec<Value> {
        let point = |pressure: f32, button_mask: u16| AppKitPenPoint {
            window_x: 250.0,
            window_y: WINDOW_HEIGHT - 125.0,
            pressure,
            tilt_x: 0.5,
            tilt_y: -0.5,
            rotation_degrees: 90.0,
            button_mask,
            driver_click: None,
            tool: PenTool::Tip,
        };
        let proximity = |entering, tool| AppKitPenProximity {
            window_x: 250.0,
            window_y: WINDOW_HEIGHT - 125.0,
            entering,
            tool,
        };
        let sample = match step {
            Step::Enter => proximity(true, PenTool::Tip).deck_sample(WINDOW_HEIGHT),
            Step::Hover | Step::Lift => point(0.0, 0).deck_sample(WINDOW_HEIGHT),
            Step::Touch(pressure) => point(pressure, APPKIT_PEN_TIP).deck_sample(WINDOW_HEIGHT),
            Step::Barrel => point(0.0, APPKIT_PEN_LOWER_SIDE).deck_sample(WINDOW_HEIGHT),
            Step::DriverMiddle(pressed) => {
                return deck.driver_click(DriverClick::Middle, pressed, at_ns);
            }
            Step::EraserEnter => {
                let mut out = deck.sample(
                    proximity(false, PenTool::Tip).deck_sample(WINDOW_HEIGHT),
                    at_ns,
                );
                out.extend(deck.sample(
                    proximity(true, PenTool::Eraser).deck_sample(WINDOW_HEIGHT),
                    at_ns,
                ));
                return out;
            }
            Step::Leave => proximity(false, PenTool::Eraser).deck_sample(WINDOW_HEIGHT),
        };
        deck.sample(sample, at_ns)
    }

    /// What Windows Ink reports for `step` (client pixels, whole degrees,
    /// `0..=1024`), through the Windows Deck's reading.
    fn on_windows(deck: &mut Deck, step: Step, at_ns: u64) -> Vec<Value> {
        let ink = |pointer_flags: u32, pen_flags: u32, pressure: u32, tilt: bool| {
            WindowsInkSample {
                x: 250.0,
                y: 125.0,
                pointer_flags,
                pen_flags,
                pen_mask: PEN_MASK_PRESSURE | PEN_MASK_ROTATION | PEN_MASK_TILT_X | PEN_MASK_TILT_Y,
                pressure,
                rotation: if tilt { 90 } else { 0 },
                tilt_x: if tilt { 45 } else { 0 },
                tilt_y: if tilt { 45 } else { 0 },
            }
            .deck_sample()
        };
        let in_range = POINTER_FLAG_INRANGE;
        let contact = POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT;
        let sample = match step {
            // Windows' first reading in range carries the axes; AppKit's
            // proximity event carries none, so the Mac's is zeroed: the
            // logical step is "enters level and still".
            Step::Enter => ink(in_range, 0, 0, false),
            Step::Hover | Step::Lift => ink(in_range, 0, 0, true),
            Step::Touch(pressure) => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let raw = (pressure * 1024.0) as u32;
                ink(contact, 0, raw, true)
            }
            Step::Barrel => ink(in_range, PEN_FLAG_BARREL, 0, true),
            Step::DriverMiddle(pressed) => {
                return deck.driver_click(DriverClick::Middle, pressed, at_ns);
            }
            Step::EraserEnter => {
                let mut out = deck.sample(ink(0, 0, 0, false), at_ns);
                out.extend(deck.sample(ink(in_range, PEN_FLAG_INVERTED, 0, false), at_ns));
                return out;
            }
            Step::Leave => ink(0, PEN_FLAG_INVERTED, 0, false),
        };
        deck.sample(sample, at_ns)
    }

    fn run(mode: PenSendMode, deck_of: fn(&mut Deck, Step, u64) -> Vec<Value>) -> Vec<Value> {
        let mut deck = Deck::new(mode);
        STROKE
            .iter()
            .zip(0u64..)
            .flat_map(|(step, index)| deck_of(&mut deck, *step, START_NS + index * 5_000_000))
            .collect()
    }

    /// The same pen input on a Mac and on a Windows PC reaches the host as
    /// the same wire stream, every field (ED-0001, #948).
    #[test]
    fn both_decks_send_the_same_wire_stream_for_the_same_pen_input() {
        for mode in [PenSendMode::Typed, PenSendMode::Pointer] {
            let mac = run(mode, on_mac);
            let windows = run(mode, on_windows);
            assert_eq!(mac, windows, "{mode:?}");
            assert!(!mac.is_empty());
        }
        let typed = run(PenSendMode::Typed, on_mac);
        let kinds: Vec<&str> = typed
            .iter()
            .map(|value| value["type"].as_str().unwrap())
            .collect();
        assert!(kinds.iter().all(|kind| *kind == "pen_event"), "{kinds:?}");
        let field =
            |name: &str| -> Vec<Value> { typed.iter().map(|value| value[name].clone()).collect() };
        assert_eq!(
            field("buttons"),
            [0, 0, 0, 0, 1, 0, 2, 0, 0, 0, 0].map(Value::from)
        );
        assert_eq!(
            field("tool"),
            [
                "tip", "tip", "tip", "tip", "tip", "tip", "tip", "tip", "tip", "eraser", "eraser"
            ]
            .map(Value::from)
        );
        let sequences: Vec<u64> = field("sequence").iter().filter_map(Value::as_u64).collect();
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]));
        // Edges are never coalescable; plain motion is.
        assert_eq!(
            field("coalescable"),
            [
                false, true, false, true, false, false, false, false, false, false, false
            ]
            .map(Value::from)
        );
        assert!((typed[3]["pressure"].as_f64().unwrap() - 0.75).abs() < 1e-6);
        assert!((typed[1]["tilt_x_degrees"].as_f64().unwrap() - 45.0).abs() < 1e-6);
    }

    #[test]
    fn no_mouse_moves_or_presses_the_pointer_while_a_pen_is_in_range() {
        for mode in [PenSendMode::Typed, PenSendMode::Pointer] {
            let mut deck = Deck::new(mode);
            on_mac(&mut deck, Step::Enter, START_NS);
            assert!(deck.runtime.pen_holds_pointer(), "{mode:?}");
            assert!(deck.mouse().is_empty(), "{mode:?}");
            on_mac(&mut deck, Step::Touch(0.5), START_NS + 1);
            assert!(deck.mouse().is_empty(), "{mode:?}");
            on_mac(&mut deck, Step::Lift, START_NS + 2);
            on_mac(&mut deck, Step::Leave, START_NS + 3);
            assert!(!deck.runtime.pen_holds_pointer(), "{mode:?}");
            let kinds: Vec<String> = deck
                .mouse()
                .iter()
                .map(|value| value["type"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(kinds, ["mouse_move", "mouse_button"], "{mode:?}");
        }
    }

    #[test]
    fn a_drivers_right_click_in_range_is_the_pens_button_on_every_path() {
        let mut typed = Deck::new(PenSendMode::Typed);
        assert!(
            typed
                .driver_click(DriverClick::Right, true, START_NS)
                .is_empty()
        );
        on_windows(&mut typed, Step::Hover, START_NS + 1);
        let pressed = typed.driver_click(DriverClick::Right, true, START_NS + 2);
        assert_eq!(pressed.len(), 1);
        assert_eq!(pressed[0]["type"], "pen_event");
        assert_eq!(pressed[0]["buttons"], u64::from(PEN_BUTTON_RIGHT_CLICK));
        assert_eq!(pressed[0]["in_proximity"], true);

        let mut pointer = Deck::new(PenSendMode::Pointer);
        on_windows(&mut pointer, Step::Hover, START_NS);
        let pressed = pointer.driver_click(DriverClick::Right, true, START_NS + 1);
        assert_eq!(
            pressed
                .iter()
                .filter(|value| value["type"] == "mouse_button")
                .map(|value| (value["button"].clone(), value["pressed"].clone()))
                .collect::<Vec<_>>(),
            [(Value::from(3), Value::from(true))]
        );
        // Leaving releases it, and the mouse gets the pointer back.
        let left = on_windows(&mut pointer, Step::Leave, START_NS + 2);
        assert_eq!(left.last().unwrap()["pressed"], false);
        assert!(!pointer.runtime.pen_holds_pointer());
    }

    fn mouse_buttons(values: &[Value]) -> Vec<(u64, bool)> {
        values
            .iter()
            .filter(|value| value["type"] == "mouse_button")
            .map(|value| {
                (
                    value["button"].as_u64().unwrap(),
                    value["pressed"].as_bool().unwrap(),
                )
            })
            .collect()
    }

    /// An older Linux Pier takes the pen's wire buttons swapped (bit 0 is
    /// its middle click); the pointer fallback's mouse buttons are not
    /// swapped: a right click is button 3 on both Decks.
    #[test]
    fn the_fallbacks_clicks_mean_what_they_say_on_an_older_linux_pier() {
        for deck_of in [on_mac as fn(&mut Deck, Step, u64) -> Vec<Value>, on_windows] {
            let mut deck = Deck::new(PenSendMode::Pointer).older_linux_pier();
            deck_of(&mut deck, Step::Hover, START_NS);
            let barrel = deck_of(&mut deck, Step::Barrel, START_NS + 1);
            assert_eq!(mouse_buttons(&barrel), [(3, true)]);
            let lift = deck_of(&mut deck, Step::Lift, START_NS + 2);
            assert_eq!(mouse_buttons(&lift), [(3, false)]);
            let right = deck.driver_click(DriverClick::Right, true, START_NS + 3);
            assert_eq!(mouse_buttons(&right), [(3, true)]);
            let middle = deck.driver_click(DriverClick::Middle, true, START_NS + 4);
            assert_eq!(mouse_buttons(&middle), [(2, true)]);

            // The typed pen keeps the older Pier's wire layout.
            let mut typed = Deck::new(PenSendMode::Typed).older_linux_pier();
            deck_of(&mut typed, Step::Hover, START_NS);
            let barrel = deck_of(&mut typed, Step::Barrel, START_NS + 1);
            assert_eq!(barrel[0]["buttons"], u64::from(PEN_BUTTON_MIDDLE_CLICK));
        }
    }

    /// A session that starts on the fallback (the hello raced the tablet's
    /// enumeration) and then learns the host takes a typed pen: the tip's
    /// left button is released through the fallback before the typed pen
    /// takes over, and the mouse is free once the pen is gone.
    #[test]
    fn a_mode_change_under_a_pressed_pen_releases_it_on_its_old_path() {
        let mut deck = Deck::new(PenSendMode::Pointer);
        on_windows(&mut deck, Step::Touch(0.5), START_NS);
        let released = deck.set_mode(PenSendMode::Typed, START_NS + 1);
        assert_eq!(mouse_buttons(&released), [(1, false)]);
        assert!(!deck.runtime.pen_holds_pointer());
        assert!(deck.runtime.input_state().held_buttons().next().is_none());
        // The pen's next sample is the typed pen's, entering anew.
        let next = on_windows(&mut deck, Step::Touch(0.5), START_NS + 2);
        assert_eq!(next[0]["type"], "pen_event");
        assert_eq!(next[0]["coalescable"], false);
        assert!(deck.runtime.pen_holds_pointer());
        assert!(deck.set_mode(PenSendMode::Typed, START_NS + 3).is_empty());
    }

    /// A hovering typed pen when Native tablet takes over: its typed leave
    /// is sent and the mouse is not left locked out for the session.
    #[test]
    fn a_switch_to_native_tablet_under_a_hovering_pen_frees_the_mouse() {
        let mut deck = Deck::new(PenSendMode::Typed);
        on_windows(&mut deck, Step::Hover, START_NS);
        assert!(deck.runtime.pen_holds_pointer());
        let released = deck.set_mode(PenSendMode::NativeTablet, START_NS + 1);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0]["type"], "pen_event");
        assert_eq!(released[0]["in_proximity"], false);
        assert!(!deck.runtime.pen_holds_pointer());
        assert!(!deck.mouse().is_empty());
    }

    /// A Deck that holds the fallback's next sample back (behind a key or
    /// the wheel, to keep their order) claims the pointer for the pen
    /// again; the pen is still the pointer, so the wheel still scrolls
    /// where it is, without moving it.
    #[test]
    fn the_fallbacks_pen_held_back_still_lets_the_wheel_scroll() {
        let mut deck = Deck::new(PenSendMode::Pointer);
        on_windows(&mut deck, Step::Hover, START_NS);
        deck.runtime.set_pen_holds_pointer(true);
        let viewport = deck.runtime.primary_viewport();
        let scrolled = deck
            .runtime
            .pointer_scroll(viewport, (0.9, 0.9), 0, 1, &mut deck.sequence, START_NS + 1)
            .unwrap();
        let kinds: Vec<&str> = scrolled
            .iter()
            .map(RegionInputWireMessage::input_type)
            .collect();
        assert_eq!(kinds, ["region_pointer_scroll"]);
    }

    /// A window's mouse snapshot (every button up) beside a fallback pen
    /// whose tip is down never lifts the pen's button.
    #[test]
    fn a_mouse_snapshot_never_releases_the_fallback_pens_button() {
        let mut deck = Deck::new(PenSendMode::Pointer);
        on_windows(&mut deck, Step::Touch(0.5), START_NS);
        let viewport = deck.runtime.primary_viewport();
        let snapshot = deck
            .runtime
            .pointer_sample(
                viewport,
                (0.9, 0.9),
                &[(1, false), (2, false), (3, false)],
                &mut deck.sequence,
                START_NS + 1,
            )
            .unwrap();
        assert!(snapshot.is_empty(), "{snapshot:?}");
        let lift = on_windows(&mut deck, Step::Lift, START_NS + 2);
        assert_eq!(mouse_buttons(&lift), [(1, false)]);
    }

    #[test]
    fn the_gate_is_one_rule_for_every_deck() {
        assert_eq!(
            PenSendMode::for_session(TabletModeMsg::LocalTermination, true),
            PenSendMode::Typed
        );
        for (active, negotiated) in [
            (TabletModeMsg::LocalTermination, false),
            (TabletModeMsg::DisabledMouseCompat, true),
        ] {
            assert_eq!(
                PenSendMode::for_session(active, negotiated),
                PenSendMode::Pointer
            );
        }
        let native = PenSendMode::for_session(TabletModeMsg::UsbTabletBridge, true);
        assert_eq!(native, PenSendMode::NativeTablet);
        assert!(!native.owns_pointer());
    }
}
