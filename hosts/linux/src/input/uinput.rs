// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use arcen_input::virtual_device::{
    SessionInputIdentity, VirtualInputRole, TILT_UNITS_PER_RADIAN, VIRTUAL_INPUT_VENDOR_ID,
};
use arcen_protocol::messages::{
    KeyEventMsg, MouseButtonMsg, MouseMoveMsg, MouseMoveRelativeMsg, MouseScrollMsg, PenEventMsg,
    PenToolMsg, PointerMotionMode, RegionPenEventMsg, RegionPointerButtonMsg,
    RegionPointerEnterMsg, RegionPointerLeaveMsg, RegionPointerMotionMsg, RegionPointerScrollMsg,
};
use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, BusType, EventType, InputEvent, InputId, KeyCode,
    RelativeAxisCode, UinputAbsSetup,
};

use super::edges::{
    commit_button_edge, mouse_button_code, plan_button_edge, plan_key_edges,
    plan_keyboard_reset_releases, plan_reset_releases, saturating_hi_res_units, LinuxScroll,
    WheelTravel, BTN_EXTRA, BTN_SIDE,
};
use super::keymap::{kernel_safe_key, qt_key_to_evdev, KEY_SYSRQ, LOCK_CODES};
use super::pen::{self, PenToolState};
use super::region_adapter::{RegionInputAdapter, XorgAxisPoint};
use super::{InputError, InputStats};

/// One uinput device whose input a joined console admits only while it is
/// proved to reach the joined desktop alone (`joined_devices::JoinedInputGate`);
/// every other session has no gate.
struct GatedDevice {
    device: VirtualDevice,
    role: VirtualInputRole,
    gate: Option<Arc<super::joined_devices::JoinedInputGate>>,
}

impl GatedDevice {
    const fn new(device: VirtualDevice, role: VirtualInputRole) -> Self {
        Self {
            device,
            role,
            gate: None,
        }
    }

    /// Nothing is written, not even a release, while the gate is shut.
    fn admit(&self) -> Result<(), InputError> {
        match self.gate.as_ref() {
            Some(gate) if !gate.admits(self.role) => {
                gate.count_drop();
                Err(InputError::NotConfined)
            }
            _ => Ok(()),
        }
    }

    fn emit(&mut self, events: &[InputEvent]) -> Result<(), InputError> {
        self.admit()?;
        self.device.emit(events)?;
        Ok(())
    }

    fn device_mut(&mut self) -> Result<&mut VirtualDevice, InputError> {
        self.admit()?;
        Ok(&mut self.device)
    }

    /// Whether this device is confined to a joined console.
    const fn confined(&self) -> bool {
        self.gate.is_some()
    }
}

/// Whether `code` with `held` keys is a virtual-terminal switch an X server
/// performs itself (Ctrl+Alt+F1..F12, `XF86Switch_VT_n`): on a joined
/// console it would put another session in front, and that session's display
/// server would read the devices before the next check.
fn switches_terminal(held: &HashSet<u16>, code: u16) -> bool {
    const CTRL: [u16; 2] = [29, 97];
    const ALT: [u16; 2] = [56, 100];
    let function_key = (59..=68).contains(&code) || code == 87 || code == 88;
    function_key
        && CTRL.iter().any(|key| held.contains(key))
        && ALT.iter().any(|key| held.contains(key))
}

#[cfg(test)]
impl InputController {
    /// Records a held left button and a pen tip down without writing
    /// anything, as a lapse would leave them.
    pub(crate) fn hold_button_and_pen_for_test(&mut self) {
        self.held_buttons.insert(KeyCode::BTN_LEFT.0);
        self.pen_state = PenToolState {
            tool: Some(PenToolMsg::Tip),
            touching: true,
            ..PenToolState::default()
        };
    }

    /// Whether a button and the pen's state are still held.
    pub(crate) fn held_button_and_pen_for_test(&self) -> (bool, bool) {
        (
            !self.held_buttons.is_empty(),
            self.pen_state != PenToolState::default(),
        )
    }
}

pub struct InputController {
    absolute_device: GatedDevice,
    relative_device: GatedDevice,
    // Separate virtual tablet-tool device: Xorg/libinput classify a device by
    // its full capability set, and merging tablet ABS_PRESSURE/BTN_TOOL_PEN
    // capabilities onto the existing absolute-mouse device would make that
    // device advertise (and get treated as) a tablet everywhere the plain
    // mouse pointer is expected. `None` when the probe/create attempt in
    // `new` failed; mouse/keyboard stay fully usable in that case.
    tablet_device: Option<GatedDevice>,
    identity: SessionInputIdentity,
    /// Least device pressure the X server's libinput takes as contact.
    pen_libinput_contact_floor: i32,
    width: u32,
    height: u32,
    region_input: Option<RegionInputAdapter>,
    /// The one output a single-display Deck is shown of a wider desktop
    /// (another product's, never changed): its pointer and pen land there
    /// on the whole screen (`width × height`).
    picture: Option<arcen_outputs::console_layout::ShownOutput>,
    /// The keys the keyboard holds and the locks it sets.
    keyboard: KeyboardState,
    held_buttons: HashSet<u16>,
    /// The one scroll conversion, and the fractions it keeps.
    scroll: LinuxScroll,
    pen_state: PenToolState,
    pen_proximity_timeout: arcen_input::virtual_device::ProximityTimeoutDisarm,
    /// Level 3 pen button edges.
    pen_buttons: arcen_observability::usb_forward::PenButtonLog,
    stats: Arc<InputStats>,
    /// Committed text, typed through this keyboard on the session's own X
    /// server; `None` until attached (or when it could not connect).
    x11_text: Option<Box<super::x11_text::X11Text>>,
    /// The X display (and its authority file and user) committed text was
    /// attached to, kept even when that failed: teardown turns the devices
    /// off there, over a connection of its own (sharing committed text's
    /// lock could hang teardown on a hung server).
    x_target: Option<crate::session::console::SessionDisplay>,
    /// Refuses key presses while the kernel's console would read them.
    console: super::console_guard::ConsoleGuard,
    /// Text results for the Deck: the sender, and the receiver until the
    /// session takes it.
    text_notices: Option<(
        tokio::sync::mpsc::Sender<String>,
        Option<tokio::sync::mpsc::Receiver<String>>,
    )>,
}

struct PenInjection {
    axes: pen::PenAxes,
    edges: Vec<(u16, bool)>,
    new_state: PenToolState,
    pressure: f32,
    tilt_x_degrees: f32,
    tilt_y_degrees: f32,
    tool: PenToolMsg,
    in_proximity: bool,
    touching: bool,
    sequence: u64,
    source: &'static str,
}

impl InputController {
    /// Creates the uinput device.
    ///
    /// `width × height` sets the fixed ABS axis range and must match the X11
    /// raster. ViewPortIn changes only capture scaling; pointer coordinates
    /// stay normalized across this fixed X screen.
    ///
    /// Every device is named for `identity`, the session whose dedicated X
    /// server admits only devices carrying that name
    /// ([`SessionInputIdentity::xorg_input_classes`]). The kernel still offers
    /// these devices to every X server on the seat; their name is what keeps
    /// them out of other sessions.
    pub fn new(
        width: u32,
        height: u32,
        region_input: Option<RegionInputAdapter>,
        identity: SessionInputIdentity,
    ) -> Result<(Self, Arc<InputStats>), InputError> {
        if width == 0 || height == 0 {
            return Err(InputError::InvalidGeometry(width, height));
        }
        if let Some(adapter) = region_input.as_ref() {
            let (region_width, region_height) = adapter.raster_size();
            if (region_width, region_height) != (width, height) {
                return Err(InputError::InvalidGeometry(region_width, region_height));
            }
        }
        let mut keys = AttributeSet::<KeyCode>::new();
        for code in 1..=248u16 {
            keys.insert(KeyCode(code));
        }
        // Back and forward are the standard mouse side buttons, offered in
        // the hello (`accepted_mouse_buttons`) only because they are here.
        for code in [
            KeyCode::BTN_LEFT,
            KeyCode::BTN_RIGHT,
            KeyCode::BTN_MIDDLE,
            KeyCode(BTN_SIDE),
            KeyCode(BTN_EXTRA),
        ] {
            keys.insert(code);
        }
        let scroll_axes = AttributeSet::from_iter([
            RelativeAxisCode::REL_WHEEL,
            RelativeAxisCode::REL_HWHEEL,
            RelativeAxisCode::REL_WHEEL_HI_RES,
            RelativeAxisCode::REL_HWHEEL_HI_RES,
        ]);
        let x_axis = UinputAbsSetup::new(
            AbsoluteAxisCode::ABS_X,
            AbsInfo::new(0, 0, width.saturating_sub(1) as i32, 0, 0, 1),
        );
        let y_axis = UinputAbsSetup::new(
            AbsoluteAxisCode::ABS_Y,
            AbsInfo::new(0, 0, height.saturating_sub(1) as i32, 0, 0, 1),
        );
        // Xorg's libinput driver initializes a device advertising REL_X/Y as
        // relative and then discards ABS_X/Y events from it. Keep absolute and
        // relative motion on distinct kernel devices.
        let absolute_name = identity.device_name(VirtualInputRole::Absolute);
        let absolute_device = session_device_builder(VirtualInputRole::Absolute, &absolute_name)?
            .with_keys(&keys)?
            .with_absolute_axis(&x_axis)?
            .with_absolute_axis(&y_axis)?
            .with_relative_axes(&scroll_axes)?
            .build()?;
        let pointer_buttons =
            AttributeSet::from_iter([KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE]);
        let relative_axes =
            AttributeSet::from_iter([RelativeAxisCode::REL_X, RelativeAxisCode::REL_Y]);
        let relative_name = identity.device_name(VirtualInputRole::Relative);
        let relative_device = session_device_builder(VirtualInputRole::Relative, &relative_name)?
            .with_keys(&pointer_buttons)?
            .with_relative_axes(&relative_axes)?
            .build()?;
        // Probed/created here (before `ServerHello` is ever built) so the
        // host can advertise only the pen capability truth this process
        // actually established. A tablet-tool creation failure is logged and
        // downgraded to `tablet_device: None` rather than propagated: mouse
        // and keyboard must stay available even when the pen backend is not.
        let uinput_node_exists = std::path::Path::new("/dev/uinput").exists();
        let tablet_device = match build_tablet_device(width, height, identity) {
            Ok(device) => {
                tracing::info!(
                    target: "input",
                    "pen/tablet uinput device created; pen input available for this session",
                );
                Some(device)
            }
            Err(error) => {
                // Log with enough detail to diagnose the common failure modes
                // (missing uinput kernel module, insufficient /dev/uinput
                // permissions, device-node creation limit reached). The host
                // will advertise pen = Unavailable in ServerHello so the client
                // knows typed pen is not available on this session.
                //
                // Extract the OS error kind from `error` itself rather than
                // calling `last_os_error()` — the errno register may already
                // have been overwritten by the time the tracing macro fires.
                let io_kind = if let InputError::Io(ref io_err) = error {
                    Some(io_err.kind())
                } else {
                    None
                };
                tracing::warn!(
                    target: "input",
                    error = %error,
                    error_kind = ?io_kind,
                    uinput_node_exists,
                    suggestion = if uinput_node_exists {
                        "check that the pier process has write permission on /dev/uinput \
                         (ls -la /dev/uinput) and the uinput kernel module is loaded \
                         (lsmod | grep uinput)"
                    } else {
                        "the /dev/uinput device node does not exist; load the kernel module \
                         with 'modprobe uinput' and verify with 'ls /dev/uinput'"
                    },
                    "pen/tablet uinput device unavailable; pen input disabled, \
                     mouse/keyboard remain active"
                );
                None
            }
        };
        let stats = Arc::new(InputStats::default());
        Ok((
            Self {
                absolute_device: GatedDevice::new(absolute_device, VirtualInputRole::Absolute),
                relative_device: GatedDevice::new(relative_device, VirtualInputRole::Relative),
                tablet_device: tablet_device
                    .map(|device| GatedDevice::new(device, VirtualInputRole::TabletPen)),
                identity,
                pen_libinput_contact_floor: pen::XORG_TABLET_CONTACT_FLOOR,
                width,
                height,
                region_input,
                picture: None,
                keyboard: KeyboardState::default(),
                held_buttons: HashSet::new(),
                scroll: LinuxScroll::default(),
                pen_state: PenToolState::default(),
                pen_proximity_timeout: Default::default(),
                pen_buttons: arcen_observability::usb_forward::PenButtonLog::new(
                    arcen_usb_bridge::forward_trace::ForwardSide::Pier,
                    "uinput",
                ),
                stats: stats.clone(),
                x11_text: None,
                x_target: None,
                console: super::console_guard::ConsoleGuard::default(),
                text_notices: None,
            },
            stats,
        ))
    }

    /// Whether the Deck holds either Control key.
    #[must_use]
    pub fn control_held(&self) -> bool {
        super::edges::control_held(&self.keyboard.held)
    }

    pub fn key_event(&mut self, message: &KeyEventMsg) -> Result<(), InputError> {
        self.stats.note_caps_lock(message.caps_lock_on);
        // A joined console's keyboard that is not proved confined takes
        // nothing, and its held keys stay as the device has them.
        self.absolute_device.admit()?;
        // A release message too: its modifier bits and lock states can
        // press Control, Shift or a lock key.
        if !self.admit_keys()? {
            return Ok(());
        }
        let code = qt_key_to_evdev(message.scan_code, message.modifiers);
        self.sync_lock_states(message, code)?;
        let Some(code) = code else {
            self.stats.unmapped_keys.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        };
        let code = kernel_safe_key(code);
        if message.pressed {
            // F13-F24 type F13-F24, not the stock keymap's XF86Tools...
            if let Some(text) = self.x11_text.as_mut() {
                if let Err(error) = text.pin_function_key(code) {
                    tracing::debug!(target: "input", %error, code, "function key keysym not set");
                }
            }
        }
        // Held keys change only once the device has the edges, so a later
        // release covers exactly what it holds.
        let mut held = self.keyboard.held.clone();
        let edges = plan_key_edges(&mut held, code, message.pressed, message.modifiers);
        if message.pressed && self.absolute_device.confined() && switches_terminal(&held, code) {
            tracing::warn!(
                target: "input",
                code,
                "a terminal switch (Ctrl+Alt+F-key) is not passed to a joined console"
            );
            return Ok(());
        }
        // A lock key's press toggles its lock on the X server (Caps Lock
        // off takes effect only on the release).
        let toggled = edges
            .contains(&(code, true))
            .then(|| LOCK_CODES.iter().position(|lock| *lock == code))
            .flatten();
        if !edges.is_empty() {
            let events: Vec<InputEvent> = edges
                .into_iter()
                .filter(|(edge_code, _)| *edge_code != KEY_SYSRQ)
                .map(|(edge_code, pressed)| {
                    InputEvent::new(EventType::KEY.0, edge_code, i32::from(pressed))
                })
                .collect();
            self.absolute_device.emit(&events)?;
        }
        let now = std::time::Instant::now();
        if let Some(index) = toggled {
            self.keyboard.locks[index] = !self.keyboard.locks[index];
            if index == 0 {
                self.keyboard.caps.wrote(now, self.keyboard.locks[0]);
            }
        }
        let caps_was_held = self.keyboard.caps_held();
        self.keyboard.held = held;
        self.keyboard.after_release(caps_was_held, now);
        self.stats.key_events.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Whether key input may reach the keyboard now: not while the
    /// foreground virtual terminal reads kernel keyboards
    /// ([`super::console_guard`]). When refusing starts, every held key is
    /// let go once, so no modifier stays held in the console's shift state.
    fn admit_keys(&mut self) -> Result<bool, InputError> {
        let was_refusing = self.console.refusing();
        if self.console.admit() {
            return Ok(true);
        }
        self.stats.console_refused.fetch_add(1, Ordering::Relaxed);
        // Once when refusing starts, and again while keys a refused release
        // left held remain.
        if !was_refusing || !self.keyboard.held.is_empty() {
            self.reset_keyboard_held()?;
        }
        Ok(false)
    }

    /// Releases only keyboard keys/modifiers.
    ///
    /// `key_reset_modifiers` is a keyboard protocol edge. It must not clear
    /// mouse buttons, pen state, or region pointer focus while the pointer is
    /// crossing native Deck windows.
    pub fn reset_keyboard_held(&mut self) -> Result<(), InputError> {
        let device = &mut self.absolute_device;
        self.keyboard.release_all(
            plan_keyboard_reset_releases,
            |events| device.emit(events),
            std::time::Instant::now(),
        )?;
        self.stats.resets.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Releases all keyboard, pointer, and pen state during full teardown.
    pub fn reset_held(&mut self) -> Result<(), InputError> {
        let device = &mut self.absolute_device;
        let buttons = &self.held_buttons;
        self.keyboard.release_all(
            |held| plan_reset_releases(held, buttons),
            |events| device.emit(events),
            std::time::Instant::now(),
        )?;
        self.held_buttons.clear();
        self.scroll.clear();
        if let Some(region_input) = self.region_input.as_mut() {
            let _ = region_input.release_all();
        }
        self.reset_pen_held()?;
        self.stats.resets.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Releases every held tablet-tool bit (proximity/touch/buttons) on the
    /// separate pen device, if one was created. Idempotent: a no-op when
    /// nothing is currently held or the pen backend is unavailable.
    pub(crate) fn reset_pen_held(&mut self) -> Result<(), InputError> {
        let codes = self.pen_state.held_codes();
        if let Some(tablet_device) = self.tablet_device.as_mut() {
            if !codes.is_empty() {
                let events: Vec<InputEvent> = codes
                    .into_iter()
                    .map(|code| InputEvent::new(EventType::KEY.0, code, 0))
                    .collect();
                tablet_device.emit(&events)?;
            }
        }
        self.pen_state = PenToolState::default();
        Ok(())
    }

    pub fn mouse_move(&mut self, message: &MouseMoveMsg) -> Result<(), InputError> {
        self.absolute_device
            .emit(&self.position_events(message.x, message.y))?;
        self.stats.mouse_moves.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn mouse_move_relative(
        &mut self,
        message: &MouseMoveRelativeMsg,
    ) -> Result<(), InputError> {
        self.relative_device
            .emit(&relative_motion_events(message.dx, message.dy))?;
        self.stats.mouse_moves.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn mouse_button(&mut self, message: &MouseButtonMsg) -> Result<(), InputError> {
        let code = mouse_button_code(message.button)?;
        let mut events = if prepends_absolute_position(message.motion_mode) {
            self.position_events(message.x, message.y).to_vec()
        } else {
            Vec::with_capacity(1)
        };
        let edge = plan_button_edge(&self.held_buttons, code, message.pressed);
        if let Some((edge_code, pressed)) = edge {
            events.push(InputEvent::new(
                EventType::KEY.0,
                edge_code,
                i32::from(pressed),
            ));
        }
        self.absolute_device.emit(&events)?;
        if let Some((edge_code, pressed)) = edge {
            commit_button_edge(&mut self.held_buttons, edge_code, pressed);
        }
        self.stats.mouse_buttons.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn mouse_scroll(&mut self, message: &MouseScrollMsg) -> Result<(), InputError> {
        let travel = self.scroll.single(message)?;
        let position = prepends_absolute_position(message.motion_mode)
            .then(|| self.position_events(message.x, message.y));
        let events = scroll_events(position, &travel);
        if events.is_empty() {
            // A phase-only or sub-unit sample moves nothing, and warps
            // nothing.
            return Ok(());
        }
        self.absolute_device.emit(&events)?;
        self.stats.scroll_events.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn region_pointer_enter(
        &mut self,
        message: &RegionPointerEnterMsg,
    ) -> Result<(), InputError> {
        let point = self
            .region_input
            .as_mut()
            .ok_or(InputError::RegionUnavailable)?
            .pointer_enter(message)?;
        self.scroll.clear();
        self.absolute_device.emit(&axis_position_events(point))?;
        self.stats.mouse_moves.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn region_pointer_leave(
        &mut self,
        message: &RegionPointerLeaveMsg,
    ) -> Result<(), InputError> {
        let point = self
            .region_input
            .as_mut()
            .ok_or(InputError::RegionUnavailable)?
            .pointer_leave(message)?;
        self.scroll.clear();
        self.absolute_device.emit(&axis_position_events(point))?;
        self.stats.mouse_moves.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn region_pointer_motion(
        &mut self,
        message: &RegionPointerMotionMsg,
    ) -> Result<(), InputError> {
        let point = self
            .region_input
            .as_mut()
            .ok_or(InputError::RegionUnavailable)?
            .pointer_motion(message)?;
        self.absolute_device.emit(&axis_position_events(point))?;
        self.stats.mouse_moves.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn region_pointer_button(
        &mut self,
        message: &RegionPointerButtonMsg,
    ) -> Result<(), InputError> {
        let code = mouse_button_code(message.button)?;
        let mapped = self
            .region_input
            .as_mut()
            .ok_or(InputError::RegionUnavailable)?
            .pointer_button(message)?;
        let edge = plan_button_edge(&self.held_buttons, code, mapped.pressed);
        let mut events = axis_position_events(mapped.position).to_vec();
        if let Some((edge_code, pressed)) = edge {
            events.push(InputEvent::new(
                EventType::KEY.0,
                edge_code,
                i32::from(pressed),
            ));
        }
        self.absolute_device.emit(&events)?;
        if let Some((edge_code, pressed)) = edge {
            commit_button_edge(&mut self.held_buttons, edge_code, pressed);
        }
        self.stats.mouse_buttons.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn region_pointer_scroll(
        &mut self,
        message: &RegionPointerScrollMsg,
    ) -> Result<(), InputError> {
        let mapped = self
            .region_input
            .as_mut()
            .ok_or(InputError::RegionUnavailable)?
            .pointer_scroll(message)?;
        let travel =
            self.scroll
                .region(mapped.unit, mapped.phase, mapped.delta_x, mapped.delta_y)?;
        let events = scroll_events(Some(axis_position_events(mapped.position)), &travel);
        if events.is_empty() {
            return Ok(());
        }
        self.absolute_device.emit(&events)?;
        self.stats.scroll_events.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Injects one validated `PenEventMsg` sample on the tablet-tool uinput
    /// device, or, when that device could not be created, as cursor motion
    /// and clicks on the absolute-pointer device.
    ///
    /// # Device routing rationale
    ///
    /// xf86-input-libinput puts the tablet device itself on the master
    /// keyboard, and gives each tool that comes into proximity its own slave
    /// *pointer* (`"<device> Pen (0)"` in `xinput list`). That tool device
    /// moves the cursor and presses button 1 for the tip, so the pen needs no
    /// other device: an application sees one pen, whose pointer events carry
    /// pressure and tilt from the first contact on.
    ///
    /// The pen used to move the cursor and click through the absolute mouse
    /// as well, with the tablet device only adding XI2 valuators. Every pen
    /// sample then reached X clients twice, from two source devices: Firefox
    /// started each stroke with a `mouse` pointerdown, flipped the pointer
    /// type and id between `mouse` and `pen` inside a stroke, and a page that
    /// ends a stroke on `pointerleave` lost ink (real-screen evidence on a
    /// stylus test page, Xorg/GNOME 40). The absolute device remains the
    /// fallback when no tablet device exists.
    ///
    /// Callers must call `PenEventMsg::validate()` and advance the shared
    /// input sequence tracker before calling this.
    pub fn pen_event(&mut self, message: &PenEventMsg) -> Result<(), InputError> {
        self.pen_buttons.observe(
            message.buttons,
            message.touching,
            message.tool == PenToolMsg::Eraser,
        );
        let placed;
        let message = match self.picture.as_ref() {
            Some(output) => {
                let (x, y) = output.screen_point(message.x, message.y, (self.width, self.height));
                placed = PenEventMsg {
                    x,
                    y,
                    ..message.clone()
                };
                &placed
            }
            None => message,
        };
        let axes = pen::PenAxes::from_event(
            message,
            self.width,
            self.height,
            self.pen_libinput_contact_floor,
        );
        let (edges, new_state) = pen::plan_pen_edges(self.pen_state, message);
        self.inject_pen(PenInjection {
            axes,
            edges,
            new_state,
            pressure: message.pressure,
            tilt_x_degrees: message.tilt_x_degrees,
            tilt_y_degrees: message.tilt_y_degrees,
            tool: message.tool,
            in_proximity: message.in_proximity,
            touching: message.touching,
            sequence: message.sequence,
            source: "legacy",
        })
    }

    pub fn region_pen_event(&mut self, message: &RegionPenEventMsg) -> Result<(), InputError> {
        let mapped = self
            .region_input
            .as_mut()
            .ok_or(InputError::RegionUnavailable)?
            .pen(message)?;
        let axes = pen::PenAxes::from_region_sample(
            &mapped.sample,
            mapped.position.x,
            mapped.position.y,
            self.pen_libinput_contact_floor,
        );
        self.pen_buttons.observe(
            mapped.sample.buttons,
            mapped.sample.touching,
            mapped.sample.tool == arcen_input::PenTool::Eraser,
        );
        let (edges, new_state) = pen::plan_region_pen_edges(self.pen_state, &mapped.sample);
        self.inject_pen(PenInjection {
            axes,
            edges,
            new_state,
            pressure: mapped.sample.pressure,
            tilt_x_degrees: mapped.sample.tilt_x_degrees,
            tilt_y_degrees: mapped.sample.tilt_y_degrees,
            tool: pen::wire_pen_tool(mapped.sample.tool),
            in_proximity: mapped.sample.in_proximity,
            touching: mapped.sample.touching,
            sequence: message.metadata.sequence,
            source: "region",
        })
    }

    fn inject_pen(&mut self, injection: PenInjection) -> Result<(), InputError> {
        let PenInjection {
            axes,
            edges,
            new_state,
            pressure,
            tilt_x_degrees,
            tilt_y_degrees,
            tool,
            in_proximity,
            touching,
            sequence,
            source,
        } = injection;
        // Level 3 diagnostic: log every raw injection for E2E tracing and
        // new-device bring-up. Gated at trace level to avoid 100 Hz log spam
        // in normal operation; enable with ARCEN_LOG=input=trace.
        tracing::trace!(
            target: "input",
            x_px = axes.x,
            y_px = axes.y,
            pressure,
            tilt_x = tilt_x_degrees,
            tilt_y = tilt_y_degrees,
            in_proximity,
            touching,
            tool = ?tool,
            seq = sequence,
            source,
            edges = edges.len(),
            "pen_inject: tablet device (absolute pointer device only without one)"
        );

        // ── Fallback without a tablet device: cursor + click via the
        // ABSOLUTE pointer device (the pen as a mouse, no pressure).
        let mut abs_events: Vec<InputEvent> = Vec::new();
        let pen_as_mouse = self.tablet_device.is_none();
        if pen_as_mouse && in_proximity {
            // Keep the cursor at the pen position while the pen is in range.
            abs_events.push(InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_X.0,
                axes.x,
            ));
            abs_events.push(InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_Y.0,
                axes.y,
            ));
        }
        // Map pen-tool state transitions to pointer buttons on the absolute
        // device.  BTN_TOOL_PEN/RUBBER do not have a mouse equivalent (they
        // are proximity markers, not clickable buttons) and are skipped here;
        // they are still sent to the tablet-tool device below.
        for &(code, pressed) in edges.iter().filter(|_| pen_as_mouse) {
            let mouse_btn = match code {
                pen::BTN_TOUCH => Some(KeyCode::BTN_LEFT.0), // tip contact → left click
                pen::BTN_STYLUS => Some(KeyCode::BTN_MIDDLE.0), // middle click, as a tablet
                pen::BTN_STYLUS2 => Some(KeyCode::BTN_RIGHT.0), // right click, as a tablet
                _ => None,
            };
            if let Some(btn) = mouse_btn {
                abs_events.push(InputEvent::new(EventType::KEY.0, btn, i32::from(pressed)));
                // Mirror into held_buttons so reset_held() releases these if
                // the session drops while a pen button is down.
                commit_button_edge(&mut self.held_buttons, btn, pressed);
            }
        }
        if !abs_events.is_empty() {
            self.absolute_device.emit(&abs_events)?;
        }

        // ── The pen: proximity, tip, barrel buttons, position, pressure and
        // tilt on the tablet-tool device, whose tool pointer moves the cursor.
        if let Some(tablet_device) = self.tablet_device.as_mut() {
            if self
                .pen_proximity_timeout
                .needs_prelude(self.pen_state.tool.is_some(), in_proximity)
            {
                if let Ok(device) = tablet_device.device_mut() {
                    let _ = super::seat_pen::emit_proximity_prelude(device, axes.x, axes.y);
                }
            }
            let mut tab_events: Vec<InputEvent> = edges
                .iter()
                .map(|&(code, pressed)| InputEvent::new(EventType::KEY.0, code, i32::from(pressed)))
                .collect();
            tab_events.push(InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_X.0,
                axes.x,
            ));
            tab_events.push(InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_Y.0,
                axes.y,
            ));
            tab_events.push(InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_PRESSURE.0,
                axes.pressure,
            ));
            tab_events.push(InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_TILT_X.0,
                axes.tilt_x,
            ));
            tab_events.push(InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_TILT_Y.0,
                axes.tilt_y,
            ));
            tablet_device.emit(&tab_events)?;
        }

        // Log proximity transitions only (not every event) to confirm the
        // full E2E path without log spam at 100+ Hz pen sample rate.
        let was_in_proximity = self.pen_state.tool.is_some();
        let now_in_proximity = new_state.tool.is_some();
        if !was_in_proximity && now_in_proximity {
            tracing::debug!(
                target: "input",
                "pen entered proximity"
            );
        } else if was_in_proximity && !now_in_proximity {
            tracing::debug!(target: "input", "pen left proximity");
        }
        self.pen_state = new_state;
        self.stats.pen_events.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// The kernel nodes of the tablet-tool device (`eventN`, and `mouseN`
    /// when `mousedev` took it); `None` without the device.
    pub fn tablet_nodes(
        &mut self,
    ) -> Option<std::io::Result<Vec<super::joined_devices::DeviceNode>>> {
        self.device_nodes(VirtualInputRole::TabletPen)
    }

    /// The kernel nodes of the device for `role`; `None` when it does not
    /// exist (only the tablet-tool device can be missing).
    pub fn device_nodes(
        &mut self,
        role: VirtualInputRole,
    ) -> Option<std::io::Result<Vec<super::joined_devices::DeviceNode>>> {
        let device = match role {
            VirtualInputRole::Absolute => &mut self.absolute_device,
            VirtualInputRole::Relative => &mut self.relative_device,
            VirtualInputRole::TabletPen => self.tablet_device.as_mut()?,
        };
        Some(
            device
                .device
                .get_syspath()
                .and_then(|syspath| super::joined_devices::device_nodes(&syspath)),
        )
    }

    /// Admits every device's input only through `gate` from now on (a
    /// joined console; see `joined_devices::JoinedInputGate`).
    pub fn confine(&mut self, gate: &Arc<super::joined_devices::JoinedInputGate>) {
        self.absolute_device.gate = Some(Arc::clone(gate));
        self.relative_device.gate = Some(Arc::clone(gate));
        if let Some(device) = self.tablet_device.as_mut() {
            device.gate = Some(Arc::clone(gate));
        }
        // A joined console's X server reads no Arcen libinput quirk.
        self.pen_libinput_contact_floor =
            arcen_input::virtual_device::x_server_contact_floor(true, pen::PRESSURE_MAX);
    }

    /// Whether a real tablet-tool device can deliver the advertised pen axes.
    /// Mouse compatibility without that device does not establish pen support.
    #[must_use]
    pub const fn pen_available(&self) -> bool {
        self.tablet_device.is_some()
    }

    /// Destroys the virtual tablet-tool device so a bridged physical tablet is
    /// the only tablet on the seat. Returns whether a device was released.
    ///
    /// Hard USB attaches the operator's real pen tablet to this host, where
    /// the kernel's HID driver for it (`hid-generic`, `hid-uclogic`, `wacom`,
    /// ...) claims it and Xorg loads a tablet input driver for its pen,
    /// eraser and pad nodes. `Arcen Virtual Tablet Pen` is then a *second*
    /// tablet on the same seat, advertising tablet-tool capabilities it will
    /// never emit — in Hard USB the typed pen path is dead by construction,
    /// because capturing the device removes it from macOS and AppKit stops
    /// producing the events that feed [`Self::pen_event`].
    ///
    /// The device cannot simply be left unbuilt instead. `InputController` is
    /// constructed before the client's requested tablet mode is negotiated,
    /// and the same device backs the typed path that negotiation may still
    /// fall back to, so releasing it once the mode resolves is the only
    /// ordering that keeps both modes honest.
    ///
    /// Idempotent, and deliberately does not touch the absolute or relative
    /// pointer devices: mouse and keyboard stay live in every tablet mode.
    pub fn release_tablet_device(&mut self) -> bool {
        if self.tablet_device.is_none() {
            return false;
        }
        // Held proximity/touch/button bits must be dropped *through* the
        // device, before it goes away — a destroyed device cannot retract
        // them, and Xorg would keep the stale press for the seat's lifetime.
        if let Err(error) = self.reset_pen_held() {
            tracing::warn!(
                target: "input",
                error = %error,
                "failed to release held pen state before destroying the virtual tablet device"
            );
            // Destroying the device releases what it held to its readers.
            self.pen_state = PenToolState::default();
        }
        // Dropping `VirtualDevice` closes its `/dev/uinput` file descriptor,
        // and that close is what destroys the kernel device and makes udev and
        // Xorg drop the node.
        self.tablet_device = None;
        true
    }

    /// Makes the tablet-tool device anew after [`Self::release_tablet_device`],
    /// behind the gate the other devices pass: a joined console's pen is
    /// admitted only once its own proof holds.
    pub fn restore_tablet_device(&mut self) -> Result<(), InputError> {
        let device = build_tablet_device(self.width, self.height, self.identity)?;
        let mut device = GatedDevice::new(device, VirtualInputRole::TabletPen);
        device.gate.clone_from(&self.absolute_device.gate);
        self.tablet_device = Some(device);
        self.pen_proximity_timeout = Default::default();
        Ok(())
    }

    /// Whether this attachment owns the shared region-to-Xorg adapter.
    ///
    /// This is runtime truth used by `ServerHello` and by the control
    /// dispatcher: only committed Match My Layout sessions construct it.
    #[must_use]
    pub const fn region_input_available(&self) -> bool {
        self.region_input.is_some()
    }

    /// Connects committed text to the session's X server (`target`, opened
    /// through the proving connector), so the hello can offer it.
    ///
    /// # Errors
    ///
    /// When the X server cannot be reached; the session then types key
    /// positions only, as before.
    pub(crate) fn attach_x11_text(
        &mut self,
        target: crate::session::console::SessionDisplay,
    ) -> Result<(), String> {
        let (sender, receiver) = tokio::sync::mpsc::channel(32);
        let target = self.x_target.insert(target);
        let text = super::x11_text::X11Text::connect(target, sender.clone())?;
        // The X server's Caps Lock outlives a connection (a reattached
        // desktop, a joined console's desk): start from it, not from off.
        if let Some(sample) = text.caps_sample() {
            self.keyboard.locks[0] = sample.lock_on;
        }
        self.x11_text = Some(Box::new(text));
        self.text_notices = Some((sender, Some(receiver)));
        Ok(())
    }

    /// Whether this session types committed text (any character).
    #[must_use]
    pub const fn text_available(&self) -> bool {
        self.x11_text.is_some()
    }

    /// The Deck-bound text results, once.
    pub fn take_text_notices(&mut self) -> Option<tokio::sync::mpsc::Receiver<String>> {
        self.text_notices
            .as_mut()
            .and_then(|(_, receiver)| receiver.take())
    }

    /// Types committed text on the session's X server through this
    /// keyboard. Never logs the text.
    ///
    /// # Errors
    ///
    /// [`InputError::TextUnavailable`] without an X connection or when it
    /// fails.
    pub fn text_commit(
        &mut self,
        message: &arcen_protocol::messages::TextCommitMsg,
    ) -> Result<(), InputError> {
        use arcen_protocol::messages::{TextCommitResultMsg, TextRefusalReason};
        self.stats.note_text_commit();
        if self.x11_text.is_none() || message.validate().is_err() {
            return Err(InputError::TextUnavailable);
        }
        // Refused before typing starts: a shut gate is not an X server that
        // went away, so committed text stays available.
        self.absolute_device.admit()?;
        if !self.admit_keys()? {
            return Ok(());
        }
        let Some(text) = self.x11_text.as_mut() else {
            return Err(InputError::TextUnavailable);
        };
        let keys_held = !self.keyboard.held.is_empty();
        let device = &mut self.absolute_device;
        let stats = &self.stats;
        // Keys this commit pressed and has not let go yet, and whether an
        // edge was refused: a joined console's gate can shut, or someone at
        // the desk can switch to a text console, while a long commit is
        // typed. The console is read at every press, not once per commit.
        let mut keys = CommitKeys::new(&mut self.console, |(code, pressed)| {
            device.emit(&[InputEvent::new(EventType::KEY.0, code, i32::from(pressed))])
        });
        let mut emit = |edge: super::x11_text::KeyEdge| {
            keys.edge(edge, super::console_guard::console_keyboard)
        };
        let typed = text.type_text(&message.text, keys_held, &mut emit);
        // The console in front reads keyboards now, and its shift state is
        // shared by every keyboard: let go at once what the commit holds,
        // never leave a Shift or AltGr held for the desk.
        if keys.console_refused {
            keys.release_down();
        }
        let CommitKeys {
            down,
            refused,
            console_refused,
            caps_presses,
            ..
        } = keys;
        if console_refused {
            stats.console_refused.fetch_add(1, Ordering::Relaxed);
        }
        let interrupted = typed.is_err() && refused;
        // A Caps Lock the commit turned off and could not turn on again is
        // known as off, so the next key event's lock states set it.
        let keyboard = &mut self.keyboard;
        keyboard.locks[0] = caps_after_commit(keyboard.locks[0], caps_presses, interrupted);
        if caps_presses > 0 {
            keyboard
                .caps
                .wrote(std::time::Instant::now(), keyboard.locks[0]);
        }
        if interrupted {
            // Not an X server that went away: committed text stays. A key the
            // commit could not let go (a shut gate) is released with the rest
            // once input resumes (a Caps Lock among them restarts the settle
            // window then).
            keyboard.held.extend(down);
            if console_refused {
                // Refusing started inside the commit: every key the Deck
                // holds is let go now, as when refusing starts between key
                // messages (`admit_keys`).
                let _ = self.reset_keyboard_held();
            }
            return Err(InputError::NotConfined);
        }
        let report = match typed {
            Ok(report) => report,
            Err(error) => {
                tracing::warn!(target: "input", %error, "committed text not typed: X server");
                self.x11_text = None;
                return Err(InputError::TextUnavailable);
            }
        };
        tracing::debug!(
            target: "input",
            sequence = message.sequence,
            by_key = report.by_key,
            borrowed = report.borrowed,
            refused = report.refused,
            keys_held,
            "text_commit"
        );
        if report.refused > 0 {
            if let Some((sender, _)) = &self.text_notices {
                let notice = TextCommitResultMsg {
                    sequence: message.sequence,
                    delivered_chars: report.by_key + report.borrowed,
                    refused_chars: report.refused,
                    reason: TextRefusalReason::NotInSessionLayout,
                    ..TextCommitResultMsg::default()
                };
                if let Ok(json) = serde_json::to_string(&notice) {
                    let _ = sender.try_send(json);
                }
            }
        }
        Ok(())
    }

    /// Sets the X server's locks to the states the Deck gives with a key
    /// event before the key (`code`) is typed. A lock key's own event does
    /// not set its lock first: the key toggles it, and the Deck states the
    /// state after its own toggle, so setting it first would toggle it
    /// twice. The next key event sets it if the two still differ.
    fn sync_lock_states(
        &mut self,
        message: &KeyEventMsg,
        code: Option<u16>,
    ) -> Result<(), InputError> {
        let cache = self.x11_text.as_ref().map(|text| text.caps_sample());
        let device = &mut self.absolute_device;
        self.keyboard.sync_locks(
            cache,
            [
                message.caps_lock_on,
                message.num_lock_on,
                message.scroll_lock_on,
            ],
            code,
            |events| device.emit(events),
            std::time::Instant::now(),
        )
    }

    /// Whether this connection sets the X server's Caps Lock from key events
    /// (`input_capabilities.lock_states`): only with the committed-text
    /// connection, whose watcher reads the Lock, while the session's Caps
    /// Lock key types `Caps_Lock`.
    #[must_use]
    pub fn lock_states_available(&self) -> bool {
        self.keyboard.caps.on()
            && self
                .x11_text
                .as_ref()
                .and_then(|text| text.caps_sample())
                .is_some_and(|sample| sample.caps_key)
    }

    /// Shows a single-display Deck only `output` of the whole screen (see
    /// [`Self::picture`]); `None` maps the Deck's picture to the screen.
    pub fn set_picture(&mut self, output: Option<arcen_outputs::console_layout::ShownOutput>) {
        self.picture = output;
        self.scroll.clear();
    }

    fn position_events(&self, x: f64, y: f64) -> [InputEvent; 2] {
        let (x, y) = self.picture.as_ref().map_or((x, y), |output| {
            output.screen_point(x, y, (self.width, self.height))
        });
        [
            InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_X.0,
                pen::normalized_axis(x, self.width),
            ),
            InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_Y.0,
                pen::normalized_axis(y, self.height),
            ),
        ]
    }
}

/// The uinput keyboard's state apart from its device: the keys it holds,
/// the locks it believes the X server has, and its Caps Lock sync. Every
/// edge goes out through the caller's `emit`.
#[derive(Debug, Default)]
struct KeyboardState {
    held: HashSet<u16>,
    locks: [bool; 3],
    caps: CapsSync,
}

impl KeyboardState {
    /// Whether the Caps Lock key is held.
    fn caps_held(&self) -> bool {
        self.held.contains(&LOCK_CODES[0])
    }

    /// After keys were let go: a Caps Lock that was held (`caps_was_held`)
    /// and no longer is restarts the settle window, since X turns Caps Lock
    /// off only on its release. Every path that releases keys calls this.
    fn after_release(&mut self, caps_was_held: bool, now: std::time::Instant) {
        if caps_was_held && !self.caps_held() {
            self.caps.wrote(now, self.locks[0]);
        }
    }

    /// Lets go of what `plan` says of the held keys (a keyboard reset, a
    /// full teardown) and forgets them all.
    fn release_all(
        &mut self,
        plan: impl FnOnce(&HashSet<u16>) -> Vec<u16>,
        emit: impl FnOnce(&[InputEvent]) -> Result<(), InputError>,
        now: std::time::Instant,
    ) -> Result<(), InputError> {
        let caps_was_held = self.caps_held();
        let codes = plan(&self.held);
        if !codes.is_empty() {
            let events: Vec<InputEvent> = codes
                .into_iter()
                .map(|code| InputEvent::new(EventType::KEY.0, code, 0))
                .collect();
            emit(&events)?;
        }
        self.held.clear();
        self.after_release(caps_was_held, now);
        Ok(())
    }

    /// Sets the locks to the `requested` states before the key `code` is
    /// typed. With the committed-text watcher (`cache`), Caps Lock follows
    /// the X server's last reading, never waiting for the X server here
    /// (the desk may have pressed it), and is set only while the session's
    /// Caps Lock key provably sets it.
    fn sync_locks(
        &mut self,
        cache: Option<Option<super::x11_text::CapsSample>>,
        mut requested: [Option<bool>; 3],
        code: Option<u16>,
        mut emit: impl FnMut(&[InputEvent]) -> Result<(), InputError>,
        now: std::time::Instant,
    ) -> Result<(), InputError> {
        if let Some(sample) = cache {
            let held = self.caps_held();
            if let Some(on) = self.caps.observe(sample, held) {
                self.locks[0] = on;
            }
            if !self.caps.on() {
                requested[0] = None;
            }
        }
        for index in lock_toggles(self.locks, requested, code) {
            emit(&[InputEvent::new(EventType::KEY.0, LOCK_CODES[index], 1)])?;
            emit(&[InputEvent::new(EventType::KEY.0, LOCK_CODES[index], 0)])?;
            self.locks[index] = !self.locks[index];
            if index == 0 {
                self.caps.wrote(now, self.locks[0]);
            }
        }
        Ok(())
    }
}

/// How long after this connection pressed Caps Lock its tracked state is
/// trusted over a reading of the X server's (which reads uinput events on
/// its own time).
const CAPS_SETTLE: std::time::Duration = std::time::Duration::from_millis(300);

/// One connection's Caps Lock on Xorg: when to believe the watcher's
/// reading of the X server over this connection's own presses, and whether
/// Caps Lock may still be set at all.
#[derive(Debug, Default)]
struct CapsSync {
    /// This connection's last Caps Lock press or release and the Lock it
    /// should give.
    written: Option<(std::time::Instant, bool)>,
    /// Settled readings in a row that contradicted this connection's
    /// presses.
    mismatches: u8,
    /// Why setting Caps Lock stopped for this connection.
    off: Option<&'static str>,
}

impl CapsSync {
    /// The X server's Lock to track from `sample`, when it was read at
    /// least [`CAPS_SETTLE`] after this connection's last Caps Lock press or
    /// release and the key is not held (`caps_held`: Caps Lock turns off
    /// only on its release). Setting Caps Lock stops for good when the
    /// Caps Lock key no longer types `Caps_Lock` (a remapped layout, also
    /// mid-session), or when two settled readings in a row contradict this
    /// connection's presses: the key then only types whatever it types
    /// instead. One contradiction (the desk pressed Caps Lock meanwhile) is
    /// taken as the X server's state, and the next press tries again.
    fn observe(
        &mut self,
        sample: Option<super::x11_text::CapsSample>,
        caps_held: bool,
    ) -> Option<bool> {
        let sample = sample?;
        if !sample.caps_key {
            self.stop("the session's Caps Lock key does not type Caps_Lock");
            return None;
        }
        if !self.on() || caps_held {
            return None;
        }
        match self.written {
            Some((at, _)) if sample.at < at + CAPS_SETTLE => None,
            Some((_, expected)) => {
                self.written = None;
                if sample.lock_on == expected {
                    self.mismatches = 0;
                } else {
                    self.mismatches += 1;
                    if self.mismatches >= 2 {
                        self.stop("Caps Lock presses did not change the X server's Lock");
                        return None;
                    }
                }
                Some(sample.lock_on)
            }
            None => Some(sample.lock_on),
        }
    }

    /// This connection pressed or released Caps Lock at `at`; the Lock
    /// should now be `expected`.
    fn wrote(&mut self, at: std::time::Instant, expected: bool) {
        self.written = Some((at, expected));
    }

    /// Whether Caps Lock may still be set.
    const fn on(&self) -> bool {
        self.off.is_none()
    }

    fn stop(&mut self, reason: &'static str) {
        if self.off.is_none() {
            self.off = Some(reason);
            tracing::warn!(
                target: "input",
                reason,
                "Caps Lock is no longer set from the Deck for this connection"
            );
        }
    }
}

/// The Lock after a commit that found it `lock` and pressed Caps Lock
/// `caps_presses` times: as it was, unless the commit was cut short after
/// an odd number of presses.
const fn caps_after_commit(lock: bool, caps_presses: u32, interrupted: bool) -> bool {
    if interrupted && caps_presses % 2 == 1 {
        !lock
    } else {
        lock
    }
}

/// The locks (indices into [`LOCK_CODES`]) to toggle so the X server's
/// lock states, as tracked in `tracked`, become the `requested` ones;
/// never the lock of the key itself (`code`).
fn lock_toggles(tracked: [bool; 3], requested: [Option<bool>; 3], code: Option<u16>) -> Vec<usize> {
    requested
        .into_iter()
        .enumerate()
        .filter(|&(index, requested)| {
            code != Some(LOCK_CODES[index]) && requested.is_some_and(|on| on != tracked[index])
        })
        .map(|(index, _)| index)
        .collect()
}

impl Drop for InputController {
    fn drop(&mut self) {
        match self.reset_held() {
            Ok(()) => {}
            // A joined console's devices that are not proved confined get
            // nothing, not even releases; destroying them releases all.
            Err(InputError::NotConfined) => tracing::debug!(
                target: "input",
                "held uinput state not released through devices that are not proved confined"
            ),
            Err(error) => {
                tracing::error!(error = %error, "failed to release held uinput state during teardown");
            }
        }
        self.turn_off_in_x();
    }
}

/// How long a teardown waits for the session's X server to turn its
/// devices off before they are destroyed anyway.
const X_TURN_OFF_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

impl InputController {
    /// Turns this session's devices off in its X server before they are
    /// destroyed. Xorg's libinput driver (xf86-input-libinput) reads every
    /// device through one file descriptor, registered to the device it
    /// turned on first. Destroying that device while another is still on
    /// moves the registration to the first libinput device in the server's
    /// list; when that one is turned off (the desk's devices, which a
    /// private login session keeps off), the descriptor stays registered to
    /// the freed device and the next input event kills the X server
    /// (SIGSEGV in `InputReady` → `xf86ReadInput`) and the whole session
    /// with it. Turned off first, the last one off unregisters the
    /// descriptor itself and destroying them moves nothing.
    fn turn_off_in_x(&mut self) {
        let Some(target) = self.x_target.as_ref() else {
            return;
        };
        let mut nodes = Vec::new();
        for gated in [
            Some(&mut self.absolute_device),
            Some(&mut self.relative_device),
            self.tablet_device.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(found) = gated.device.enumerate_dev_nodes_blocking() {
                nodes.extend(
                    found
                        .filter_map(Result::ok)
                        .map(|node| node.to_string_lossy().into_owned()),
                );
            }
        }
        match super::x11_text::turn_off_devices(target, nodes, X_TURN_OFF_BUDGET) {
            Ok(devices) => tracing::info!(
                target: "input",
                devices,
                "the session's input devices are off in its X server before they are removed"
            ),
            Err(error) => tracing::warn!(
                target: "input",
                %error,
                "the session's input devices could not be turned off in its X server before they are removed"
            ),
        }
    }
}

/// Committed text's key edges on their way to the session's keyboard
/// (R3-03, #713). Before every press the foreground console is read again:
/// a commit is long enough for someone at the desk to switch to a text
/// console, whose login prompt would read the rest. The first refused press
/// interrupts the commit and nothing more is pressed; releases still go out,
/// and every key the commit still holds is let go at once
/// ([`Self::release_down`]), as when key input stops
/// ([`super::console_guard`]): the console's shift state is shared by all
/// keyboards. A key a shut device gate kept down is handed back for the
/// keyboard's own release once input resumes.
struct CommitKeys<'a, E> {
    console: &'a mut super::console_guard::ConsoleGuard,
    emit: E,
    down: HashSet<u16>,
    /// An edge was refused (the console, or the device's own gate).
    refused: bool,
    /// The console refused a press.
    console_refused: bool,
    caps_presses: u32,
}

impl<'a, E> CommitKeys<'a, E>
where
    E: FnMut(super::x11_text::KeyEdge) -> Result<(), InputError>,
{
    fn new(console: &'a mut super::console_guard::ConsoleGuard, emit: E) -> Self {
        Self {
            console,
            emit,
            down: HashSet::new(),
            refused: false,
            console_refused: false,
            caps_presses: 0,
        }
    }

    /// Releases every key the commit still holds, whatever the console:
    /// a release types nothing. A key whose release fails stays in `down`.
    fn release_down(&mut self) {
        let mut down = std::mem::take(&mut self.down)
            .into_iter()
            .collect::<Vec<_>>();
        down.sort_unstable();
        for code in down {
            if (self.emit)((code, false)).is_err() {
                self.down.insert(code);
            }
        }
    }

    fn edge(
        &mut self,
        (code, pressed): super::x11_text::KeyEdge,
        console: impl FnOnce() -> super::console_guard::ConsoleKeyboard,
    ) -> Result<(), String> {
        if pressed && (self.refused || !self.console.admit_with(console())) {
            self.refused = true;
            self.console_refused = true;
            return Err(
                "key input refused: the foreground virtual terminal reads keyboards".into(),
            );
        }
        match (self.emit)((code, pressed)) {
            Ok(()) => {
                if pressed {
                    self.down.insert(code);
                    self.caps_presses += u32::from(code == LOCK_CODES[0]);
                } else {
                    self.down.remove(&code);
                }
                Ok(())
            }
            Err(error) => {
                self.refused |= matches!(error, InputError::NotConfined);
                Err(error.to_string())
            }
        }
    }
}

/// Builds the separate virtual tablet-tool device: a distinct kernel device
/// from the absolute-mouse device above so Xorg/libinput never classify the
/// plain pointer device as a tablet. `width`/`height` reuse the same fixed
/// X11 raster the absolute-mouse device maps to, so both agree with the
/// compositor's single coordinate mapping.
///
/// Advertises exactly the capability set this backend can prove today: X/Y,
/// pressure (documented 13-bit range), X/Y tilt (whole degrees, with the
/// resolution that makes libinput read them as degrees),
/// proximity/tool via `BTN_TOOL_PEN`/`BTN_TOOL_RUBBER`, tip contact via
/// `BTN_TOUCH`, and two barrel buttons via `BTN_STYLUS`/`BTN_STYLUS2`.
/// Deliberately omits any rotation axis: no target here has proven the
/// kernel/libinput stack recognizes a chosen axis as tablet rotation, and an
/// unproven axis is worse than the honest `Unavailable` default.
fn build_tablet_device(
    width: u32,
    height: u32,
    identity: SessionInputIdentity,
) -> Result<VirtualDevice, InputError> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for code in [
        KeyCode(pen::BTN_TOOL_PEN),
        KeyCode(pen::BTN_TOOL_RUBBER),
        KeyCode(pen::BTN_TOUCH),
        KeyCode(pen::BTN_STYLUS),
        KeyCode(pen::BTN_STYLUS2),
    ] {
        keys.insert(code);
    }
    let x_axis = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_X,
        AbsInfo::new(0, 0, width.saturating_sub(1) as i32, 0, 0, 1),
    );
    let y_axis = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_Y,
        AbsInfo::new(0, 0, height.saturating_sub(1) as i32, 0, 0, 1),
    );
    let pressure_axis = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_PRESSURE,
        AbsInfo::new(0, 0, pen::PRESSURE_MAX, 0, 0, 0),
    );
    let tilt_x_axis = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_TILT_X,
        AbsInfo::new(
            0,
            pen::TILT_MIN_DEGREES,
            pen::TILT_MAX_DEGREES,
            0,
            0,
            TILT_UNITS_PER_RADIAN,
        ),
    );
    let tilt_y_axis = UinputAbsSetup::new(
        AbsoluteAxisCode::ABS_TILT_Y,
        AbsInfo::new(
            0,
            pen::TILT_MIN_DEGREES,
            pen::TILT_MAX_DEGREES,
            0,
            0,
            TILT_UNITS_PER_RADIAN,
        ),
    );
    let name = identity.device_name(VirtualInputRole::TabletPen);
    let device = session_device_builder(VirtualInputRole::TabletPen, &name)?
        .with_keys(&keys)?
        .with_absolute_axis(&x_axis)?
        .with_absolute_axis(&y_axis)?
        .with_absolute_axis(&pressure_axis)?
        .with_absolute_axis(&tilt_x_axis)?
        .with_absolute_axis(&tilt_y_axis)?
        .build()?;
    Ok(device)
}

/// A builder already carrying `role`'s session name and identifiers.
///
/// No phys is set: `evdev` 0.13's `with_phys` issues `UI_SET_PHYS` with a
/// one-byte argument size, which the kernel rejects with `EINVAL`.
fn session_device_builder(
    role: VirtualInputRole,
    name: &str,
) -> Result<VirtualDeviceBuilder<'_>, InputError> {
    Ok(VirtualDevice::builder()?.name(name).input_id(InputId::new(
        BusType::BUS_VIRTUAL,
        VIRTUAL_INPUT_VENDOR_ID,
        role.product_id(),
        1,
    )))
}

/// One scroll's events: the position (the pointer the scroll lands on)
/// followed by the wheel events, or nothing at all when the sample moves
/// nothing, so a phase-only or sub-unit sample never warps the pointer.
fn scroll_events(position: Option<[InputEvent; 2]>, travel: &WheelTravel) -> Vec<InputEvent> {
    let mut wheel = Vec::new();
    append_travel_events(&mut wheel, travel);
    if wheel.is_empty() {
        return wheel;
    }
    let mut events = Vec::with_capacity(wheel.len() + 2);
    if let Some(position) = position {
        events.extend(position);
    }
    events.extend(wheel);
    events
}

/// The wheel events of one scroll, vertical then horizontal: the
/// high-resolution axis carries the travel, the legacy axis the whole
/// detents it completed. A phase-only sample adds nothing.
fn append_travel_events(events: &mut Vec<InputEvent>, travel: &WheelTravel) {
    for (legacy_axis, hi_res_axis, hi_res_units, detents) in [
        (
            RelativeAxisCode::REL_WHEEL,
            RelativeAxisCode::REL_WHEEL_HI_RES,
            travel.vertical,
            travel.vertical_detents,
        ),
        (
            RelativeAxisCode::REL_HWHEEL,
            RelativeAxisCode::REL_HWHEEL_HI_RES,
            travel.horizontal,
            travel.horizontal_detents,
        ),
    ] {
        if hi_res_units != 0 {
            events.push(InputEvent::new(
                EventType::RELATIVE.0,
                hi_res_axis.0,
                saturating_hi_res_units(hi_res_units),
            ));
        }
        if detents != 0 {
            events.push(InputEvent::new(
                EventType::RELATIVE.0,
                legacy_axis.0,
                detents,
            ));
        }
    }
}

fn axis_position_events(point: XorgAxisPoint) -> [InputEvent; 2] {
    [
        InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, point.x),
        InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, point.y),
    ]
}

const fn prepends_absolute_position(mode: PointerMotionMode) -> bool {
    matches!(mode, PointerMotionMode::Absolute)
}

fn relative_motion_events(dx: i32, dy: i32) -> [InputEvent; 2] {
    [
        InputEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, dx),
        InputEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, dy),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R3-03 (#713): committed text reads the console at every press. A
    /// switch to a text console between two edges stops the commit at the
    /// next press; nothing more is pressed, the releases of keys already
    /// down still go out, and nothing the commit pressed stays held. This
    /// holds for a borrowed key's edges as for a layout key's.
    #[test]
    fn a_commit_stops_pressing_once_the_console_reads_keyboards() {
        use super::super::console_guard::{ConsoleGuard, ConsoleKeyboard};
        const SHIFT: u16 = 42;
        const A: u16 = 30;
        const BORROWED: u16 = 183;
        let mut guard = ConsoleGuard::default();
        let mut sent = Vec::new();
        let mut keys = CommitKeys::new(&mut guard, |edge| {
            sent.push(edge);
            Ok(())
        });
        let off = || ConsoleKeyboard::Off;
        let text = || ConsoleKeyboard::Reads(3);
        // Shift+a, then the desk switches to a text console.
        assert!(keys.edge((SHIFT, true), off).is_ok());
        assert!(keys.edge((A, true), off).is_ok());
        assert!(keys.edge((A, false), text).is_ok(), "a release goes out");
        assert!(keys.edge((BORROWED, true), text).is_err());
        // Back at the session's terminal mid-commit: the commit stays
        // interrupted, its remaining presses are not typed.
        assert!(keys.edge((A, true), off).is_err());
        // The interrupted commit lets go of everything it still holds, so
        // no Shift stays held in the console's shared shift state.
        assert!(keys.console_refused);
        keys.release_down();
        let CommitKeys { down, refused, .. } = keys;
        assert!(refused);
        assert!(down.is_empty(), "{down:?} left held");
        assert_eq!(sent, [(SHIFT, true), (A, true), (A, false), (SHIFT, false)]);
        assert!(guard.refusing());
    }

    #[test]
    fn only_ctrl_alt_function_keys_switch_terminals() {
        let held = |keys: &[u16]| keys.iter().copied().collect::<HashSet<u16>>();
        assert!(switches_terminal(&held(&[29, 56]), 59), "Ctrl+Alt+F1");
        assert!(
            switches_terminal(&held(&[97, 100]), 88),
            "right Ctrl+AltGr+F12"
        );
        assert!(
            switches_terminal(&held(&[29, 56, 42]), 63),
            "with Shift too"
        );
        assert!(!switches_terminal(&held(&[29]), 59), "Ctrl+F1");
        assert!(!switches_terminal(&held(&[56]), 59), "Alt+F1");
        assert!(!switches_terminal(&held(&[29, 56]), 30), "Ctrl+Alt+A");
        assert!(!switches_terminal(&held(&[29, 56]), 69), "Ctrl+Alt+NumLock");
    }

    #[test]
    fn caps_lock_follows_the_x_server_and_stops_where_its_key_does_not_set_it() {
        use super::super::x11_text::CapsSample;
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let sample = |lock_on, caps_key, ms| {
            Some(CapsSample {
                lock_on,
                caps_key,
                at: at(ms),
            })
        };
        // A reading is taken (the desk may have pressed Caps Lock) ...
        let mut sync = CapsSync::default();
        assert_eq!(sync.observe(sample(true, true, 0), false), Some(true));
        // ... except one older than CAPS_SETTLE after a press of ours.
        sync.wrote(at(1000), false);
        assert_eq!(sync.observe(sample(true, true, 1100), false), None);
        assert_eq!(sync.observe(sample(false, true, 1400), false), Some(false));
        assert!(sync.on());
        // One settled contradiction (the desk pressed Caps Lock meanwhile)
        // is the X server's state; a second in a row stops: the key types
        // something else, which X does not report as such.
        sync.wrote(at(2000), true);
        assert_eq!(sync.observe(sample(false, true, 2500), false), Some(false));
        assert!(sync.on());
        sync.wrote(at(3000), true);
        assert_eq!(sync.observe(sample(false, true, 3500), false), None);
        assert!(!sync.on());
        assert_eq!(sync.observe(sample(true, true, 4000), false), None);
        // A match between two contradictions starts the count again.
        let mut sync = CapsSync::default();
        for (ms, lock_on) in [(0, false), (1000, true), (2000, false)] {
            sync.wrote(at(ms), true);
            let _ = sync.observe(sample(lock_on, true, ms + 500), false);
        }
        assert!(sync.on());
        // A keymap whose Caps Lock key types something else (`caps:escape`),
        // also once a session reloads it.
        let mut sync = CapsSync::default();
        assert_eq!(sync.observe(sample(false, true, 0), false), Some(false));
        assert_eq!(sync.observe(sample(false, false, 500), false), None);
        assert!(!sync.on());
        assert_eq!(sync.observe(None, false), None);
    }

    #[test]
    fn a_held_caps_lock_turning_off_does_not_stop_setting_it() {
        use super::super::x11_text::CapsSample;
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let sample = |lock_on, ms| {
            Some(CapsSample {
                lock_on,
                caps_key: true,
                at: at(ms),
            })
        };
        let mut sync = CapsSync::default();
        let _ = sync.observe(sample(true, 0), false);
        // Caps Lock pressed to turn it off and held 600 ms: X keeps the Lock
        // until the release, and readings meanwhile prove nothing.
        sync.wrote(at(1000), false);
        assert_eq!(sync.observe(sample(true, 1400), true), None);
        assert_eq!(sync.observe(sample(true, 1550), true), None);
        // The release starts the window again; a reading after it agrees.
        sync.wrote(at(1600), false);
        assert_eq!(sync.observe(sample(true, 1700), false), None);
        assert_eq!(sync.observe(sample(false, 2000), false), Some(false));
        assert!(sync.on());
    }

    #[test]
    fn a_reset_letting_go_of_a_held_caps_lock_does_not_toggle_it_or_stop_setting_it() {
        use super::super::x11_text::CapsSample;
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let sample = |lock_on, ms| {
            Some(Some(CapsSample {
                lock_on,
                caps_key: true,
                at: at(ms),
            }))
        };
        let sent = std::cell::RefCell::new(Vec::<(u16, i32)>::new());
        let mut record = |events: &[InputEvent]| -> Result<(), InputError> {
            sent.borrow_mut()
                .extend(events.iter().map(|event| (event.code(), event.value())));
            Ok(())
        };
        // Caps Lock on; the Deck presses it to turn it off and holds it.
        let mut keyboard = KeyboardState::default();
        keyboard.locks[0] = true;
        let _ = keyboard.caps.observe(sample(true, 0).flatten(), false);
        keyboard.held.insert(LOCK_CODES[0]);
        keyboard.locks[0] = false;
        keyboard.caps.wrote(at(1000), false);
        // The watcher reads the Lock still on while it is held ...
        let held_reading = sample(true, 1400);
        // ... and the console takes the keyboard: the reset lets Caps Lock go.
        keyboard
            .release_all(plan_keyboard_reset_releases, record, at(1450))
            .unwrap();
        // The next key states Caps Lock off; the reading taken while the key
        // was held is not settled against the reset's release.
        keyboard
            .sync_locks(
                held_reading,
                [Some(false), None, None],
                Some(30),
                &mut record,
                at(1500),
            )
            .unwrap();
        assert!(keyboard.caps.on());
        assert!(!keyboard.locks[0]);
        let caps_edges = |sent: &[(u16, i32)]| {
            sent.iter()
                .filter(|(code, _)| *code == LOCK_CODES[0])
                .copied()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            caps_edges(&sent.borrow()),
            [(LOCK_CODES[0], 0)],
            "only the reset's release"
        );
        // A reading after the release settles it.
        keyboard
            .sync_locks(
                sample(false, 1800),
                [Some(false), None, None],
                Some(30),
                &mut record,
                at(1850),
            )
            .unwrap();
        assert!(keyboard.caps.on());
        assert_eq!(caps_edges(&sent.borrow()), [(LOCK_CODES[0], 0)]);
        assert_eq!(keyboard.caps.mismatches, 0);
    }

    #[test]
    fn a_commit_cut_short_expects_the_lock_it_left() {
        use super::super::x11_text::CapsSample;
        use std::time::{Duration, Instant};
        // Caps Lock on; the commit turned it off and was refused before it
        // could turn it on again: the Lock is off, and that is expected.
        let lock = caps_after_commit(true, 1, true);
        assert!(!lock);
        assert!(caps_after_commit(true, 2, false));
        assert!(caps_after_commit(true, 1, false));
        let start = Instant::now();
        let mut sync = CapsSync::default();
        sync.wrote(start, lock);
        let sample = CapsSample {
            lock_on: false,
            caps_key: true,
            at: start + Duration::from_millis(500),
        };
        assert_eq!(sync.observe(Some(sample), false), Some(false));
        assert!(sync.on());
        assert_eq!(sync.mismatches, 0);
    }

    #[test]
    fn a_lock_key_is_not_reconciled_before_it_toggles_its_own_lock() {
        let key = |caps_lock_on, num_lock_on| [caps_lock_on, num_lock_on, None];
        // A letter with Caps Lock on: the tracked-off lock is toggled first.
        assert_eq!(
            lock_toggles([false; 3], key(Some(true), None), Some(30)),
            [0]
        );
        assert!(lock_toggles([true, false, false], key(Some(true), None), Some(30)).is_empty());
        // Unknown is never off.
        assert!(lock_toggles([true; 3], key(None, None), Some(30)).is_empty());
        // Caps Lock's own press states the state after its toggle: the key
        // toggles it, nothing else does; another lock is still reconciled.
        assert_eq!(
            lock_toggles([false; 3], key(Some(true), Some(true)), Some(LOCK_CODES[0])),
            [1]
        );
        assert!(lock_toggles([true; 3], key(Some(false), None), Some(LOCK_CODES[0])).is_empty());
    }

    #[test]
    #[ignore = "requires /dev/uinput; creates isolated virtual devices without injecting input"]
    fn losing_the_tablet_device_removes_advertised_pen_axes() {
        use arcen_input::pen_emulation::PenCapabilityTruth;

        let identity = SessionInputIdentity::for_x_display(":88").expect("test display");
        let (controller, _) = InputController::new(1920, 1080, None, identity)
            .expect("uinput keyboard and pointer devices");
        assert!(
            controller.tablet_device.is_some(),
            "test requires a tablet device"
        );
        let mut input = super::super::PierInput::Uinput(controller);
        assert_eq!(
            input.pen_capabilities(),
            PenCapabilityTruth::LINUX_UINPUT_TABLET
        );

        let super::super::PierInput::Uinput(controller) = &mut input else {
            unreachable!("constructed uinput above");
        };
        assert!(controller.release_tablet_device());
        assert!(!controller.release_tablet_device());
        assert_eq!(input.pen_capabilities(), PenCapabilityTruth::UNAVAILABLE);
        assert!(!input.pen_available());
        // A joined console's withdrawn pen is made anew (#949).
        let super::super::PierInput::Uinput(controller) = &mut input else {
            unreachable!("constructed uinput above");
        };
        controller.restore_tablet_device().expect("made anew");
        assert!(input.pen_available());
    }

    /// Proves this module's portable, evdev-independent `pen::BTN_*`
    /// constants (kept dependency-free so `pen.rs` can be unit tested off
    /// Linux) still equal the real `evdev::KeyCode` values used to build the
    /// actual tablet-tool device on Linux, so the two can never silently
    /// drift apart.
    #[test]
    fn pen_key_code_constants_match_evdev_key_codes() {
        assert_eq!(pen::BTN_TOOL_PEN, KeyCode::BTN_TOOL_PEN.0);
        assert_eq!(pen::BTN_TOOL_RUBBER, KeyCode::BTN_TOOL_RUBBER.0);
        assert_eq!(pen::BTN_TOUCH, KeyCode::BTN_TOUCH.0);
        assert_eq!(pen::BTN_STYLUS, KeyCode::BTN_STYLUS.0);
        assert_eq!(pen::BTN_STYLUS2, KeyCode::BTN_STYLUS2.0);
        assert_eq!(super::super::edges::BTN_LEFT, KeyCode::BTN_LEFT.0);
        assert_eq!(super::super::edges::BTN_RIGHT, KeyCode::BTN_RIGHT.0);
        assert_eq!(super::super::edges::BTN_MIDDLE, KeyCode::BTN_MIDDLE.0);
        assert_eq!(BTN_SIDE, KeyCode::BTN_SIDE.0);
        assert_eq!(BTN_EXTRA, KeyCode::BTN_EXTRA.0);
    }

    #[test]
    fn normalized_axes_stay_in_fixed_raster_space_after_stream_resize() {
        assert_eq!(pen::normalized_axis(0.5, 2560), 1280);
        assert_ne!(
            pen::normalized_axis(0.5, 2560),
            pen::normalized_axis(0.5, 1800)
        );
    }

    fn travel_events(travel: &WheelTravel) -> Vec<(u16, i32)> {
        let mut events = Vec::new();
        append_travel_events(&mut events, travel);
        events
            .iter()
            .map(|event| (event.code(), event.value()))
            .collect()
    }

    #[test]
    fn wheel_events_emit_hi_res_and_legacy_axes() {
        let mut scroll = LinuxScroll::default();
        let notch = scroll
            .region(
                arcen_input::ScrollUnit::Line,
                arcen_input::ScrollPhase::None,
                120,
                -240,
            )
            .unwrap();
        assert_eq!(
            travel_events(&notch),
            [
                (RelativeAxisCode::REL_WHEEL_HI_RES.0, -240),
                (RelativeAxisCode::REL_WHEEL.0, -2),
                (RelativeAxisCode::REL_HWHEEL_HI_RES.0, 120),
                (RelativeAxisCode::REL_HWHEEL.0, 1),
            ],
            "vertical first, each axis hi-res then legacy"
        );
    }

    #[test]
    fn a_phase_only_scroll_emits_no_wheel_event() {
        let mut scroll = LinuxScroll::default();
        let still = scroll
            .region(
                arcen_input::ScrollUnit::Pixel,
                arcen_input::ScrollPhase::Ended,
                0,
                0,
            )
            .unwrap();
        assert!(travel_events(&still).is_empty());
    }

    #[test]
    fn a_pixel_travel_takes_the_wheel_fallback_on_both_axes() {
        let mut scroll = LinuxScroll::default();
        let travel = scroll
            .region(
                arcen_input::ScrollUnit::Pixel,
                arcen_input::ScrollPhase::Changed,
                -240,
                360,
            )
            .unwrap();
        assert_eq!(
            travel_events(&travel),
            [
                (RelativeAxisCode::REL_WHEEL_HI_RES.0, 3),
                (RelativeAxisCode::REL_HWHEEL_HI_RES.0, -2),
            ]
        );
    }

    fn at_origin() -> Option<[InputEvent; 2]> {
        Some(axis_position_events(XorgAxisPoint { x: 7, y: 9 }))
    }

    #[test]
    fn a_moving_scroll_lands_at_its_position_first_and_a_still_one_warps_nothing() {
        let mut scroll = LinuxScroll::default();
        let moving = scroll
            .region(
                arcen_input::ScrollUnit::Wheel,
                arcen_input::ScrollPhase::Changed,
                0,
                30,
            )
            .unwrap();
        let events: Vec<(u16, i32)> = scroll_events(at_origin(), &moving)
            .iter()
            .map(|event| (event.code(), event.value()))
            .collect();
        assert_eq!(
            events,
            [
                (AbsoluteAxisCode::ABS_X.0, 7),
                (AbsoluteAxisCode::ABS_Y.0, 9),
                (RelativeAxisCode::REL_WHEEL_HI_RES.0, 30),
            ]
        );
        // Phase boundaries with no travel, and a pixel fraction below one
        // wheel unit, are not scrolls: no wheel event and no position.
        let began = scroll
            .region(
                arcen_input::ScrollUnit::Pixel,
                arcen_input::ScrollPhase::Began,
                0,
                0,
            )
            .unwrap();
        let fraction = scroll
            .region(
                arcen_input::ScrollUnit::Pixel,
                arcen_input::ScrollPhase::Changed,
                40,
                -40,
            )
            .unwrap();
        let ended = scroll
            .region(
                arcen_input::ScrollUnit::Pixel,
                arcen_input::ScrollPhase::Ended,
                0,
                0,
            )
            .unwrap();
        for still in [began, fraction, ended] {
            assert!(scroll_events(at_origin(), &still).is_empty());
            assert!(scroll_events(None, &still).is_empty());
        }
    }

    #[test]
    fn relative_motion_is_one_rel_xy_batch_without_absolute_axes() {
        let events = relative_motion_events(-9, 4);
        assert_eq!(events[0].event_type(), EventType::RELATIVE);
        assert_eq!(events[0].code(), RelativeAxisCode::REL_X.0);
        assert_eq!(events[0].value(), -9);
        assert_eq!(events[1].event_type(), EventType::RELATIVE);
        assert_eq!(events[1].code(), RelativeAxisCode::REL_Y.0);
        assert_eq!(events[1].value(), 4);
    }

    #[test]
    fn relative_edges_and_wheels_omit_absolute_position() {
        assert!(prepends_absolute_position(PointerMotionMode::Absolute));
        assert!(!prepends_absolute_position(PointerMotionMode::Relative));
    }
}
