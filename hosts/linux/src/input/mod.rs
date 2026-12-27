// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

pub mod console_guard;
pub mod edges;
pub mod eis;
pub mod keymap;
pub mod pen;
pub mod pressure_curve;
pub mod region_adapter;
pub mod wayland;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use thiserror::Error;

#[derive(Debug, Default)]
pub struct InputStats {
    key_events: AtomicU64,
    mouse_moves: AtomicU64,
    mouse_buttons: AtomicU64,
    scroll_events: AtomicU64,
    pen_events: AtomicU64,
    resets: AtomicU64,
    unmapped_keys: AtomicU64,
    unavailable_drops: AtomicU64,
    console_refused: AtomicU64,
    text_commits: AtomicU64,
    caps_lock_on: AtomicBool,
}

impl InputStats {
    pub fn key_events(&self) -> u64 {
        self.key_events.load(Ordering::Relaxed)
    }
    pub fn mouse_moves(&self) -> u64 {
        self.mouse_moves.load(Ordering::Relaxed)
    }
    pub fn mouse_buttons(&self) -> u64 {
        self.mouse_buttons.load(Ordering::Relaxed)
    }
    pub fn scroll_events(&self) -> u64 {
        self.scroll_events.load(Ordering::Relaxed)
    }
    pub fn pen_events(&self) -> u64 {
        self.pen_events.load(Ordering::Relaxed)
    }
    pub fn resets(&self) -> u64 {
        self.resets.load(Ordering::Relaxed)
    }
    pub fn unmapped_keys(&self) -> u64 {
        self.unmapped_keys.load(Ordering::Relaxed)
    }
    /// Input refused because the session input connection was down.
    pub fn unavailable_drops(&self) -> u64 {
        self.unavailable_drops.load(Ordering::Relaxed)
    }
    /// Key presses refused because a text console had the screen
    /// (`console_guard`).
    pub fn console_refused(&self) -> u64 {
        self.console_refused.load(Ordering::Relaxed)
    }
    /// Committed-text messages the Deck sent (the session summary's count;
    /// never their text).
    pub fn text_commits(&self) -> u64 {
        self.text_commits.load(Ordering::Relaxed)
    }
    /// Whether any key event reported Caps Lock on.
    pub fn caps_lock_used(&self) -> bool {
        self.caps_lock_on.load(Ordering::Relaxed)
    }
    /// Notes a key event's reported Caps Lock state for the summary.
    pub(crate) fn note_caps_lock(&self, caps_lock_on: Option<bool>) {
        if caps_lock_on == Some(true) {
            self.caps_lock_on.store(true, Ordering::Relaxed);
        }
    }
    /// Counts one committed-text message for the summary.
    pub(crate) fn note_text_commit(&self) {
        self.text_commits.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Error)]
pub enum InputError {
    #[error("uinput is unavailable on this platform")]
    Unsupported,
    #[error("uinput device failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid uinput geometry {0}x{1}")]
    InvalidGeometry(u32, u32),
    #[error("invalid mouse button {0}")]
    InvalidButton(u8),
    /// A scroll delta was not finite or was out of range; nothing was
    /// injected and no travel was kept.
    #[error("invalid scroll delta")]
    InvalidScroll,
    /// A pixel scroll this injector does not offer (it has no native
    /// logical-pixel injection); nothing was injected.
    #[error("pixel scroll is not offered by this injector")]
    PixelScrollUnavailable,
    #[error("region-scoped input is unavailable for this session")]
    RegionUnavailable,
    #[error("region input adapter failed: {0}")]
    RegionAdapter(#[from] region_adapter::RegionAdapterError),
    /// The tablet-tool uinput device was never created (probe/create failed
    /// before `ServerHello`, or this platform never attempted it). Distinct
    /// from `Unsupported` because mouse/keyboard remain fully functional on
    /// the same [`InputController`] when only the pen backend is unavailable.
    #[error("pen/tablet uinput device is unavailable")]
    PenUnavailable,
    /// A joined console's device is not proved to reach the joined desktop
    /// alone (`arcen_input::joined_input`): nothing was injected.
    #[error("session input is not proved to reach this desktop alone")]
    NotConfined,
    /// A pointer coordinate was not finite.
    #[error("invalid pointer coordinate")]
    InvalidCoordinate,
    /// The session-bound Wayland injector lost its session connection for
    /// the rest of the attachment.
    #[error("the Wayland session input connection is lost")]
    InjectorLost,
    /// The session-bound Wayland injector's connection broke and is being
    /// restored; this input was not delivered.
    #[error("the Wayland session input connection is being restored")]
    InjectorReconnecting,
    /// This session types key positions only, not committed text.
    #[error("committed text is not typed in this session")]
    TextUnavailable,
    /// The Wayland injection queue overflowed and was replaced by a release
    /// of every held key, button and touch.
    #[error("the Wayland input queue overflowed; all held input was released")]
    QueueCollapsed,
}

/// The injector one attachment uses, chosen once from the session's facts.
pub enum PierInput {
    /// uinput devices on the session's Xorg seat.
    Uinput(InputController),
    /// The session-bound injector of a headless Wayland session.
    Wayland(wayland::WaylandInjector),
}

macro_rules! delegate_input {
    ($($(#[$doc:meta])* $name:ident($message:ty);)+) => {
        $(
            $(#[$doc])*
            ///
            /// # Errors
            ///
            /// When the backend cannot inject it.
            pub fn $name(&mut self, message: &$message) -> Result<(), InputError> {
                match self {
                    Self::Uinput(controller) => controller.$name(message),
                    Self::Wayland(injector) => injector.$name(message),
                }
            }
        )+
    };
}

macro_rules! uinput_only {
    ($($(#[$doc:meta])* $name:ident($message:ty);)+) => {
        $(
            $(#[$doc])*
            ///
            /// # Errors
            ///
            /// When the backend cannot inject it; a Wayland session routes
            /// no region pen.
            pub fn $name(&mut self, message: &$message) -> Result<(), InputError> {
                match self {
                    Self::Uinput(controller) => controller.$name(message),
                    Self::Wayland(_) => Err(unsupported_on_wayland(stringify!($name))),
                }
            }
        )+
    };
}

/// What a Wayland session does not route: region-scoped pen (a typed pen
/// sample reaches the emulated stylus, when the session bound one).
fn unsupported_on_wayland(name: &str) -> InputError {
    if name.contains("pen") {
        InputError::PenUnavailable
    } else {
        InputError::RegionUnavailable
    }
}

impl PierInput {
    delegate_input! {
        /// A Deck key event.
        key_event(arcen_protocol::messages::KeyEventMsg);
        /// Absolute motion.
        mouse_move(arcen_protocol::messages::MouseMoveMsg);
        /// Relative motion.
        mouse_move_relative(arcen_protocol::messages::MouseMoveRelativeMsg);
        /// A button edge.
        mouse_button(arcen_protocol::messages::MouseButtonMsg);
        /// Scroll.
        mouse_scroll(arcen_protocol::messages::MouseScrollMsg);
        /// A typed pen sample: the uinput tablet tool, or a Wayland
        /// session's emulated stylus.
        pen_event(arcen_protocol::messages::PenEventMsg);
    }

    delegate_input! {
        /// Region pointer enter.
        region_pointer_enter(arcen_protocol::messages::RegionPointerEnterMsg);
        /// Region pointer leave.
        region_pointer_leave(arcen_protocol::messages::RegionPointerLeaveMsg);
        /// Region pointer motion.
        region_pointer_motion(arcen_protocol::messages::RegionPointerMotionMsg);
        /// Region pointer button.
        region_pointer_button(arcen_protocol::messages::RegionPointerButtonMsg);
        /// Region scroll.
        region_pointer_scroll(arcen_protocol::messages::RegionPointerScrollMsg);
    }

    uinput_only! {
        /// Region pen sample.
        region_pen_event(arcen_protocol::messages::RegionPenEventMsg);
    }

    /// Releases held keys only.
    ///
    /// # Errors
    ///
    /// When the backend cannot inject the releases.
    pub fn reset_keyboard_held(&mut self) -> Result<(), InputError> {
        match self {
            Self::Uinput(controller) => controller.reset_keyboard_held(),
            Self::Wayland(injector) => injector.reset_keyboard_held(),
        }
    }

    /// Releases every held key, button, touch and pen state.
    ///
    /// # Errors
    ///
    /// When the backend cannot inject the releases.
    pub fn reset_held(&mut self) -> Result<(), InputError> {
        match self {
            Self::Uinput(controller) => controller.reset_held(),
            Self::Wayland(injector) => injector.reset_held(),
        }
    }

    /// Whether typed pen input reaches the session.
    #[must_use]
    pub fn pen_available(&self) -> bool {
        self.pen_capabilities().pen_available()
    }

    /// What typed pen input delivers, axis by axis: the uinput tablet
    /// tool's fixed set, or what a Wayland session's emulated stylus bound.
    #[must_use]
    pub fn pen_capabilities(&self) -> arcen_input::pen_emulation::PenCapabilityTruth {
        match self {
            Self::Uinput(controller) => {
                arcen_input::pen_emulation::PenCapabilityTruth::linux_uinput(
                    controller.pen_available(),
                )
            }
            // A multi-display session's pen samples are region-scoped, which
            // the emulated stylus does not take yet.
            Self::Wayland(injector) if injector.region_input_available() => {
                arcen_input::pen_emulation::PenCapabilityTruth::UNAVAILABLE
            }
            Self::Wayland(injector) => injector.pen_capabilities(),
        }
    }

    /// The kernel nodes of the uinput tablet-tool device, for the joined
    /// desktop's confinement proof (`joined_devices`); `None` without that
    /// device or on a Wayland session.
    pub fn tablet_nodes(&mut self) -> Option<std::io::Result<Vec<joined_devices::DeviceNode>>> {
        match self {
            Self::Uinput(controller) => controller.tablet_nodes(),
            Self::Wayland(_) => None,
        }
    }

    /// The kernel nodes of the uinput device for `role`; `None` without it
    /// or on a Wayland session.
    pub fn device_nodes(
        &mut self,
        role: arcen_input::virtual_device::VirtualInputRole,
    ) -> Option<std::io::Result<Vec<joined_devices::DeviceNode>>> {
        match self {
            Self::Uinput(controller) => controller.device_nodes(role),
            Self::Wayland(_) => None,
        }
    }

    /// Admits a uinput session's input only through `gate` from now on (a
    /// joined console, `joined_devices::JoinedInputGate`).
    pub fn confine(&mut self, gate: &std::sync::Arc<joined_devices::JoinedInputGate>) {
        if let Self::Uinput(controller) = self {
            controller.confine(gate);
        }
    }

    /// Why a Wayland session has no pen, with the evidence shown to the
    /// Deck; `None` for uinput or a session with a stylus.
    #[must_use]
    pub fn pen_unavailable(&self) -> Option<arcen_input::pen_emulation::StylusUnavailable> {
        match self {
            Self::Uinput(_) => None,
            Self::Wayland(injector) => injector.pen_unavailable().or_else(|| {
                injector
                    .region_input_available()
                    .then_some(arcen_input::pen_emulation::StylusUnavailable::MultiMonitor)
            }),
        }
    }

    /// Committed text from the Deck. An Xorg session types it through its
    /// uinput keyboard on its own X server ([`x11_text`]) once attached.
    ///
    /// # Errors
    ///
    /// [`InputError::TextUnavailable`] on an Xorg session without its X
    /// connection; when the Wayland connection is down.
    pub fn text_commit(
        &mut self,
        message: &arcen_protocol::messages::TextCommitMsg,
    ) -> Result<(), InputError> {
        match self {
            Self::Uinput(controller) => controller.text_commit(message),
            Self::Wayland(injector) => injector.text_commit(message),
        }
    }

    /// Whether committed text is typed, and characters beyond the session's
    /// layout: `None` when it is not typed at all. An Xorg session with its
    /// X connection types any character (a borrowed key carries what the
    /// layout lacks).
    #[must_use]
    pub fn text_capability(&self) -> Option<bool> {
        match self {
            Self::Uinput(controller) => controller.text_available().then_some(true),
            Self::Wayland(injector) => injector.text_capability(),
        }
    }

    /// Whether this session sets its locks from key events
    /// (`input_capabilities.lock_states`): an Xorg session whose Caps Lock
    /// key types `Caps_Lock` ([`uinput::InputController::lock_states_available`]).
    /// Not yet a Wayland session: the hello is sent before the compositor's
    /// keymap is known, and a GNOME option may move Caps Lock (GAP-063).
    #[must_use]
    pub fn lock_states_capability(&self) -> bool {
        match self {
            Self::Uinput(controller) => controller.lock_states_available(),
            Self::Wayland(_) => false,
        }
    }

    /// The Deck-bound text results and layouts; see
    /// [`wayland::WaylandInjector::take_text_notices`].
    pub fn take_text_notices(&mut self) -> Option<tokio::sync::mpsc::Receiver<String>> {
        match self {
            Self::Uinput(controller) => controller.take_text_notices(),
            Self::Wayland(injector) => injector.take_text_notices(),
        }
    }

    /// Whether the Deck holds Control (either side) on this session, so a
    /// gesture's Control + wheel chord uses it rather than pressing and
    /// releasing it (`arcen_input::gesture_fallback`).
    #[must_use]
    pub fn control_held(&self) -> bool {
        match self {
            Self::Uinput(controller) => controller.control_held(),
            Self::Wayland(injector) => injector.control_held(),
        }
    }

    /// A trackpad pinch as Control + wheel at the pointer: the shared
    /// `arcen_input::gesture_fallback` chord through this session's own key
    /// and scroll paths, nothing left held.
    ///
    /// # Errors
    ///
    /// When the backend cannot inject a step; an invalid message injects
    /// nothing and is `Ok`, logged at debug.
    pub fn gesture_magnify(
        &mut self,
        message: &arcen_protocol::messages::GestureMagnifyMsg,
    ) -> Result<(), InputError> {
        use arcen_input::gesture_fallback::{magnify_chord, GestureFallbackInput};
        let chord = match magnify_chord(message, self.control_held()) {
            Ok(chord) => chord,
            Err(error) => {
                tracing::debug!(target: crate::logging::target::INPUT, ?error, "invalid gesture_magnify dropped");
                return Ok(());
            }
        };
        let mut result = Ok(());
        for step in chord {
            let step_result = match step {
                GestureFallbackInput::Key(key) => self.key_event(&key),
                GestureFallbackInput::Scroll(wheel) => self.mouse_scroll(&wheel),
            };
            // Keep going after a failed step: the closing Control release
            // must still be attempted.
            if result.is_ok() {
                result = step_result;
            }
        }
        result
    }

    /// Whether this attachment owns a region input adapter.
    #[must_use]
    pub fn region_input_available(&self) -> bool {
        match self {
            Self::Uinput(controller) => controller.region_input_available(),
            Self::Wayland(injector) => injector.region_input_available(),
        }
    }

    /// Destroys the virtual tablet device for Hard USB; see
    /// [`InputController::release_tablet_device`].
    pub fn release_tablet_device(&mut self) -> bool {
        match self {
            Self::Uinput(controller) => controller.release_tablet_device(),
            Self::Wayland(_) => false,
        }
    }

    /// Follows a Wayland injector's connection; `None` for uinput.
    #[must_use]
    pub fn wayland_status(&self) -> Option<tokio::sync::watch::Receiver<wayland::InjectorStatus>> {
        match self {
            Self::Uinput(_) => None,
            Self::Wayland(injector) => Some(injector.status()),
        }
    }

    /// Backend token for logs.
    #[must_use]
    pub const fn backend(&self) -> &'static str {
        match self {
            Self::Uinput(_) => "uinput",
            Self::Wayland(_) => "wayland_remote_desktop",
        }
    }
}

/// Which injector an attachment uses, decided once from the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputBackendChoice {
    /// The operator disabled input.
    Disabled,
    /// uinput on the session's Xorg seat.
    Uinput,
    /// The session-bound injector of this headless Wayland session.
    Wayland(wayland::WaylandInputTarget),
    /// A Wayland session whose injector target cannot be established:
    /// refuse the attachment. uinput would reach the physical seat, not
    /// this session.
    Refused(&'static str),
}

/// Chooses the attachment's injector from the session's facts. A Wayland
/// session never falls back to uinput.
#[must_use]
pub fn choose_input_backend(
    input_enabled: bool,
    session: Option<&crate::session::lifecycle::SessionMetadata>,
) -> InputBackendChoice {
    if !input_enabled {
        return InputBackendChoice::Disabled;
    }
    let Some(session) = session else {
        return InputBackendChoice::Uinput;
    };
    match (&session.wayland, session.session_type == "wayland") {
        (None, false) => InputBackendChoice::Uinput,
        (None, true) => InputBackendChoice::Refused("Wayland session without session input facts"),
        (Some(_), false) => {
            InputBackendChoice::Refused("session input facts on a non-Wayland session")
        }
        (Some(ready), true) => match wayland::WaylandInputTarget::from_session(
            ready,
            session.uid,
            &session.session_id,
            session.agent_pid,
        ) {
            Ok(target) => InputBackendChoice::Wayland(target),
            Err(wayland::WaylandInputError::RuntimeDir) => InputBackendChoice::Refused(
                "Wayland input socket outside the session's runtime directory",
            ),
            Err(_) => InputBackendChoice::Refused("inconsistent Wayland session input facts"),
        },
    }
}

pub mod joined_devices;
#[cfg(target_os = "linux")]
pub mod seat_pen;
#[cfg(target_os = "linux")]
mod uinput;
#[cfg(target_os = "linux")]
pub use uinput::InputController;
#[cfg(target_os = "linux")]
pub mod x11_text;

// SEC-raw-hid. The experimental raw-HID pen-tablet passthrough (any device
// whose report descriptor classifies as a pen tablet; admission is
// `arcen_usb_bridge::RawHidAdmission`) is quarantined: it does not exist in
// the binary at all unless built with the default-off `experimental-raw-hid`
// Cargo feature. It is not a USB bridge — see `legal/ORIGINS.md`
// and `docs/architecture` for the true-bridge requirements this must not be
// mistaken for.
#[cfg(all(target_os = "linux", feature = "experimental-raw-hid"))]
pub mod uhid;
#[cfg(all(target_os = "linux", feature = "experimental-raw-hid"))]
pub use uhid::UhidDevice;

/// Process-environment variable that must be set to exactly `"1"` for the
/// experimental raw-HID passthrough to activate at runtime. The
/// `experimental-raw-hid` Cargo feature alone never enables it — both gates
/// are required, and there is no config-file equivalent.
pub const EXPERIMENTAL_RAW_HID_ENV: &str = "ARCEN_EXPERIMENTAL_RAW_HID";

/// True only when this host binary was compiled with the default-off
/// `experimental-raw-hid` feature AND an operator explicitly set
/// `ARCEN_EXPERIMENTAL_RAW_HID=1` in the process environment. This is the
/// single runtime opt-in gate for the raw-HID pen-tablet passthrough; production
/// and default builds must always return `false` here.
pub fn experimental_raw_hid_runtime_enabled() -> bool {
    #[cfg(feature = "experimental-raw-hid")]
    {
        std::env::var(EXPERIMENTAL_RAW_HID_ENV).as_deref() == Ok("1")
    }
    #[cfg(not(feature = "experimental-raw-hid"))]
    {
        false
    }
}

#[cfg(test)]
mod backend_choice_tests {
    use super::*;
    use crate::session::lifecycle::SessionMetadata;
    use crate::session::wayland::{
        private_runtime_dir, ReadyOutput, ReadyStream, WaylandAgentReady, INPUT_SOCKET_NAME,
        WAYLAND_DISPLAY_NAME,
    };

    fn session(session_type: &str, wayland: bool) -> SessionMetadata {
        let runtime_dir = private_runtime_dir(1001, "c9");
        SessionMetadata {
            username: "artist".into(),
            uid: 1001,
            session_id: "c9".into(),
            session_type: session_type.into(),
            desktop: "gnome".into(),
            display: String::new(),
            agent_pid: 4242,
            generation: 1,
            reconnected: false,
            timezone: None,
            multi_monitor_plan: None,
            multi_monitor_carrier: None,
            audio: None,
            requested_outputs: None,
            x11_desktop_depth: None,
            native_seat: None,
            console: false,
            console_guest: false,
            console_layout_kept: None,
            console_shown_outputs: None,
            console_desk_privacy: None,
            wayland: wayland.then(|| WaylandAgentReady {
                compositor: "gnome-shell".into(),
                input_socket: runtime_dir.join(INPUT_SOCKET_NAME),
                runtime_dir,
                wayland_display: WAYLAND_DISPLAY_NAME.into(),
                outputs: vec![ReadyOutput {
                    connector: "Meta-0".into(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                }],
                streams: vec![ReadyStream {
                    connector: "Meta-0".into(),
                    node_id: 44,
                    width: 1920,
                    height: 1080,
                    x: 0,
                    y: 0,
                }],
                input_device_types: 7,
                generation: 1,
                compositor_render_node: None,
                compositor_gpu_pci: None,
                compositor_gpu_vendor: None,
                output_mode: arcen_session::wayland_outputs::VirtualOutputMode::StartupMonitors,
                output_socket: None,
                x11: None,
                cursor_mode: Default::default(),
                clipboard: None,
                composition: None,
            }),
        }
    }

    #[test]
    fn a_wayland_session_uses_its_own_injector_and_never_uinput() {
        assert!(matches!(
            choose_input_backend(true, Some(&session("wayland", true))),
            InputBackendChoice::Wayland(_)
        ));
        assert!(matches!(
            choose_input_backend(true, Some(&session("wayland", false))),
            InputBackendChoice::Refused(_)
        ));
        assert!(matches!(
            choose_input_backend(true, Some(&session("x11", true))),
            InputBackendChoice::Refused(_)
        ));
        let mut foreign = session("wayland", true);
        foreign.uid = 1002;
        assert!(matches!(
            choose_input_backend(true, Some(&foreign)),
            InputBackendChoice::Refused(_)
        ));
        assert_eq!(
            choose_input_backend(true, Some(&session("x11", false))),
            InputBackendChoice::Uinput
        );
        assert_eq!(choose_input_backend(true, None), InputBackendChoice::Uinput);
        assert_eq!(
            choose_input_backend(false, Some(&session("wayland", true))),
            InputBackendChoice::Disabled
        );
    }
}

#[cfg(test)]
mod experimental_raw_hid_tests {
    use super::*;

    /// The default build (no `experimental-raw-hid` feature) must never
    /// activate raw HID even if an operator's environment happens to carry
    /// the opt-in variable — the Cargo feature gate is authoritative, not
    /// the environment alone.
    #[cfg(not(feature = "experimental-raw-hid"))]
    #[test]
    fn default_build_never_enables_raw_hid_regardless_of_env() {
        std::env::set_var(EXPERIMENTAL_RAW_HID_ENV, "1");
        assert!(!experimental_raw_hid_runtime_enabled());
        std::env::remove_var(EXPERIMENTAL_RAW_HID_ENV);
    }

    /// Even a binary compiled with the feature must still require the exact
    /// explicit runtime opt-in; unset or non-"1" values must stay closed.
    #[cfg(feature = "experimental-raw-hid")]
    #[test]
    fn feature_enabled_build_still_requires_explicit_env_opt_in() {
        std::env::remove_var(EXPERIMENTAL_RAW_HID_ENV);
        assert!(!experimental_raw_hid_runtime_enabled());
        std::env::set_var(EXPERIMENTAL_RAW_HID_ENV, "yes");
        assert!(!experimental_raw_hid_runtime_enabled());
        std::env::set_var(EXPERIMENTAL_RAW_HID_ENV, "1");
        assert!(experimental_raw_hid_runtime_enabled());
        std::env::remove_var(EXPERIMENTAL_RAW_HID_ENV);
    }
}

/// The identity the session's virtual devices are named for: a dedicated
/// X display (`:1`..`:99`), or a joined console's display, whatever its
/// number (another product's server is `:100` in the field).
///
/// # Errors
///
/// Returns an error when `display` is not such a display; uinput is then
/// refused rather than creating devices every X server would admit.
pub fn session_input_identity(
    display: &str,
    joined_console: bool,
) -> Result<
    arcen_input::virtual_device::SessionInputIdentity,
    arcen_input::virtual_device::SessionInputIdentityError,
> {
    if joined_console {
        arcen_input::virtual_device::SessionInputIdentity::for_joined_console(display)
    } else {
        arcen_input::virtual_device::SessionInputIdentity::for_x_display(display)
    }
}

#[cfg(not(target_os = "linux"))]
pub struct InputController;

#[cfg(not(target_os = "linux"))]
impl InputController {
    pub fn attach_x11_text(
        &mut self,
        _display: &str,
        _xauthority: Option<&std::path::Path>,
    ) -> Result<(), String> {
        Err("committed text needs an X server".into())
    }
    pub const fn text_available(&self) -> bool {
        false
    }
    pub fn take_text_notices(&mut self) -> Option<tokio::sync::mpsc::Receiver<String>> {
        None
    }
    pub fn text_commit(
        &mut self,
        _message: &arcen_protocol::messages::TextCommitMsg,
    ) -> Result<(), InputError> {
        Err(InputError::TextUnavailable)
    }
    pub fn new(
        _device_w: u32,
        _device_h: u32,
        _region_input: Option<region_adapter::RegionInputAdapter>,
        _identity: arcen_input::virtual_device::SessionInputIdentity,
    ) -> Result<(Self, std::sync::Arc<InputStats>), InputError> {
        Err(InputError::Unsupported)
    }

    pub fn key_event(
        &mut self,
        _message: &arcen_protocol::messages::KeyEventMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn reset_keyboard_held(&mut self) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn reset_held(&mut self) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn mouse_move(
        &mut self,
        _message: &arcen_protocol::messages::MouseMoveMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn mouse_move_relative(
        &mut self,
        _message: &arcen_protocol::messages::MouseMoveRelativeMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn mouse_button(
        &mut self,
        _message: &arcen_protocol::messages::MouseButtonMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn mouse_scroll(
        &mut self,
        _message: &arcen_protocol::messages::MouseScrollMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn pen_event(
        &mut self,
        _message: &arcen_protocol::messages::PenEventMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn region_pointer_enter(
        &mut self,
        _message: &arcen_protocol::messages::RegionPointerEnterMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn region_pointer_leave(
        &mut self,
        _message: &arcen_protocol::messages::RegionPointerLeaveMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn region_pointer_motion(
        &mut self,
        _message: &arcen_protocol::messages::RegionPointerMotionMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn region_pointer_button(
        &mut self,
        _message: &arcen_protocol::messages::RegionPointerButtonMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn region_pointer_scroll(
        &mut self,
        _message: &arcen_protocol::messages::RegionPointerScrollMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub fn region_pen_event(
        &mut self,
        _message: &arcen_protocol::messages::RegionPenEventMsg,
    ) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub const fn pen_available(&self) -> bool {
        false
    }
    pub const fn release_tablet_device(&mut self) -> bool {
        false
    }
    pub const fn restore_tablet_device(&mut self) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
    pub const fn reset_pen_held(&mut self) -> Result<(), InputError> {
        Ok(())
    }
    pub const fn tablet_nodes(
        &mut self,
    ) -> Option<std::io::Result<Vec<joined_devices::DeviceNode>>> {
        None
    }
    pub const fn device_nodes(
        &mut self,
        _role: arcen_input::virtual_device::VirtualInputRole,
    ) -> Option<std::io::Result<Vec<joined_devices::DeviceNode>>> {
        None
    }
    pub fn confine(&mut self, _gate: &std::sync::Arc<joined_devices::JoinedInputGate>) {}
    pub const fn region_input_available(&self) -> bool {
        false
    }
}
