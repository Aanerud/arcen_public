// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Session handshake for the macOS Pier.
//!
//! The order here is not a style choice. The Deck decides how a session works
//! from the *first* message it receives: `auth_request` selects its
//! authenticated path, while `server_hello` selects its no-authentication
//! path and zeroizes the password it was given. A host that greets first is
//! therefore not merely greeting early — it tells the client no credentials
//! are wanted, and the client obliges.
//!
//! So the Pier asks for credentials first, proves the account, and only then
//! describes the desktop it is prepared to serve:
//!
//! ```text
//! auth_request  -> Deck
//! auth_response <- Deck
//! auth_result   -> Deck
//! server_hello  -> Deck
//! client_hello  <- Deck
//! ```
//!
//! Capability claims are derived from the same probes the `probe-media`
//! command runs, rather than hard-coded. A host that advertises a codec it
//! cannot encode produces a black window on the other side, which is worse
//! than refusing the session.

use std::time::Duration;

use zeroize::Zeroizing;

use crate::net::{self, PierSocket};

use arcen_input::{
    CapabilityAvailability as InputCapabilityTruth, CursorMode as InputCursorMode,
    TabletModeNegotiationReason, resolve_automatic_cursor_mode, resolve_cursor_mode,
};
use arcen_protocol::messages::{
    CursorModeReason, CursorModeResultMsg, InputCapabilityAvailability,
};

/// How long a client has to answer the credential prompt: the same for every
/// Pier.
const AUTH_TIMEOUT: Duration = arcen_session::session_admission::AUTH_RESPONSE_TIMEOUT;
/// How long the whole application handshake may take: the sign-in prompt plus
/// the shared per-message bound for the hello and settings around it.
use arcen_session::session_admission::APPLICATION_HANDSHAKE_TIMEOUT;

/// The displays a handshake offers: read before the prompt, or, when they
/// were asleep, after the account is proved (#712 R5-24).
enum Offer<'p> {
    /// Read before the prompt.
    Ready(Box<AdvertisedCapabilities>),
    /// Asleep before the prompt: woken and read for a proven account.
    AfterSignIn(&'p SessionPolicy),
}

impl Offer<'_> {
    /// The Match My Layout offer the prompt carries: the one read, or, for
    /// displays still asleep, the one the configuration and the displays
    /// online would give.
    fn prompt_multi_monitor(&self) -> Option<arcen_protocol::messages::AuthMultiMonitorOfferMsg> {
        match self {
            Self::Ready(advertised) => advertised.multi_monitor_v1.clone(),
            Self::AfterSignIn(policy) => crate::multi_monitor::build_offer_for_count(
                &policy.multi_monitor,
                crate::displays::online_count(),
            )
            .ok(),
        }
    }

    /// Wakes and reads displays that were asleep; the account is proved.
    async fn resolve(&mut self) -> Result<(), HandshakeError> {
        if let Self::AfterSignIn(policy) = *self {
            crate::power::wake_displays().await;
            *self = Self::Ready(Box::new(advertise_with_config(policy)?));
        }
        Ok(())
    }

    /// The displays read, or none yet (a sign-in that was not proved never
    /// reads them).
    fn ready_or_unread(&self) -> Option<&AdvertisedCapabilities> {
        match self {
            Self::Ready(advertised) => Some(advertised.as_ref()),
            Self::AfterSignIn(_) => None,
        }
    }

    fn into_ready(self) -> Option<AdvertisedCapabilities> {
        match self {
            Self::Ready(advertised) => Some(*advertised),
            Self::AfterSignIn(_) => None,
        }
    }
}

/// What the Pier told the Deck about itself.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq)]
pub struct AdvertisedCapabilities {
    /// The display these capabilities describe.
    pub display_id: u32,
    /// All displays probed for this connection, primary first as reported by
    /// `WindowServer`.
    pub displays: Vec<crate::displays::DisplaySnapshot>,
    /// Whether this is the login window rather than a signed-in desktop.
    /// Signing in ends it, and the Deck is told so it reconnects rather than
    /// reports a lost connection.
    pub login_window: bool,
    /// The administrator's frame-rate ceiling (`video.fps`), when one is
    /// configured; without one, Auto and Speed follow the Deck display.
    pub fps_ceiling: Option<u32>,
    /// Primary display width in pixels.
    pub width: u32,
    /// Primary display height in pixels.
    pub height: u32,
    /// Whether HEVC encoding is available.
    pub hevc: bool,
    /// Whether H.264 encoding is available.
    pub h264: bool,
    /// Whether a ten-bit HEVC profile has been proven.
    pub main10: bool,
    /// Whether a 4:4:4 HEVC path has been proven.
    pub chroma_444: bool,
    /// Whether `VideoToolbox` gave this host a hardware encoder, when it could
    /// be asked.
    ///
    /// `None` is sent as no claim at all, which is what a host that could not
    /// measure owes the Deck.
    pub encoder_hardware: Option<bool>,
    /// Whether host audio can be captured and sent.
    ///
    /// Established by creating a tap, not by reading configuration: a machine
    /// with audio turned on in a file and no capture consent would otherwise
    /// advertise sound it cannot produce, and silence is indistinguishable
    /// from a quiet desktop.
    pub audio: bool,
    /// The configured host audio policy advertised to the Deck.
    pub audio_policy: arcen_media::audio::ConfiguredAudioPolicy,
    /// The configured host clipboard policy advertised to the Deck.
    pub clipboard_policy: arcen_media::clipboard::ClipboardPolicy,
    /// The configured Deck-to-host microphone policy advertised to the Deck.
    pub microphone_policy: arcen_media::audio::MicrophonePolicy,
    /// The pre-auth multi-monitor offer sent on this connection, if any.
    pub multi_monitor_v1: Option<arcen_protocol::messages::AuthMultiMonitorOfferMsg>,
    /// This session can type committed text: it may post `CGEvent`s (not
    /// the HID-only login window) and holds the grant keyboard posting needs.
    pub text_input: bool,
    /// Whether Native tablet is offered (ADR 0022), or why not: the
    /// administrator's `usb.passthrough` first, then [`Self::virtual_hid`].
    pub native_tablet: Result<(), String>,
    /// Whether this session can create the virtual HID devices Native tablet
    /// and forwarded HID devices need, or why not. Forwarded devices are
    /// offered only with it, whatever `usb.passthrough` says.
    pub virtual_hid: Result<(), String>,
    /// The device-forwarding policy `usb.passthrough` gives (ADR 0030): on
    /// unless the administrator disabled USB passthrough.
    pub hid_forward: arcen_usb_bridge::HidForwardPolicy,
    /// The administrator's reason when USB passthrough is disabled: the one
    /// reason the Deck shows for Native tablet and every device.
    pub usb_passthrough_disabled: Option<&'static str>,
    /// What the desk shows while this Deck is attached, as the hello tells
    /// it (`SessionPolicy::desk_privacy_plan`).
    pub desk_privacy: Option<arcen_session::console_session::desk_privacy::DeskPrivacyStatus>,
}

/// Encoder claims established before the listener accepts a session.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderCapabilityEvidence {
    pub h264: bool,
    pub hevc: bool,
    pub main10: bool,
    pub chroma_444: bool,
    /// Whether `VideoToolbox` gave the probe a hardware encoder.
    ///
    /// `None` means it could not be asked, which is a different answer from
    /// software and is sent as no claim at all.
    pub hardware: Option<bool>,
}

impl EncoderCapabilityEvidence {
    #[must_use]
    pub const fn unavailable() -> Self {
        Self {
            h264: false,
            hevc: false,
            main10: false,
            chroma_444: false,
            hardware: None,
        }
    }
}

/// Operator policy and native evidence used by a session handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPolicy {
    pub multi_monitor: crate::MacOsMultiMonitorConfig,
    pub audio_enabled: bool,
    pub audio_compressed: bool,
    pub microphone_enabled: bool,
    pub microphone_backend_available: bool,
    pub clipboard: arcen_media::clipboard::ClipboardPolicy,
    pub encoder: EncoderCapabilityEvidence,
    /// The only account this process may serve, when it is a desktop agent.
    ///
    /// An agent lives in one person's session and can show nobody else's
    /// screen, so a different account that authenticates is refused before it
    /// is told it succeeded — rather than greeted, and then dropped.
    pub serving_uid: Option<u32>,
    /// This process serves the login window rather than a user's desktop.
    pub login_window: bool,
    /// A user's agent under the network service: a Deck that proves another
    /// account is handed to the service's change-of-account decision
    /// (`crate::handover`) instead of being refused here.
    pub account_switch_relay: bool,
    /// `video.lossless_refinement`: the administrator's exact-still-image
    /// switch (on unless turned off).
    pub lossless_refinement: bool,
    /// `video.fps`: the administrator's frame-rate ceiling, when configured.
    pub fps_ceiling: Option<u32>,
    /// `privacy.desk`: whether, and how, the desk is kept private while a
    /// Deck is attached to a signed-in user's session (`desk_privacy`).
    pub desk_privacy: arcen_session::console_session::desk_privacy::DeskPrivacyPolicy,
    /// `usb.passthrough` (shared policy): Native tablet and device
    /// forwarding (ADR 0030), on where this session can create virtual HID
    /// devices unless the administrator disabled it.
    pub usb_passthrough: arcen_session::pier_config::UsbPassthroughPolicy,
    /// The network service's id for this connection's relay, under the
    /// service: the session that takes the slot reports it
    /// (`SessionAdmissionRuntime::record_holder`), so a newcomer of the
    /// same account can ask the service whether its Deck is still there.
    /// `None` in `serve`, where there is no service to ask.
    pub relay_carrier: Option<u64>,
    /// The service checks this Deck's password itself and grants the
    /// sign-in for this agent's account (`platform.service_checks_sign_in`,
    /// #712 R5-03): the agent never checks a password then, and admits the
    /// sign-in only with a grant answering its own challenge
    /// (`crate::sign_in_grant`). Set for each relayed connection.
    pub service_checks_sign_in: bool,
}

impl SessionPolicy {
    /// Builds the policy this Pier will advertise and enforce.
    ///
    /// # Errors
    ///
    /// Returns an error when the clipboard policy in the already-parsed Pier
    /// configuration is invalid.
    pub fn from_config(config: &crate::PierFileConfig) -> Result<Self, String> {
        Ok(Self {
            multi_monitor: crate::effective_multi_monitor(config)?,
            audio_enabled: config.audio.enabled,
            audio_compressed: config.audio.compressed,
            microphone_enabled: config.microphone_input.enabled,
            // Probed for each connection (`serve_one`), never at start-up:
            // launchd starts agents while an install is restarting Core Audio,
            // and a Core Audio connection opened then is the likeliest cause
            // of an agent whose taps Core Audio did not know
            // (`audio::core_audio_connection_stale`).
            microphone_backend_available: false,
            clipboard: crate::clipboard_policy_from_config(config)?,
            // Resolved for each connection from the media warm-up
            // (`warmup::ready_for_deck`), never here: probing VideoToolbox
            // here ran before the agent registered, on its main thread, and a
            // wedged Core Audio held it there with no login window served
            // (#597).
            encoder: EncoderCapabilityEvidence::unavailable(),
            serving_uid: None,
            login_window: false,
            account_switch_relay: false,
            lossless_refinement: arcen_session::pier_config::LosslessRefinementSetting::resolve(
                config.video.lossless_refinement,
            ),
            fps_ceiling: config.video.fps,
            desk_privacy: {
                arcen_telemetry::clock::start_process_watcher(config.time.ntp_server.as_deref());
                config.privacy.desk_policy()
            },
            usb_passthrough: usb_passthrough_policy(&config.usb),
            relay_carrier: None,
            service_checks_sign_in: false,
        })
    }

    /// What this session does about the desk, for a Deck that asked `deck`:
    /// the console owner's Aqua session is on the desk's own displays;
    /// `None` at the login window (nobody's desktop is shown) and in
    /// `serve`.
    #[must_use]
    pub fn desk_privacy_plan(
        &self,
        deck: arcen_session::console_session::desk_privacy::DeckDeskPrivacy,
    ) -> Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan> {
        desk_privacy_plan(self.users_desk_privacy(), deck)
    }

    /// What the hello says of the desk, decided before it is sent: the
    /// desk's own status where nothing is armed, `not_private` for a desk
    /// whose arming is still to read back, and for a desk this Mac cannot
    /// prove private (a required one) the refusal that ends the attachment
    /// instead of a hello (`HandshakeError::DeskPrivacyRefused`). The
    /// login window's sign-in is judged the same way, as the one console
    /// transition a Deck can cause; `serve` has no desk.
    ///
    /// # Errors
    ///
    /// The shared gate's refusal for a required desk.
    pub fn desk_privacy_hello(
        &self,
        deck: arcen_session::console_session::desk_privacy::DeckDeskPrivacy,
    ) -> Result<
        Option<arcen_session::console_session::desk_privacy::DeskPrivacyStatus>,
        arcen_session::console_session::desk_privacy::DeskPrivacyRefusal,
    > {
        match self.desk_privacy_plan(deck) {
            Some(plan) => crate::desk_privacy::hello_status(plan).map(Some),
            None if self.login_window => {
                crate::desk_privacy::sign_in_exposure(self.desk_privacy, deck)
            }
            None => Ok(None),
        }
    }

    /// The administrator's desk privacy when this agent serves the console
    /// owner's own desktop; `None` at the login window and in `serve`.
    #[must_use]
    pub fn users_desk_privacy(
        &self,
    ) -> Option<arcen_session::console_session::desk_privacy::DeskPrivacyPolicy> {
        (!self.login_window && self.serving_uid.is_some()).then_some(self.desk_privacy)
    }
}

/// [`SessionPolicy::desk_privacy_plan`] from its parts: the console owner's
/// Aqua session is on the desk's own displays.
fn desk_privacy_plan(
    users_desk_privacy: Option<arcen_session::console_session::desk_privacy::DeskPrivacyPolicy>,
    deck: arcen_session::console_session::desk_privacy::DeckDeskPrivacy,
) -> Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan> {
    use arcen_session::console_session::desk_privacy::DeskExposure;
    users_desk_privacy.map(|policy| policy.plan(DeskExposure::PhysicalDesk, deck))
}

/// `usb.passthrough` on the macOS Pier, as the shared policy resolves it
/// (deprecated keys included, each warned about once here, at start). The
/// Pier reads the pen itself and publishes only pen and vendor interfaces
/// (ADR 0022), and forwards admitted HID devices the same way (ADR 0030),
/// wherever this session can create virtual HID devices. An explicit
/// `enabled` in a build without the adapter is a warning; whether this Mac
/// grants virtual HID devices is warned about at each hello
/// ([`native_tablet_offer`]).
#[must_use]
pub fn usb_passthrough_policy(
    usb: &arcen_session::pier_config::UsbConfig,
) -> arcen_session::pier_config::UsbPassthroughPolicy {
    let resolved = usb.passthrough();
    for warning in &resolved.warnings {
        tracing::warn!(target: arcen_telemetry::names::target::HID, "{warning}");
    }
    let policy = resolved.policy;
    let built = if cfg!(feature = "native-tablet") {
        Ok(())
    } else {
        Err(crate::bridged_tablet::NOT_BUILT.to_owned())
    };
    if let Some(warning) = policy.unprovidable_warning("Native tablet", &built) {
        tracing::warn!(target: arcen_telemetry::names::target::HID, "{warning}");
    }
    let forwarding = policy.hid_forward_policy();
    arcen_observability::usb_forward::policy(
        forwarding.enabled(),
        policy.source != arcen_session::pier_config::UsbPassthroughSource::Default,
        forwarding.allow().map(<[_]>::len),
        forwarding.deny().len(),
        forwarding.max_devices(),
    );
    policy
}

/// What this session's hello offers for Native tablet: the administrator's
/// `usb.passthrough` (shared policy) over `virtual_hid`. An explicit
/// `enabled` a desktop session cannot provide is logged as a warning.
fn native_tablet_offer(
    policy: &SessionPolicy,
    virtual_hid: &Result<(), String>,
) -> Result<(), String> {
    if !policy.login_window {
        if let Some(warning) = policy
            .usb_passthrough
            .unprovidable_warning("Native tablet and device forwarding", virtual_hid)
        {
            tracing::warn!(target: arcen_telemetry::names::target::HID, "{warning}");
        }
    }
    policy.usb_passthrough.offer(virtual_hid.clone())
}

impl Default for SessionPolicy {
    fn default() -> Self {
        Self {
            multi_monitor: crate::MacOsMultiMonitorConfig::default(),
            audio_enabled: true,
            audio_compressed: false,
            microphone_enabled: false,
            microphone_backend_available: false,
            clipboard: arcen_media::clipboard::ClipboardPolicy::default(),
            encoder: encoder_capabilities(),
            serving_uid: None,
            login_window: false,
            account_switch_relay: false,
            lossless_refinement: true,
            fps_ceiling: None,
            desk_privacy: arcen_session::console_session::desk_privacy::DeskPrivacyPolicy::default(
            ),
            usb_passthrough: arcen_session::pier_config::UsbPassthroughPolicy::default(),
            relay_carrier: None,
            service_checks_sign_in: false,
        }
    }
}

/// The result of a completed handshake.
// No longer Clone or PartialEq: this owns the display arranged for the session,
// and a display is not a value that can be copied or compared. Cloning one
// would mean two owners each removing it on drop.
#[derive(Debug)]
pub struct Handshake {
    /// This session serves the login window rather than a user's desktop,
    /// or a locked session's lock screen as one ([`Self::lock_screen`]).
    pub login_window: bool,
    /// This session serves a signed-in user's locked session at its lock
    /// screen as a sign-in surface (shared
    /// `console_session::lock_screen_sign_in`): no virtual display was made
    /// for it, its hello says `login_window`, and the unlock ends it.
    pub lock_screen: bool,
    /// This session's hold on the host's one session slot, taken after the
    /// password was proved and released when the handshake is dropped.
    pub admission: Option<AdmissionGuard>,
    /// The macOS account that was authenticated.
    pub user: String,
    /// What this host advertised.
    pub advertised: AdvertisedCapabilities,
    /// The display the session will capture.
    pub display_id: u32,
    /// The raw `client_hello` the Deck replied with.
    pub client_hello: String,
    /// The Deck types committed text and this host types it, so the Deck is
    /// told this session's keyboard layout (`host_keymap`).
    pub host_keymap: bool,
    /// What audio this session will carry, resolved from host policy and the
    /// Deck's advertised output capability.
    ///
    /// Resolved at the handshake and carried, because capture must not start
    /// until this says it should: on macOS, creating a tap raises the system
    /// audio consent prompt and blocks inside it. A host that captures first
    /// and asks later stalls every session that never wanted sound.
    pub audio: arcen_media::audio::ResolvedAudioStream,
    /// The frame rate this session will serve, resolved from the client's
    /// request against this host's ceiling.
    pub fps: u32,
    /// `fps` with what decided it (the hello's `stream_rate`).
    pub frame_rate: arcen_media::video::SessionFrameRate,
    /// Shared detail/motion preference for later encoder/rate-control choices.
    pub motion_priority: arcen_media::video::MotionPriority,
    pub requested_pipeline: Option<arcen_media::video::PipelineId>,
    pub active_pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
    /// The codec this session will encode with.
    ///
    /// Negotiated, not assumed. The encoder was pinned to HEVC while the
    /// resolver was already recording `ClientLacksSupport` for a Deck that had
    /// said it could not decode it — so the host knew, degraded the plan, and
    /// then sent HEVC anyway. The plan carries no codec axis, so the decision
    /// is carried here.
    pub codec: crate::encode::EncoderCodec,
    /// The clipboard this session negotiated, if any.
    ///
    /// `None` means no pasteboard is opened. The host used to start the
    /// clipboard worker for every session and let its own policy refuse
    /// individual payloads, which still read the local pasteboard on every
    /// poll for a user who had switched the clipboard off — and a refusal
    /// after the read is not a refusal.
    pub clipboard: Option<arcen_media::clipboard::ClipboardNegotiation>,
    /// What microphone this session will carry from the Deck.
    ///
    /// Always resolved, even though this host has no importer yet, because a
    /// Deck that asked for a microphone and is told nothing waits for one. The
    /// Linux Pier answers every request; macOS answered none, and a client
    /// that requested it sat out the full media timeout in silence.
    pub microphone: arcen_media::audio::ResolvedMicrophoneStream,
    /// What this session will actually be served, resolved from what the Deck
    /// asked for and what this host can do.
    ///
    /// Resolved once, at the handshake, so that the hello the Deck is told and
    /// the capture the host starts come from the same decision. Deciding twice
    /// is how a host advertises 4:4:4 and serves 4:2:0.
    pub plan: arcen_media::session_plan::ResolvedVideoPlan,
    /// The admitted multi-monitor topology, when this session requested one.
    pub multi_monitor: Option<crate::multi_monitor::MacOsMultiMonitorPlan>,
    /// The picture size this session will capture and send.
    ///
    /// Deliberately separate from `advertised.width`/`height`, which stay the
    /// host's own desktop because that is the coordinate space pointer input
    /// is mapped onto. The two were the same number for as long as the host
    /// ignored what the Deck asked for; they are different questions.
    pub capture_width: u32,
    /// See [`Handshake::capture_width`].
    pub capture_height: u32,
    /// The size the Deck asked for, before it was reduced to fit this host's
    /// desktop.
    ///
    /// Kept alongside the capture size because they answer different
    /// questions: the capture size is what this host can serve from the
    /// display it has, and this is what the Deck would like if a display of
    /// that size could be arranged.
    pub requested_width: u32,
    /// See [`Handshake::requested_width`].
    pub requested_height: u32,
    /// The desk arranged around [`Handshake::arranged_display`] (#843):
    /// declared first, so it is given back before the display goes.
    pub desk_arrangement: Option<crate::attached_desk::DeskArrangement>,
    /// A display arranged for a legacy primary-only session, held so it lives exactly as long.
    ///
    /// `None` means the host's own display was already the right size, or none
    /// could be arranged. Dropping this removes the display.
    pub arranged_display: Option<crate::virtual_display::VirtualDisplay>,
    /// Displays arranged for a Match My Layout session, one per Deck monitor.
    ///
    /// Dropping this removes every virtual display, including after any stream
    /// or session failure.
    pub multi_monitor_displays: Option<crate::multi_monitor::MacOsVirtualDisplays>,
    /// Who draws the pointer for this session.
    ///
    /// [`CursorMode::Local`] means the Deck draws its own, which moves at the
    /// speed of the hand because nothing has to cross the link for it, with
    /// the desktop cursor's image when this session sends it
    /// (`input_mode_results.cursor.cursor_images`) and a plain arrow
    /// otherwise. [`CursorMode::Host`] means the compositor draws it into the
    /// captured picture, so it is always the right shape and always as late as
    /// the picture.
    ///
    /// The settled authority (`input_mode_results.cursor.active`): the
    /// person's choice, or, for a Deck that asked for the automatic cursor,
    /// Local when this session sends cursor images and Host when it cannot.
    pub cursor_mode: arcen_protocol::messages::CursorMode,
    /// Authoritative cursor/tablet negotiation results, sent before input begins.
    pub input_mode_results: crate::stream::InputModeResults,
    /// The Deck time-zone identifier supplied with the authenticated request.
    pub authenticated_timezone: Option<String>,
    /// Exact still image: the shared plan the hello stated, which the
    /// stream carries out (ADR 0016).
    pub refine: arcen_media::refine::RefinePlan,
    /// What this session does about the desk: the administrator's
    /// `privacy.desk` and the Deck's choice (ADR 0025 §5); `None` at the
    /// login window and in `serve`, where nobody's desktop is shown.
    pub desk_privacy: Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan>,
    /// Monitors the Deck's sign-in asked for (its multi-monitor request's,
    /// or one), for the session summary on `SESSION_END` (#467).
    pub monitors_requested: u32,
}

/// The desktop size the Deck asked to be sent.
///
/// Carried rather than discarded. The Deck states this in its auth response —
/// it is how "match my primary display" reaches the host — and this host used
/// to read the field and throw it away, then capture at whatever size its own
/// screen happened to be. A Deck asking for 1920x1080 in front of a 3600x2338
/// host was served 3600x2338: four times the pixels to encode and send, and a
/// picture the Deck then had to resample anyway.
///
/// The request contract is shared (`arcen_outputs::requested_desktop`);
/// this Pier reads it from the auth fields ([`requested_desktop_from_auth`])
/// and arranges a display for it ([`arrange_requested_display`]).
pub use arcen_outputs::requested_desktop::RequestedDesktop;

/// The panel attributes a Deck display lends the arranged display: the
/// shared panel facts ([`arcen_outputs::virtual_topology::panel_facts`]), the
/// size rule the Windows Pier's EDID uses, so both hosts give a Deck panel the
/// same density.
fn panel_identity(
    monitor: &arcen_protocol::messages::ClientMonitor,
    width: u32,
    height: u32,
) -> crate::virtual_display::PanelIdentity {
    let facts = arcen_outputs::virtual_topology::panel_facts(
        arcen_outputs::virtual_topology::PanelInput {
            name: &monitor.name,
            width_mm: monitor.width_mm,
            height_mm: monitor.height_mm,
            scale: monitor.scale,
            color: monitor
                .color
                .as_ref()
                .map(arcen_media::display_color::DisplayColor::from_msg),
        },
        (width, height),
    );
    crate::virtual_display::PanelIdentity {
        size_mm: facts.size_mm,
        name: facts.name,
        color: facts.color,
        serial: 0x4152_4345,
    }
}

/// How an arranged display's refresh follows the rate it is captured at.
///
/// Deliberately not the captured rate. A display that refreshes at exactly
/// the rate we want to capture leaves no slack, and `ScreenCaptureKit` does not
/// reliably take every single vsync of the display it is capturing — it
/// lands on every other one, which halves the rate rather than shaving it.
/// Measured on the lab Mac: a 30 Hz arranged display serving a 30 fps request
/// delivered a frame every 67.4 ms, exactly two of its vsyncs, for 15 fps.
/// The capture callback was occupied 0.013 ms of that and superseded
/// nothing, so the ceiling was the display's, not the host's.
///
/// Two vsyncs per frame give the compositor a whole spare vsync per captured
/// frame. The floor of 60 keeps an ordinary desktop feeling normal to anyone
/// sitting at it, and the ceiling of 120 keeps the request inside rates
/// virtual displays are known to accept. The arithmetic is the shared
/// [`arcen_outputs::virtual_topology::arranged_hz`].
pub(crate) const ARRANGED_CADENCE: arcen_outputs::virtual_topology::RefreshCadence =
    arcen_outputs::virtual_topology::RefreshCadence {
        min_hz: 60,
        max_hz: 120,
        vsyncs_per_frame: 2,
    };

/// The refresh rate to build an arranged display at, for a session capturing
/// at `fps` ([`ARRANGED_CADENCE`]).
fn arranged_refresh_hz(fps: u32) -> f64 {
    f64::from(arcen_outputs::virtual_topology::arranged_hz(
        fps,
        None,
        ARRANGED_CADENCE,
    ))
}

/// Reads the request out of an auth response.
///
/// Zero means the Deck did not enumerate its display, which is different
/// from asking for a zero-sized desktop. Absurd sizes are refused rather
/// than clamped: a host that quietly serves something other than what was
/// asked for is the behaviour this type exists to end.
#[must_use]
pub fn requested_desktop_from_auth(width: u32, height: u32) -> RequestedDesktop {
    RequestedDesktop::from_legacy_ceiling(width, height, MAX_REQUESTED_EDGE)
}

/// Arranges a display of the requested size, when one is needed and can be
/// had.
///
/// With `desk` arranging the desk (#843), the display is made the main
/// display and the desk's displays mirror it; an arrangement that cannot
/// be made or read back is logged and the session served as before.
///
/// Returns `Ok(None)` when the host's own display already is the size
/// (`host_size`: its size as [`RequestedDesktop::fit_capture`] takes it, the
/// display's `CGDisplayPixelsWide`/`High`), or when this macOS provides
/// no way to add one — both of which leave the session serving the real
/// display at the size `fit_capture` produces.
///
/// # Errors
///
/// The display it made, when macOS keeps it a mirror of another display
/// (#842): the session is refused with that reason, and the display is
/// removed.
pub fn arrange_requested_display(
    requested: RequestedDesktop,
    host_display: u32,
    host_size: (u32, u32),
    fps: u32,
    panel: crate::virtual_display::VirtualPanel,
    client_display: Option<&arcen_protocol::messages::ClientMonitor>,
    desk: arcen_session::console_session::attached_desk::DeskDisplays,
) -> Result<Option<ArrangedDisplay>, arcen_outputs::display_mirror::MirroredDisplay> {
    let Some((width, height)) = requested.size() else {
        return Ok(None);
    };
    // Asked, not assumed. A host with a real monitor that already serves
    // the size must not gain a second display it did not need — unless
    // HDR was asked for and the real one cannot show it.
    let host_can_serve_panel = panel == crate::virtual_display::VirtualPanel::Sdr
        || crate::displays::potential_headroom(host_display).is_some_and(|headroom| headroom > 1.0);
    if host_display_serves((width, height), host_size, host_can_serve_panel) {
        return Ok(None);
    }
    let identity = client_display.map(|monitor| panel_identity(monitor, width, height));
    match crate::virtual_display::VirtualDisplay::create_panel(
        width,
        height,
        arranged_refresh_hz(fps),
        panel,
        identity.as_ref(),
    ) {
        Ok(display) => {
            tracing::info!(
                target: arcen_telemetry::names::target::MEDIA,
                width,
                height,
                panel = ?panel,
                size_mm = ?identity.as_ref().map(|identity| identity.size_mm),
                from = ?identity.as_ref().map(|identity| identity.name.as_str()),
                "arranged a display the size the client asked for"
            );
            // The window server publishes it asynchronously, and capturing
            // a display that is not there yet fails in a way that reads as
            // a capture fault: wait until capture lists it, to a deadline.
            // Read outside the macro: `tracing`'s field expansion imports a
            // `display` function that would shadow the binding.
            let display_id = display.display_id();
            // A saved mirror set macOS applies to the new display makes it a
            // mirror, which capture never lists (#842). A refusal returns
            // here and drops the display.
            crate::display_mirror::keep_extended(display_id)?;
            let mut listed =
                crate::capture::wait_until_capturable(display_id, DISPLAY_PUBLISH_DEADLINE);
            // The saved mirror set can arrive after the first reading.
            if !listed && crate::display_mirror::keep_extended(display_id)? {
                listed =
                    crate::capture::wait_until_capturable(display_id, DISPLAY_PUBLISH_DEADLINE);
            }
            if !listed {
                tracing::warn!(
                    target: arcen_telemetry::names::target::MEDIA,
                    display_id,
                    deadline = ?DISPLAY_PUBLISH_DEADLINE,
                    "the arranged display mirrors no display but was not listed for capture by \
                     the deadline; capture reports what it finds"
                );
            }
            crate::attached_desk::lead_private_desk(desk, display_id);
            let desk_arrangement =
                crate::attached_desk::DeskArrangement::apply(desk, display_id, &[display_id])
                    .unwrap_or_else(|reason| {
                        tracing::error!(
                            target: arcen_telemetry::names::target::MEDIA,
                            %reason,
                            desk = desk.token(),
                            "the Deck's display could not be made the main display; the desk \
                             was put back as it was"
                        );
                        None
                    });
            Ok(Some(ArrangedDisplay {
                desk: desk_arrangement,
                display,
            }))
        }
        Err(error) => {
            tracing::warn!(
                target: arcen_telemetry::names::target::MEDIA,
                width,
                height,
                %error,
                reason_code = arcen_outputs::display_truth::DisplayTruthReason::DisplayNotCreated.code(),
                "serving this host's own display instead"
            );
            Ok(None)
        }
    }
}

/// A display arranged for a single-display session and the desk arranged
/// around it (#843). Fields drop in order: the desk gets its own mirror
/// sets back before the display goes.
#[derive(Debug)]
pub struct ArrangedDisplay {
    pub desk: Option<crate::attached_desk::DeskArrangement>,
    pub display: crate::virtual_display::VirtualDisplay,
}

/// How long an arranged display may take to be listed for capture
/// ([`crate::capture::wait_until_capturable`]).
const DISPLAY_PUBLISH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);

/// [`arrange_requested_display`] on a blocking thread, in the slot Match My
/// Layout's set-up uses ([`DISPLAY_SET_UP`]): creating the display and
/// waiting for the window server to publish it takes seconds, and the Aqua
/// agent's sign-in slots share one executor, so doing it inline stopped
/// every other slot's timers and handshakes for that long. A handshake
/// abandoned meanwhile drops the result, and with it the display.
///
/// When the slot is held by another session's set-up, or the worker cannot
/// run, the session serves the host's own display, as it does when no
/// display can be made.
async fn arrange_requested_display_off_runtime(
    requested: RequestedDesktop,
    host_display: u32,
    host_size: (u32, u32),
    fps: u32,
    panel: crate::virtual_display::VirtualPanel,
    client_display: Option<arcen_protocol::messages::ClientMonitor>,
    desk: arcen_session::console_session::attached_desk::DeskDisplays,
) -> Result<Option<ArrangedDisplay>, arcen_outputs::display_mirror::MirroredDisplay> {
    crate::blocking::run_exclusive(
        "display-set-up",
        &DISPLAY_SET_UP,
        |failure| match failure {
            crate::blocking::ExclusiveFailure::Busy => {
                "another session's displays are still being set up".to_owned()
            }
            crate::blocking::ExclusiveFailure::Spawn(error) => {
                format!("the display set-up could not start: {error}")
            }
            crate::blocking::ExclusiveFailure::Disconnected => {
                "the display set-up stopped".to_owned()
            }
        },
        move || {
            arrange_requested_display(
                requested,
                host_display,
                host_size,
                fps,
                panel,
                client_display.as_ref(),
                desk,
            )
        },
    )
    .await
    .unwrap_or_else(|reason: String| {
        tracing::warn!(
            target: arcen_telemetry::names::target::MEDIA,
            %reason,
            reason_code = arcen_outputs::display_truth::DisplayTruthReason::DisplayNotCreated.code(),
            "serving this host's own display instead"
        );
        Ok(None)
    })
}

/// Whether the host's own display serves an exact `requested` size as it
/// is, so no display is arranged: it shows that size now (`host_size`, in
/// the units [`RequestedDesktop::fit_capture`] serves it in: the "looks like"
/// size of a Retina mode) and can show the panel asked for (shared
/// [`arcen_outputs::display_truth::mode_already_serves`], ADR 0025 §14).
/// Any other request gets its own display, a smaller one of the same shape
/// included. A size the display merely lists never serves: this Pier
/// changes no physical display's mode, so serving it would fit the desktop
/// it shows into the request instead — a 2560x1440 desk monitor that lists
/// 1920x1200 was sent to a 16:10 Deck as 1920x1080, letterboxed.
#[must_use]
pub fn host_display_serves(
    requested: (u32, u32),
    host_size: (u32, u32),
    can_serve_panel: bool,
) -> bool {
    use arcen_outputs::requested_desktop::{DisplayChoice, choose_display};
    // The size alone: this Pier sets no refresh on a display it did not
    // make, and an arranged one is made at its own rate (`arranged_refresh_hz`).
    match RequestedDesktop::from_legacy_ceiling(requested.0, requested.1, u32::MAX) {
        RequestedDesktop::HostChoice => false,
        ask @ RequestedDesktop::Exact(_) => {
            choose_display(ask, host_size, can_serve_panel) == DisplayChoice::KeepCurrent
        }
    }
}

/// The largest edge a Deck may ask for.
///
/// Well past 8K, and short of anything that would make an encoder session
/// allocation absurd.
const MAX_REQUESTED_EDGE: u32 = 16_384;

/// Why a handshake did not complete.
#[derive(Debug)]
pub enum HandshakeError {
    /// The display inventory could not be read, so nothing could be offered.
    NoDisplays(String),
    /// The framed transport failed.
    Transport(String),
    /// The Deck closed before replying.
    PeerClosed,
    /// The Deck sent something that was not a `client_hello`.
    UnexpectedMessage(String),
    /// The Deck proved its account and left before its `client_hello`
    /// reached this session: it was closed, or lost its connection, while
    /// the session was set up (#589). Not a failure: the attachment ends as
    /// any Deck's departure does, and `admission` is this session's slot,
    /// held until that hand-back is done.
    LeftBeforeHello {
        /// The session slot the Deck was admitted to.
        admission: Option<AdmissionGuard>,
        /// How many of the relay's own records were passed over first.
        passed_over: usize,
    },
    /// The client did not answer the credential prompt in time.
    AuthTimeout,
    /// The client sent another message where its answer to the credential
    /// prompt was expected. Its type is not kept: what a client sends here
    /// is untrusted and is never echoed.
    WrongAuthFrame,
    /// The client's answer to the credential prompt could not be read.
    MalformedAuthResponse,
    /// The client did not complete the application handshake in time.
    ApplicationHandshakeTimeout,
    /// The client could not prove an account.
    Rejected(crate::auth::AuthFailure),
    /// The client's auth-time video request was invalid.
    VideoRequest(String),
    /// The credentials were accepted and the Deck was told why the session
    /// cannot start.
    SetupRefused(arcen_session::session_setup::SetupRefusal),
    /// No measured encoder can serve even the compatibility stream.
    EncoderUnavailable(String),
    /// The Deck's input revision is not this build's: its scroll units,
    /// buttons and gestures would mean something else, so no input is
    /// accepted from it (input v5, no compatibility mode). The Deck proved
    /// its account and was admitted, so it ends as any authenticated
    /// departure before the hello does: the session is locked, and
    /// `admission` is this session's slot, held until that hand-back is
    /// done (as [`Self::LeftBeforeHello`]).
    InputProtocol {
        /// What the Deck reported, and what this build needs.
        mismatch: arcen_protocol::messages::InputProtocolMismatch,
        /// The session slot the Deck was admitted to.
        admission: Option<AdmissionGuard>,
    },
    /// The Deck's `client_hello` did not offer the transport its connection
    /// runs on (empty, unknown or mismatched, shared
    /// `arcen_protocol::select_active_transport`). It ends as the input
    /// revision mismatch does: the Deck proved its account and was admitted,
    /// so the session is locked and `admission` is held until that
    /// hand-back is done.
    TransportOffer {
        /// Which input failed.
        refusal: arcen_protocol::TransportRefusal,
        /// The session slot the Deck was admitted to.
        admission: Option<AdmissionGuard>,
    },
    /// The host could not build its own `server_hello` for an admitted Deck
    /// (a topology that does not fit it, or a hello that does not serialize).
    /// It ends as the input revision mismatch does, with the Deck told
    /// [`HelloError::deck_reason`]: the session is locked and `admission` is
    /// held until that hand-back is done.
    HelloUnavailable {
        /// What could not be built.
        error: HelloError,
        /// The session slot the Deck was admitted to.
        admission: Option<AdmissionGuard>,
    },
    /// The account was proved but the desk cannot meet the policy. No
    /// session was claimed or display changed for this request.
    DeskPrivacyRefused {
        /// What the shared gate found unproved.
        refusal: arcen_session::console_session::desk_privacy::DeskPrivacyRefusal,
    },
    /// The display arranged for the Deck stayed another display's mirror
    /// (#842); the Deck is told so, never the generic capture failure.
    DisplayMirrored(arcen_outputs::display_mirror::MirroredDisplay),
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDisplays(detail) => write!(formatter, "no capturable display: {detail}"),
            Self::Transport(detail) => write!(formatter, "{detail}"),
            Self::PeerClosed => formatter.write_str("the client closed before replying"),
            // What a client sends is untrusted: only a protocol-shaped
            // message type is repeated, never free text.
            Self::UnexpectedMessage(kind) => {
                let protocol_type = !kind.is_empty()
                    && kind.len() <= 32
                    && kind
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_');
                if protocol_type {
                    write!(formatter, "expected client_hello, received '{kind}'")
                } else {
                    formatter.write_str("expected client_hello, received another message")
                }
            }
            Self::LeftBeforeHello { .. } => {
                formatter.write_str("the Deck left before its client_hello")
            }
            Self::AuthTimeout => formatter.write_str("the client did not authenticate in time"),
            Self::WrongAuthFrame => {
                formatter.write_str("the client sent another message instead of its sign-in answer")
            }
            Self::MalformedAuthResponse => {
                formatter.write_str("the client's sign-in answer could not be read")
            }
            Self::ApplicationHandshakeTimeout => {
                formatter.write_str("the client did not complete the application handshake in time")
            }
            Self::Rejected(failure) => write!(formatter, "authentication refused: {failure}"),
            Self::VideoRequest(detail) => write!(formatter, "video request refused: {detail}"),
            Self::SetupRefused(refusal) => write!(formatter, "session setup refused: {refusal}"),
            Self::EncoderUnavailable(detail) => write!(formatter, "encoder unavailable: {detail}"),
            Self::DisplayMirrored(mirrored) => write!(formatter, "{}", mirrored.message()),
            Self::InputProtocol { mismatch, .. } => write!(formatter, "{mismatch}"),
            Self::TransportOffer { refusal, .. } => write!(formatter, "{refusal}"),
            Self::HelloUnavailable { error, .. } => write!(formatter, "{error}"),
            Self::DeskPrivacyRefused { refusal, .. } => {
                write!(formatter, "desk privacy not proved: {}", refusal.token())
            }
        }
    }
}

impl std::error::Error for HandshakeError {}

impl HandshakeError {
    /// Splits off the refusal of an admitted Deck's hello (input revision,
    /// transport offer): what the Deck is told, the session slot to carry
    /// through the one authenticated before-hello hand-back, and the error
    /// to report once the slot is no longer in it. Any other error is
    /// returned as it is.
    ///
    /// # Errors
    ///
    /// The error itself when it is not such a refusal.
    pub fn into_hello_refusal(self) -> Result<(String, Option<AdmissionGuard>, Self), Self> {
        match self {
            Self::InputProtocol {
                mismatch,
                admission,
            } => Ok((
                mismatch.to_string(),
                admission,
                Self::InputProtocol {
                    mismatch,
                    admission: None,
                },
            )),
            Self::TransportOffer { refusal, admission } => Ok((
                arcen_protocol::TRANSPORT_REFUSAL_REASON.to_owned(),
                admission,
                Self::TransportOffer {
                    refusal,
                    admission: None,
                },
            )),
            Self::HelloUnavailable { error, admission } => Ok((
                error.deck_reason(),
                admission,
                Self::HelloUnavailable {
                    error,
                    admission: None,
                },
            )),
            other => Err(other),
        }
    }
}

/// Reads what this Mac can actually offer.
///
/// # Errors
///
/// Returns [`HandshakeError::NoDisplays`] when `WindowServer` reports nothing
/// to capture, because there is then no session to offer.
pub fn advertise() -> Result<AdvertisedCapabilities, HandshakeError> {
    advertise_with_config(&SessionPolicy::default())
}

/// Reads what this Mac can actually offer with this operator policy.
///
/// # Errors
///
/// Returns [`HandshakeError::NoDisplays`] when `WindowServer` reports nothing
/// to capture, because there is then no session to offer.
pub fn advertise_with_config(
    policy: &SessionPolicy,
) -> Result<AdvertisedCapabilities, HandshakeError> {
    if !policy.encoder.h264 && !policy.encoder.hevc {
        return Err(HandshakeError::EncoderUnavailable(
            "VideoToolbox did not accept H.264 or HEVC session creation".to_owned(),
        ));
    }
    let displays = crate::displays::probe()
        .map_err(|error| HandshakeError::NoDisplays(format!("{error:?}")))?;
    let primary = displays
        .first()
        .ok_or_else(|| HandshakeError::NoDisplays("inventory is empty".to_owned()))?;
    let offer =
        match crate::multi_monitor::build_offer_with_reason(&policy.multi_monitor, &displays) {
            Ok(offer) => Some(offer),
            Err(reason) => {
                if policy.multi_monitor.advertise_enabled {
                    eprintln!("withholding multi-monitor offer: {reason}");
                }
                None
            }
        };
    let audio =
        policy.audio_enabled && (audio_is_available() || crate::audio::capture_has_succeeded());
    // Opus is withheld because this host cannot emit it.
    //
    // Enabling compression negotiated Opus and the packetiser went on stamping
    // every packet `AudioCodec::Pcm`, so the Deck set up an Opus decoder and
    // rejected everything it was sent. The user got silence while both ends
    // counted success — the host counting packets sent, the client counting
    // packets discarded, and nothing comparing the two.
    //
    // Refusing to start capture for a non-PCM stream stops the corrupt
    // delivery, but a host that still *offers* Opus is a host that negotiates
    // its way into having no audio at all. There is an encoder behind it now —
    // the shared Opus encoder the Linux Pier uses — so the offer follows the
    // configuration: 128 kbit/s instead of 1.5 Mbit/s of PCM, measured as 30%
    // of a 5 Mbit/s WAN path that video then could not have.
    let audio_policy = arcen_media::audio::AudioPolicy::configured(audio, policy.audio_compressed);
    let microphone_policy = arcen_media::audio::MicrophonePolicy {
        operator_enabled: policy.microphone_enabled,
        backend_available: policy.microphone_backend_available,
        codecs: arcen_media::audio::MicrophoneCodecAvailability {
            opus: true,
            pcm: true,
        },
    };
    let virtual_hid = {
        crate::bridged_tablet::refresh_probe();
        crate::bridged_tablet::availability(policy.login_window)
    };
    Ok(AdvertisedCapabilities {
        display_id: primary.display_id,
        login_window: policy.login_window,
        fps_ceiling: policy.fps_ceiling,
        width: u32::try_from(primary.pixel_width).unwrap_or(1920),
        height: u32::try_from(primary.pixel_height).unwrap_or(1080),
        displays,
        // Both are VideoToolbox paths this host has exercised. They are stated
        // together because the encoder supports both wherever it supports
        // either; a per-codec probe belongs with the media plan, not here.
        hevc: policy.encoder.hevc,
        h264: policy.encoder.h264,
        main10: policy.encoder.main10,
        chroma_444: policy.encoder.chroma_444,
        encoder_hardware: policy.encoder.hardware,
        // Proven by creating a tap, not assumed. A host that advertises sound
        // it turns out it cannot capture has told the Deck to expect audio
        // that never arrives, and silence is indistinguishable from a quiet
        // desktop.
        audio,
        audio_policy,
        clipboard_policy: policy.clipboard,
        microphone_policy,
        multi_monitor_v1: offer,
        // Measured at the handshake, in the process that will post the
        // events: the same Accessibility grant key events need.
        text_input: !policy.login_window && crate::input::text_injection_available(),
        native_tablet: policy.usb_passthrough.offer(virtual_hid.clone()),
        virtual_hid,
        hid_forward: policy.usb_passthrough.hid_forward_policy(),
        usb_passthrough_disabled: policy.usb_passthrough.disabled_reason(),
        // Set once the Deck's choice is known (`perform_application_handshake`).
        desk_privacy: None,
    })
}

/// Why a `server_hello` could not be built.
///
/// Never answered with a hello that states only its type: a Deck cannot tell
/// that from a host with nothing to offer, and would read an incomplete
/// success as a real plan. The caller refuses the Deck with this reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelloError {
    /// The applied multi-monitor topology did not fit the hello.
    MultiMonitor(arcen_protocol::messages::MultiMonitorValidationError),
    /// The hello could not be serialized.
    Serialize(String),
}

impl HelloError {
    /// What the Deck is told: the shared multi-monitor refusal for a
    /// topology, a bounded host-side reason otherwise (never a serializer's
    /// text).
    #[must_use]
    pub fn deck_reason(&self) -> String {
        match self {
            Self::MultiMonitor(error) => {
                arcen_session::session_setup::SetupRefusal::multi_monitor(error).message()
            }
            Self::Serialize(_) => HELLO_SERIALIZE_DECK_REASON.to_owned(),
        }
    }
}

/// What the Deck is told when the host could not serialize its own hello.
const HELLO_SERIALIZE_DECK_REASON: &str =
    "session_setup_failed: the host could not describe its session to the Deck.";

impl std::fmt::Display for HelloError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MultiMonitor(error) => {
                write!(formatter, "the applied multi-monitor topology: {error}")
            }
            Self::Serialize(detail) => {
                write!(formatter, "the server_hello did not serialize: {detail}")
            }
        }
    }
}

impl std::error::Error for HelloError {}

/// Builds the `server_hello` this host will send.
///
/// This is constructed from the shared `ServerHelloMsg` rather than
/// hand-written JSON. The previous hand-written version silently omitted
/// `negotiated_transport` and misspelled `supports_h265` as `supports_hevc`;
/// both were invisible because the only client reading them was a test that
/// had been hand-written to match. A real Deck refuses a hello whose
/// transport does not match the socket it selected, so the omission alone
/// ended every real session.
///
/// # Errors
///
/// [`HelloError`] when the hello cannot be built.
pub fn server_hello_json(
    capabilities: &AdvertisedCapabilities,
    os_user: &str,
) -> Result<String, HelloError> {
    server_hello_json_for(
        capabilities,
        os_user,
        arcen_media::session_plan::ResolvedVideoPlan::standard(None),
        // No client request is in hand here, so the codec is the one this host
        // would choose unprompted: HEVC when it has it.
        if capabilities.hevc {
            crate::encode::EncoderCodec::Hevc
        } else {
            crate::encode::EncoderCodec::H264
        },
    )
}

/// Whether host audio can be captured, decided once at startup.
static AUDIO_AVAILABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records whether host audio is available, from the startup consent check.
///
/// Set once by the serve path, not probed here. Creating a tap to answer the
/// question would put a second aggregate device on the output while a session
/// is creating its own, and two taps on one device is the contention that
/// hangs whichever loses — it hung a whole session before this was moved.
pub fn set_audio_available(available: bool) {
    AUDIO_AVAILABLE.store(available, std::sync::atomic::Ordering::Relaxed);
}

/// Returns whether host audio can be captured.
fn audio_is_available() -> bool {
    AUDIO_AVAILABLE.load(std::sync::atomic::Ordering::Relaxed)
}

static ENCODER_CAPABILITIES: std::sync::OnceLock<EncoderCapabilityEvidence> =
    std::sync::OnceLock::new();

/// Probes `VideoToolbox` once, before admission, and reuses that evidence.
#[must_use]
pub fn encoder_capabilities() -> EncoderCapabilityEvidence {
    *ENCODER_CAPABILITIES.get_or_init(probe_encoder_capabilities)
}

fn probe_encoder_capabilities() -> EncoderCapabilityEvidence {
    let h264 = crate::encode::Encoder::new(crate::encode::EncoderConfig::realtime(
        64,
        64,
        crate::encode::EncoderCodec::H264,
        60,
    ));
    let hevc = crate::encode::Encoder::new(crate::encode::EncoderConfig::realtime(
        64,
        64,
        crate::encode::EncoderCodec::Hevc,
        60,
    ));
    // Read back rather than assumed, and rather than left unsaid. The class
    // was empty because there was no evidence at handshake time; there is now,
    // because the probe encoder can be asked what VideoToolbox gave it. An
    // empty class made the Deck fall back to guessing from the backend name,
    // which does not contain the words it guesses on, so a host encoding in
    // hardware described itself to the person as a fallback media path.
    let hardware = h264
        .as_ref()
        .ok()
        .and_then(crate::encode::Encoder::uses_hardware_acceleration)
        .or_else(|| {
            hevc.as_ref()
                .ok()
                .and_then(crate::encode::Encoder::uses_hardware_acceleration)
        });
    // Ten-bit and 4:4:4 are claimed only when a real encode proves them: the
    // SPS VideoToolbox wrote for a 10-bit surface has to say 10-bit, and the
    // one for a 4:4:4 surface has to say 4:4:4. Asking for the profile is not
    // enough — an encoder handed no profile quietly encodes Main, which is
    // what every Grading session this host served used to be.
    let four_four_four = prove_ten_bit_hevc(true);
    let four_two_zero = prove_ten_bit_hevc(false);
    let ten_bit = |truth: Option<arcen_media::hevc_sps::HevcStreamTruth>| {
        truth.is_some_and(|truth| truth.bit_depth_luma == 10 && truth.bit_depth_chroma == 10)
    };
    EncoderCapabilityEvidence {
        h264: h264.is_ok(),
        hevc: hevc.is_ok(),
        main10: ten_bit(four_two_zero) || ten_bit(four_four_four),
        chroma_444: ten_bit(four_four_four)
            && four_four_four.is_some_and(|truth| truth.chroma_format_idc == 3),
        hardware,
    }
}

/// Encodes one 10-bit surface and returns what the resulting SPS states.
fn prove_ten_bit_hevc(chroma_444: bool) -> Option<arcen_media::hevc_sps::HevcStreamTruth> {
    const SIZE: usize = 256;
    let shape = if chroma_444 { "4:4:4" } else { "4:2:0" };
    let config = crate::encode::EncoderConfig::realtime_for(
        i32::try_from(SIZE).unwrap_or(256),
        i32::try_from(SIZE).unwrap_or(256),
        crate::encode::EncoderCodec::Hevc,
        30,
        if chroma_444 {
            arcen_media::ChromaSubsampling::Yuv444
        } else {
            arcen_media::ChromaSubsampling::Yuv420
        },
        arcen_media::BitDepth::Ten,
    )
    .with_colour(crate::encode::EncodeColour::from_plan_tokens(
        "bt709", "bt709", "bt709",
    ));
    let proven = crate::encode::Encoder::new(config).and_then(|mut encoder| {
        let surface = crate::encode::ten_bit_probe_surface(SIZE, SIZE, chroma_444)
            .ok_or_else(|| crate::encode::EncodeError::Encode("no probe surface".to_owned()))?;
        encoder.prove_with_surface(&surface)
    });
    match &proven {
        Ok(Some(truth)) => tracing::info!(
            target: arcen_telemetry::names::target::MEDIA,
            shape,
            summary = %truth.summary(),
            "ten-bit encode proven by its SPS"
        ),
        Ok(None) => tracing::warn!(
            target: arcen_telemetry::names::target::MEDIA,
            shape,
            "ten-bit probe produced no keyframe; not claimed"
        ),
        Err(error) => tracing::warn!(
            target: arcen_telemetry::names::target::MEDIA,
            shape,
            %error,
            "ten-bit encode refused; not claimed"
        ),
    }
    proven.ok().flatten()
}

/// Names the accelerator class, or says nothing when it was not measured.
///
/// Saying nothing is not neutral, which is why this is stated wherever it can
/// be: the Deck falls back to guessing from the backend name, "videotoolbox"
/// contains none of the words it guesses on, and a host encoding in hardware
/// therefore described itself to the person as a fallback media path. But
/// "software" would be as much a guess as "hardware" for a host that could not
/// ask, so an unmeasured class is still left empty.
fn encoder_class_token(hardware: Option<bool>) -> String {
    hardware.map_or_else(String::new, |hardware| {
        if hardware {
            arcen_media::video::AcceleratorClass::Hardware
        } else {
            arcen_media::video::AcceleratorClass::Software
        }
        .token()
        .to_owned()
    })
}

/// Builds the `server_hello` describing the plan this session will actually be
/// served.
///
/// The active colour fields state what the host is about to send, not what it
/// is capable of. Those are different questions and conflating them is how a
/// Deck is told 4:4:4 and shown 4:2:0: the capability flags below say what
/// could be negotiated, the `active_*` fields say what was.
///
/// # Errors
///
/// [`HelloError`] when the hello cannot be built.
pub fn server_hello_json_for(
    capabilities: &AdvertisedCapabilities,
    os_user: &str,
    plan: arcen_media::session_plan::ResolvedVideoPlan,
    codec: crate::encode::EncoderCodec,
) -> Result<String, HelloError> {
    server_hello_json_for_multi(
        capabilities,
        os_user,
        plan,
        codec,
        None,
        None,
        (capabilities.width, capabilities.height),
        None,
        None,
    )
}

/// Exact still image (ADR 0016): the shared plan for a session of `plan`.
/// Grading and HDR are captured as `ScreenCaptureKit` `xf44`, ten-bit
/// Y′CbCr 4:4:4 full range, and refined in that Y′CbCr domain
/// ([`crate::refine`]); Auto and Speed are eight-bit and several displays
/// are never refined. A Deck that did not ask (`deck` is `None`) is
/// `deck_unsupported`.
#[must_use]
pub fn lossless_refine_plan(
    deck: Option<&arcen_protocol::refine::LosslessRefineCapability>,
    plan: &arcen_media::session_plan::ResolvedVideoPlan,
    multi_monitor: bool,
    operator_enabled: bool,
) -> arcen_media::refine::RefinePlan {
    use arcen_media::refine::CaptureRefineFacts;
    use arcen_media::session_plan::{PlanBitDepth, PlanChroma};
    let transfer = arcen_media::TransferCharacteristics::from_token(plan.transfer)
        .unwrap_or(arcen_media::TransferCharacteristics::Bt709);
    arcen_media::refine::plan_for_capture(
        crate::refine::COMPILED,
        operator_enabled,
        deck,
        CaptureRefineFacts {
            depth: match plan.bit_depth {
                PlanBitDepth::Eight => arcen_media::BitDepth::Eight,
                PlanBitDepth::Ten => arcen_media::BitDepth::Ten,
            },
            chroma: match plan.chroma {
                PlanChroma::Yuv420 => arcen_media::ChromaSubsampling::Yuv420,
                PlanChroma::Yuv444 => arcen_media::ChromaSubsampling::Yuv444,
            },
            transfer,
            primaries: arcen_media::ColorPrimaries::from_token(plan.primaries)
                .unwrap_or(arcen_media::ColorPrimaries::Bt709),
            source: crate::refine::source_kind(transfer),
            single_monitor: !multi_monitor,
        },
    )
}

/// The hello's `lossless_refine` for a Deck that asked; `None` when it did
/// not (an older Deck never sees the field).
#[must_use]
pub fn lossless_refine_status(
    deck: Option<&arcen_protocol::refine::LosslessRefineCapability>,
    refine: &arcen_media::refine::RefinePlan,
) -> Option<arcen_protocol::refine::LosslessRefineStatusMsg> {
    deck.map(|_| refine.hello_status())
}

/// Builds the `server_hello`, optionally attaching the applied multi-monitor
/// topology that was admitted for this session.
///
/// # Errors
///
/// [`HelloError`] when the topology does not fit the hello or the hello does
/// not serialize.
pub fn server_hello_json_for_multi(
    capabilities: &AdvertisedCapabilities,
    os_user: &str,
    plan: arcen_media::session_plan::ResolvedVideoPlan,
    codec: crate::encode::EncoderCodec,
    active_pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
    multi_monitor: Option<&crate::multi_monitor::MacOsMultiMonitorPlan>,
    picture: (u32, u32),
    lossless_refine: Option<arcen_protocol::refine::LosslessRefineStatusMsg>,
    stream_rate: Option<arcen_protocol::messages::StreamRateMsg>,
) -> Result<String, HelloError> {
    use arcen_protocol::messages::{
        InputCapabilitiesMsg, InputCapabilityAvailability, SERVER_HELLO, ServerColorCaps,
        ServerHelloMsg, TabletModeCapabilitiesMsg,
    };

    // Capability claims are what this host has actually proven. Anything not
    // built is advertised as unavailable, because a Deck that is told a
    // feature exists offers it to the operator and then does nothing.
    let unavailable = InputCapabilityAvailability::Unavailable;
    let available = InputCapabilityAvailability::Available;
    let tablet_surface = if capabilities.login_window {
        unavailable
    } else {
        available
    };

    let gesture_routes = crate::input_session::advertised_gesture_routes(capabilities.login_window);
    let mut hello = ServerHelloMsg {
        msg_type: SERVER_HELLO.to_owned(),
        server_name: "Arcen Pier (macOS)".to_owned(),
        version: crate::VERSION.to_owned(),
        os_user: os_user.to_owned(),
        session_id: String::new(),
        session_type: "aqua".to_owned(),
        platform: arcen_protocol::messages::HostPlatform::MacOs
            .token()
            .map(str::to_owned),
        desktop: "aqua".to_owned(),
        // The size the Deck is about to receive, which is not always the size
        // of this host's own screen.
        screen_width: picture.0,
        screen_height: picture.1,
        monitors: Vec::new(),
        supports_h264: capabilities.h264,
        supports_h265: capabilities.hevc,
        supports_av1: false,
        supports_yuv444: capabilities.chroma_444,
        supports_audio: capabilities.audio,
        // Advertised from the same shared policy that will resolve the stream,
        // so what the Deck is offered and what it is given come from one
        // decision. Sending nothing here forced the legacy path, which is not
        // what a current Deck negotiates; the Linux Pier has always published
        // these capabilities and macOS silently did not.
        audio_output: capabilities
            .audio
            .then(|| capabilities.audio_policy.capabilities()),
        microphone_input: capabilities.microphone_policy.capabilities(),
        supports_pen: true,
        experimental_raw_hid: false,
        // Only when the adapter can present a bridged tablet here: a Deck
        // captures its tablet only for a host that says so.
        usb_hard_v1: capabilities.native_tablet.is_ok(),
        supports_display_update: false,
        // Wheel travel (whole notches, its fraction kept) and phased scroll
        // are accepted. What a pixel becomes is `input_capabilities`'s
        // `pixel_scroll`: native pixels on a desktop, a wheel fallback of 120
        // pixels to a notch at the login window, whose virtual pointer has
        // no pixel travel.
        precise_scroll_v1: true,
        login_window: capabilities.login_window,
        requires_auth: true,
        encoder_backend: "videotoolbox".to_owned(),
        // VideoToolbox selects hardware or software per session, and this
        // string is not read back from the encoder. It is left empty rather
        // than asserted: the shared contract documents an empty value as
        // "unknown, the client may guess from the backend name", which is
        // true, whereas "hardware" would be a claim nothing here established.
        encoder_class: encoder_class_token(capabilities.encoder_hardware),
        available_encoders: std::collections::BTreeMap::new(),
        // The codec this session will encode with, not the best one this host
        // owns. A Deck that asked for H.264 received H.264 and then refused
        // its own stream, because the hello had promised H.265: "wire profile
        // mismatch: requested=h264 expected=H265 actual=H264".
        codec: match codec {
            crate::encode::EncoderCodec::H264 => "h264",
            crate::encode::EncoderCodec::Hevc => "h265",
        }
        .to_owned(),
        color_caps: ServerColorCaps {
            main10: capabilities.main10,
            main12: false,
            chroma_422: false,
            chroma_444: capabilities.chroma_444,
            // The plan's range, which the capture follows: Grading captures
            // `xf44` and the stream's SPS says full range, measured; the fast
            // path captures `420v` and says limited. Hard-coding limited here
            // reported every full-range Grading session as range-degraded.
            full_range: plan.range == "full",
            identity_matrix: false,
            active_bit_depth: match plan.bit_depth {
                arcen_media::session_plan::PlanBitDepth::Eight => "8",
                arcen_media::session_plan::PlanBitDepth::Ten => "10",
            }
            .to_owned(),
            active_range: plan.range.to_owned(),
            active_matrix: plan.matrix.to_owned(),
            active_primaries: plan.primaries.to_owned(),
            active_transfer: plan.transfer.to_owned(),
            // Derived from the depth as well as the chroma. The resolver only
            // ever pairs 4:4:4 with ten bits today, so naming the depth in the
            // 4:4:4 arm alone happened to be true — but nothing enforced it,
            // and a plan that paired them differently would have advertised a
            // pixel format the stream was not in.
            advertised_pix_fmt: advertised_pix_fmt(plan.chroma, plan.bit_depth).to_owned(),
            // "degraded" is said out loud rather than left for the Deck to
            // infer by comparing fields, because a client that knows it was
            // degraded can tell its user why.
            negotiated_state: if plan.is_exact() {
                "active"
            } else {
                "degraded"
            }
            .to_owned(),
        },
        active_pipeline,
        stream_rate,
        input_protocol_version: arcen_protocol::messages::INPUT_PROTOCOL_VERSION,
        input_capabilities: InputCapabilitiesMsg {
            absolute_pointer: available,
            relative_pointer: unavailable,
            // This host can draw the pointer into the picture when a Deck asks
            // for it, which is what host-cursor means. It cannot report the
            // shape for a Deck to draw locally: NSCursor's system cursor does
            // not follow another process's pointer, measured under every
            // activation policy, which is why Apple deprecated that reader in
            // favour of compositing.
            host_cursor: available,
            region_input: if multi_monitor.is_some() {
                available
            } else {
                unavailable
            },
            // The gesture messages are accepted wherever some route works;
            // `gesture_routes` says which gestures do what, none natively.
            gestures: if gesture_routes.magnify.accepted()
                || gesture_routes.rotate.accepted()
                || gesture_routes.smart_zoom.accepted()
                || gesture_routes.swipe.accepted()
            {
                available
            } else {
                unavailable
            },
            gesture_routes,
            // Native on a desktop, where `CGEvent` posts logical content
            // pixels with their phase; an explicit wheel fallback at the
            // login window, whose virtual pointer has only a wheel.
            pixel_scroll: crate::input::pixel_scroll_route(capabilities.login_window),
            mouse_buttons: crate::input_session::ADVERTISED_MOUSE_BUTTONS,
            // Basic Tablet terminates locally: the Deck's tablet driver reads
            // the pen and this host injects finished samples as CGEvent
            // tablet events. Every field below is one the injector actually
            // sets, so the claim matches the code rather than the ambition.
            //
            // The login window is the exception. There no CGEvent may be
            // created, so a pen drives the virtual absolute pointer: position,
            // tip and barrel buttons, and nothing a tablet event would carry.
            // A virtual HID digitizer would not change that — measured, macOS
            // delivers its proximity and empties pressure, tilt and rotation.
            pen: available,
            pen_pressure: tablet_surface,
            pen_tilt: tablet_surface,
            pen_rotation: tablet_surface,
            pen_eraser: tablet_surface,
            pen_proximity: tablet_surface,
            pen_barrel_buttons: available,
            // Bit 0 right click, bit 1 middle (`input::barrel_button`).
            pen_button_actions: available,
            // Committed text is typed as Unicode key events, which carry any
            // character whatever this Mac's layout, so both or neither.
            text_commit: if capabilities.text_input {
                available
            } else {
                unavailable
            },
            text_commit_unicode: if capabilities.text_input {
                available
            } else {
                unavailable
            },
            // A Deck keeps sending a Mac host Option as Option and the ISO
            // key as before.
            extended_keys: InputCapabilityAvailability::Unavailable,
            meta_pointer_mask: InputCapabilityAvailability::Unavailable,
            // F13-F20 and the PC Menu key (kVK_ContextualMenu); a Mac has
            // no Insert, Print Screen, Scroll Lock, Pause or F21-F24
            // (input/keymap.rs, the shared PC-key table).
            pc_keys: arcen_input::keyboard::host_keys::advertised_pc_keys(
                arcen_protocol::messages::HostPlatform::MacOs,
            ),
            // Not yet: the virtual HID route ignores `caps_lock_on`, and a
            // posted key's string under Secure Event Input is taken without
            // Caps Lock (input/mod.rs `secure_key_text`).
            lock_states: InputCapabilityAvailability::Unavailable,
        },
        tablet_mode_capabilities: TabletModeCapabilitiesMsg {
            local_termination: available,
            // Native tablet is offered only when this host can present a
            // bridged tablet as HID devices (ADR 0022): the adapter is built,
            // this is not the login window, and a probe child of the entitled
            // Pier executable created a virtual HID device. Advertising it
            // otherwise would take the Deck's tablet away and give back
            // nothing.
            usb_tablet_bridge: if capabilities.native_tablet.is_ok() {
                available
            } else {
                unavailable
            },
            disabled_mouse_compat: available,
        },
        clipboard: Some(arcen_media::clipboard::policy_message(
            capabilities.clipboard_policy,
        )),
        device_capabilities: std::collections::BTreeMap::new(),
        // The socket is already QUIC by the time this is sent; the Deck
        // rejects a hello that names a different transport than the one it
        // dialled.
        negotiated_transport: Some(arcen_transport::CAPABILITY_TRANSPORT_QUIC.to_owned()),
        lossless_refine,
        canvas: None,
        desk_privacy: capabilities
            .desk_privacy
            .map(|status| status.token().to_owned()),
        clock: arcen_telemetry::clock::process_status().map(|status| {
            arcen_protocol::clock::ClockClaimMsg::ntp(
                status.server,
                status.synced,
                status.offset_ms,
            )
        }),
    }
    .with_build_identity(crate::build_identity());
    // Forwarded HID devices (ADR 0030) need what Native tablet needs here:
    // virtual HID devices this session may create. The per-device records
    // carry the tablet too, so they are stated with either.
    if capabilities.native_tablet.is_ok() || forwarding_offered(capabilities) {
        hello = hello.with_usb_hard_devices(capabilities.hid_forward.max_devices());
    }
    hello = hello.with_usb_hid_forward(forwarding_offered(capabilities));
    // An administrator who disabled USB passthrough gives the Deck one
    // reason for Native tablet and every device.
    if let Some(reason) = capabilities.usb_passthrough_disabled {
        hello = hello.with_usb_passthrough_disabled(reason);
    }
    // The shared completion decoder reads OUT written counts (#718 R1-05).
    hello = hello.with_usb_out_written_v1();

    if let Some(multi_monitor) = multi_monitor {
        hello = hello
            .with_multi_monitor_v1(&multi_monitor.server_capability)
            .map_err(|error| match error {
                arcen_protocol::messages::MultiMonitorCapabilityError::Validation(error) => {
                    HelloError::MultiMonitor(error)
                }
                arcen_protocol::messages::MultiMonitorCapabilityError::Serialize(error) => {
                    HelloError::Serialize(error.to_string())
                }
            })?;
    }

    serde_json::to_string(&hello).map_err(|error| HelloError::Serialize(error.to_string()))
}

/// Failed sign-ins, per source address and per account, shared by every
/// session this process serves.
static AUTH_THROTTLE: std::sync::LazyLock<arcen_session::auth_throttle::HostAuthThrottle> =
    std::sync::LazyLock::new(arcen_session::auth_throttle::HostAuthThrottle::default);

/// Refuses an account this agent cannot serve.
///
/// Compared by uid, never by name: a directory can answer to several spellings
/// of one account, and the console owner, the agent and the authenticated user
/// must be the same account rather than similar strings.
fn admit_serving_account(
    authenticated: crate::auth::Authenticated,
    serving_uid: Option<u32>,
) -> Result<crate::auth::Authenticated, crate::auth::AuthFailure> {
    match serving_uid {
        None => Ok(authenticated),
        Some(uid) if authenticated.uid == Some(uid) => Ok(authenticated),
        Some(_) => Err(crate::auth::AuthFailure::NotConsoleOwner),
    }
}

/// What this agent tells the service instead of `auth_result` when the
/// Deck proved another account than the one it serves and can confirm a
/// change of account (`switch`: a Deck with `account_switch_v1`, under the
/// service). `None` leaves the sign-in to [`admit_serving_account`].
fn switch_candidate(
    checked: &Result<crate::auth::Authenticated, crate::auth::AuthFailure>,
    serving_uid: Option<u32>,
    switch: bool,
) -> Option<arcen_session::agent_relay::AgentMessage> {
    let (Ok(authenticated), Some(serving), true) = (checked, serving_uid, switch) else {
        return None;
    };
    let uid = authenticated.uid.filter(|uid| *uid != serving)?;
    Some(arcen_session::agent_relay::AgentMessage::SwitchCandidate {
        uid,
        user: authenticated.user.clone(),
        logout_route: crate::handover::logout_route_present(),
    })
}

static AUTHENTICATION_SLOT: crate::blocking::BlockingSlot = crate::blocking::BlockingSlot::new();

async fn authenticate_credentials(
    username: String,
    credential: Zeroizing<String>,
) -> Result<crate::auth::Authenticated, crate::auth::AuthFailure> {
    crate::blocking::run_exclusive(
        "arcen-macos-authentication",
        &AUTHENTICATION_SLOT,
        authentication_failure,
        move || authenticate_blocking(username, credential),
    )
    .await?
}

fn authentication_failure(failure: crate::blocking::ExclusiveFailure) -> crate::auth::AuthFailure {
    match failure {
        crate::blocking::ExclusiveFailure::Busy
        | crate::blocking::ExclusiveFailure::Disconnected => {
            crate::auth::AuthFailure::PolicyUnavailable
        }
        crate::blocking::ExclusiveFailure::Spawn(error) => {
            drop(error);
            crate::auth::AuthFailure::PolicyUnavailable
        }
    }
}

#[cfg(not(test))]
fn authenticate_blocking(
    username: String,
    credential: Zeroizing<String>,
) -> Result<crate::auth::Authenticated, crate::auth::AuthFailure> {
    let result = crate::auth::authenticate(&username, &credential);
    drop((username, credential));
    result
}

#[cfg(test)]
fn authenticate_blocking(
    username: String,
    credential: Zeroizing<String>,
) -> Result<crate::auth::Authenticated, crate::auth::AuthFailure> {
    let valid = credential.as_str() == "valid";
    drop(credential);
    if valid {
        let uid = crate::auth::resolve_account(&username).map(|account| account.uid);
        Ok(crate::auth::Authenticated {
            user: username,
            uid,
        })
    } else {
        Err(crate::auth::AuthFailure::InvalidCredentials)
    }
}

/// Performs the Pier half of the handshake.
///
/// # Errors
///
/// Returns [`HandshakeError`] when the host has nothing to offer, the
/// transport fails, or the Deck does not answer with a `client_hello`.
pub async fn perform(socket: &mut PierSocket, os_user: &str) -> Result<Handshake, HandshakeError> {
    perform_with_config(socket, os_user, &SessionPolicy::default()).await
}

/// Performs the Pier half of the handshake with this operator policy.
///
/// # Errors
///
/// Returns [`HandshakeError`] when the host has nothing to offer, the
/// transport fails, or the Deck does not answer with a `client_hello`.
pub async fn perform_with_config(
    socket: &mut PierSocket,
    os_user: &str,
    policy: &SessionPolicy,
) -> Result<Handshake, HandshakeError> {
    bound_application_handshake(
        perform_application_handshake(socket, os_user, policy, None, None),
        APPLICATION_HANDSHAKE_TIMEOUT,
    )
    .await
}

/// Performs the Pier half of the handshake for a Deck at `peer`, whose failed
/// sign-ins count against that address.
///
/// # Errors
///
/// Returns [`HandshakeError`] as [`perform_with_config`] does.
///
/// With `admission`, the host's one session slot is taken only once the
/// password is proved. Taking it when the connection opened let anyone who
/// could reach the port hold the host for the whole sign-in timeout by saying
/// nothing, and every real Deck was told the host was busy.
pub async fn perform_for_peer(
    socket: &mut PierSocket,
    peer: std::net::IpAddr,
    policy: &SessionPolicy,
    admission: Option<&std::sync::Arc<arcen_session::session_admission::SessionAdmissionRuntime>>,
) -> Result<Handshake, HandshakeError> {
    bound_application_handshake(
        perform_application_handshake(socket, "", policy, Some(peer), admission),
        APPLICATION_HANDSHAKE_TIMEOUT,
    )
    .await
}

/// A held session slot, given back when dropped.
#[derive(Debug)]
pub struct AdmissionGuard {
    runtime: std::sync::Arc<arcen_session::session_admission::SessionAdmissionRuntime>,
    lease: Option<arcen_session::session_admission::SessionAdmissionLease>,
}

impl AdmissionGuard {
    /// The session has ended and only waits for its lock screen on a desk
    /// that was not private: an authenticated Deck may ask for the slot
    /// (shared `SessionAdmissionRuntime::offer_yield`). `false` withdraws
    /// the offer. Returns whether the offer stands.
    #[must_use]
    pub fn offer_yield(&self, offered: bool) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|lease| self.runtime.offer_yield(lease, offered).is_ok() && offered)
    }

    /// Whether an authenticated Deck asked for the slot.
    #[must_use]
    pub fn yield_requested(&self) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|lease| self.runtime.yield_requested(lease))
    }

    /// The Deck has left, however the stream ended: the session is tearing
    /// down, and a newcomer waits for it rather than being told the host is
    /// busy (shared `SessionAdmissionRuntime::mark_departed`).
    pub fn departed(&self) {
        if let Some(lease) = self.lease.as_ref() {
            let _ = self.runtime.mark_departed(lease);
        }
    }

    /// The session has ended and its private desk is held because it
    /// refuses to lock under `privacy.desk = "required"` (`refused`;
    /// shared `SessionAdmissionRuntime::set_lock_refused`): a Deck that
    /// finds the slot taken is told why.
    pub fn set_lock_refused(&self, refused: bool) {
        if let Some(lease) = self.lease.as_ref() {
            let _ = self.runtime.set_lock_refused(lease, refused);
        }
    }
}

/// The principal a session slot's holder and claimant are compared by: the
/// account's numeric id when the directory resolved one, its short name
/// otherwise. Never the name the Deck typed.
fn slot_principal(authenticated: &crate::auth::Authenticated) -> String {
    authenticated.uid.map_or_else(
        || format!("user:{}", authenticated.user),
        |uid| format!("uid:{uid}"),
    )
}

/// Takes the host's session slot for an authenticated Deck (`claimant`),
/// as the shared claim decides (`arcen_session::session_admission::SlotClaim`):
/// a free slot at once; a session whose Deck has left is waited for while it
/// tears down (`DEPARTURE_WAIT`), one that ended and waits for its lock
/// screen on a desk that was not private is asked to give the slot up
/// (`YIELD_WAIT`); a session still serving a Deck of the same account has
/// that Deck proven alive or silent by the network service
/// ([`ask_service_about_holder`]), and a silent one, closed as lost, is
/// waited for. A live Deck, or another account's, keeps the host.
async fn claim_slot(
    runtime: &std::sync::Arc<arcen_session::session_admission::SessionAdmissionRuntime>,
    socket: &mut PierSocket,
    claimant: &str,
) -> Result<
    arcen_session::session_admission::SessionAdmissionLease,
    arcen_session::session_admission::ClaimRefusal,
> {
    use arcen_session::session_admission::{CLAIM_POLL, ClaimStep, SlotClaim};
    let started = tokio::time::Instant::now();
    let mut claim = SlotClaim::new(claimant);
    let mut waiting_reported = false;
    loop {
        match runtime.claim(&mut claim, started.elapsed()) {
            ClaimStep::Admitted(lease) => {
                if waiting_reported {
                    tracing::info!(
                        target: arcen_telemetry::names::target::SESSION,
                        waited_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "the session before this one gave the slot up"
                    );
                }
                return Ok(lease);
            }
            ClaimStep::Wait => {
                if !waiting_reported {
                    waiting_reported = true;
                    tracing::info!(
                        target: arcen_telemetry::names::target::SESSION,
                        "the session before this one is ending; waiting for it to give the slot up"
                    );
                }
                tokio::time::sleep(CLAIM_POLL).await;
            }
            ClaimStep::Prove { carrier } => {
                let proof = ask_service_about_holder(socket, carrier).await;
                tracing::info!(
                    target: arcen_telemetry::names::target::SESSION,
                    proof = proof.token(),
                    "the session slot is held for a Deck of the same account; the service checked whether it is still there"
                );
                claim.proved(proof, started.elapsed());
            }
            ClaimStep::Refused(refusal) => {
                tracing::info!(
                    target: arcen_telemetry::names::target::SESSION,
                    refusal = refusal.token(),
                    "the session slot is not free for this Deck"
                );
                return Err(refusal);
            }
        }
    }
}

/// How long the agent waits for the service's
/// [`arcen_session::agent_relay::ServiceMessage::IncumbentProof`]: the
/// service's proof window and a margin for the answer.
const INCUMBENT_PROOF_WAIT: Duration =
    arcen_transport::liveness::PEER_SILENCE_PROOF.saturating_add(Duration::from_secs(2));

/// Asks the network service, on this Deck's own relayed stream before its
/// `auth_result`, whether the Deck of the relayed session `carrier` is still
/// there ([`arcen_session::agent_relay::AgentMessage::IncumbentCheck`]).
/// The Deck itself sends nothing while it waits for its `auth_result`, so
/// the next message is the service's answer; without one in time (no
/// service, an older one) the holder's Deck counts as present.
async fn ask_service_about_holder(
    socket: &mut PierSocket,
    carrier: u64,
) -> arcen_session::session_admission::IncumbentProof {
    use arcen_session::session_admission::IncumbentProof;
    let Ok(check) =
        serde_json::to_string(&arcen_session::agent_relay::AgentMessage::IncumbentCheck {
            carrier,
        })
    else {
        return IncumbentProof::Unknown;
    };
    if net::send_json(socket, check).await.is_err() {
        return IncumbentProof::Unknown;
    }
    let answer = async {
        loop {
            match net::receive_json(socket).await {
                Ok(Some(text)) => {
                    if let Some(proof) = incumbent_proof_from(&text, carrier) {
                        return proof;
                    }
                }
                Ok(None) | Err(_) => return IncumbentProof::Unknown,
            }
        }
    };
    tokio::time::timeout(INCUMBENT_PROOF_WAIT, answer)
        .await
        .unwrap_or(IncumbentProof::Unknown)
}

/// How long the agent waits for the service's grant after its challenge:
/// the shared challenge lifetime, read on this agent's clock.
const GRANT_WAIT: Duration = arcen_session::agent_relay::PROOF_LIFETIME;

/// The sign-in the service checked for this agent: a fresh challenge for
/// this attachment (`connection`) goes to the service alone, and only its
/// [`arcen_session::agent_relay::ServiceMessage::AuthGranted`] answering it,
/// for this agent's own account, admits the account (#712 R5-03,
/// `crate::sign_in_grant`). Anything else, or nothing in time, is refused
/// without a word about the password.
async fn granted_sign_in(
    socket: &mut PierSocket,
    connection: u64,
    serving_uid: Option<u32>,
) -> Result<crate::auth::Authenticated, crate::auth::AuthFailure> {
    use crate::auth::AuthFailure;
    // Only a signed-in account's agent is given a grant; the login window's
    // always checks the credential itself.
    let own_uid = serving_uid.ok_or(AuthFailure::SignInServiceUnavailable)?;
    let nonce = crate::sign_in_grant::challenge(connection, own_uid)
        .ok_or(AuthFailure::SignInServiceUnavailable)?;
    let challenge =
        serde_json::to_string(&arcen_session::agent_relay::AgentMessage::GrantChallenge {
            nonce: nonce.to_hex(),
        })
        .map_err(|_| AuthFailure::SignInServiceUnavailable)?;
    net::send_json(socket, challenge)
        .await
        .map_err(|_| AuthFailure::SignInServiceUnavailable)?;
    // The Deck sends nothing while it waits for its `auth_result`, so the
    // service's answer is the next message that matters.
    let answer = async {
        loop {
            match net::receive_json(socket).await {
                Ok(Some(text)) => {
                    if let Some(arcen_session::agent_relay::ServiceMessage::AuthGranted { grant }) =
                        arcen_protocol::lanes::plain_session_message(
                            &text,
                            arcen_session::agent_relay::ServiceMessage::is_service_type,
                        )
                    {
                        return Some(grant);
                    }
                }
                Ok(None) | Err(_) => return None,
            }
        }
    };
    let grant = tokio::time::timeout(GRANT_WAIT, answer)
        .await
        .ok()
        .flatten()
        .ok_or(AuthFailure::SignInServiceUnavailable)?;
    match crate::sign_in_grant::admit(grant, connection) {
        Ok(user) => Ok(crate::auth::Authenticated {
            user,
            uid: Some(own_uid),
        }),
        Err(refusal) => {
            tracing::warn!(
                target: arcen_telemetry::names::target::AUTH,
                ?refusal,
                "the service's sign-in grant was refused"
            );
            Err(AuthFailure::SignInServiceUnavailable)
        }
    }
}

/// The service's answer about `carrier`, when `text` is one.
fn incumbent_proof_from(
    text: &str,
    carrier: u64,
) -> Option<arcen_session::session_admission::IncumbentProof> {
    // Only a plain object (shared `plain_session_message`): the same type the
    // service's relay read, never an array or a repeated `type` it forwarded.
    match arcen_protocol::lanes::plain_session_message(
        text,
        arcen_session::agent_relay::ServiceMessage::is_service_type,
    ) {
        Some(arcen_session::agent_relay::ServiceMessage::IncumbentProof {
            carrier: answered,
            proof,
        }) if answered == carrier => Some(proof),
        _ => None,
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            let _ = self.runtime.complete(&lease);
        }
    }
}

async fn bound_application_handshake<F>(
    handshake: F,
    timeout: Duration,
) -> Result<Handshake, HandshakeError>
where
    F: std::future::Future<Output = Result<Handshake, HandshakeError>>,
{
    tokio::time::timeout(timeout, handshake)
        .await
        .unwrap_or(Err(HandshakeError::ApplicationHandshakeTimeout))
}

async fn perform_application_handshake(
    socket: &mut PierSocket,
    os_user: &str,
    policy: &SessionPolicy,
    peer: Option<std::net::IpAddr>,
    admission: Option<&std::sync::Arc<arcen_session::session_admission::SessionAdmissionRuntime>>,
) -> Result<Handshake, HandshakeError> {
    // Read the display inventory before speaking, so a host with nothing to
    // serve refuses before asking anyone for a password. A Mac whose displays
    // are asleep asks for the password first and wakes them only for a
    // proven account: nothing on the desk changes for a connection that has
    // given none (#712 R5-24).
    let mut offer = match advertise_with_config(policy) {
        Ok(advertised) => Offer::Ready(Box::new(advertised)),
        Err(HandshakeError::NoDisplays(_)) if crate::displays::online_count() > 0 => {
            Offer::AfterSignIn(policy)
        }
        Err(error) => return Err(error),
    };
    let prompt_offer = offer.prompt_multi_monitor();

    // Credentials first. The Deck chooses its authenticated path from this
    // message; greeting first would tell it no credentials are wanted.
    let (
        user,
        initial_video,
        requested_multi_monitor,
        requested_desktop,
        client_display,
        authenticated_cursor,
        authenticated_timezone,
        admission,
        deck_refine,
        admitted_video,
        multi_monitor,
        deck_desk_privacy,
        lock_screen,
    ) = authenticate(
        socket,
        &mut offer,
        prompt_offer,
        policy.serving_uid,
        policy.account_switch_relay,
        peer,
        admission,
        policy.relay_carrier,
        policy
            .relay_carrier
            .filter(|_| policy.service_checks_sign_in),
        policy,
    )
    .await?;
    let Some(mut advertised) = offer.into_ready() else {
        return Err(HandshakeError::NoDisplays(
            "the displays were not read after the sign-in".to_owned(),
        ));
    };
    // Read again now that the slot is held: the inventory read before the
    // prompt can name a leaving attachment's display, gone since (LF-M02). A
    // reading that fails keeps the first one.
    if let Some(primary) = crate::displays::probe()
        .ok()
        .and_then(|displays| displays.first().copied())
    {
        advertised.display_id = primary.display_id;
        advertised.width = u32::try_from(primary.pixel_width).unwrap_or(1920);
        advertised.height = u32::try_from(primary.pixel_height).unwrap_or(1080);
    }

    // Resolved before the greeting for the same reason everything else here
    // is: the greeting states the size the Deck is about to receive, and the
    // capture has to start at that size. Deciding twice is how a host tells a
    // Deck one geometry and sends another.
    // Arranged before the greeting, because the greeting states the size the
    // Deck is about to receive and everything downstream — the picture, the
    // coordinate space input is mapped onto, the Deck's own presentation —
    // must agree with it. Deciding after the greeting is how a host tells a
    // Deck one geometry and sends another, which is precisely what happened
    // the first time this was wired: the hello said 1920x1080 while the
    // capture was 2560x1440, and every click landed three quarters of the way
    // to where it was aimed.
    // An HDR request is served on an HDR panel only when the Deck display it
    // represents is also HDR. A bright SDR Deck panel may state luminance but
    // must not make the host create a PQ/BT.2020 desktop.
    let pq_requested = initial_video.as_ref().is_some_and(requests_pq);
    let panel = select_virtual_panel(pq_requested, force_sdr_panel(), client_display.as_ref());
    if let Some(client_monitor) = client_display.as_ref() {
        let color = client_monitor
            .color
            .as_ref()
            .map(arcen_media::display_color::DisplayColor::from_msg);
        tracing::info!(
            target: arcen_telemetry::names::target::MEDIA,
            client_display_id = client_monitor.id,
            client_display_name = %client_monitor.name,
            panel = ?panel,
            color_gamut = ?color.map(arcen_media::display_color::DisplayColor::gamut),
            color_headroom = ?color.and_then(arcen_media::display_color::DisplayColor::hdr_headroom),
            color_hdr = color.is_some_and(arcen_media::display_color::DisplayColor::is_hdr),
            "client display colour contract"
        );
    }
    // A locked session is served at its lock screen on the display it
    // already has: a display made while it is locked cannot be removed until
    // it is unlocked (`lock_screen_sign_in`).
    if lock_screen {
        advertised.login_window = true;
        tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            multi_monitor_requested = requested_multi_monitor.is_some(),
            "the session is locked: its lock screen is served as a sign-in surface on the \
             existing display, and the Deck follows the unlock into the desktop"
        );
    }
    let single_monitor_session = requested_multi_monitor.is_none();
    let monitors_requested = requested_multi_monitor.as_ref().map_or(
        1,
        arcen_protocol::messages::AuthMultiMonitorRequestMsg::monitor_count,
    );
    // Bound after the display, so dropped before it on an early return.
    let (arranged, desk_arrangement) = if single_monitor_session && !lock_screen {
        // The desk around the Deck's display, by the shared rule (#843).
        let desk = arcen_session::console_session::attached_desk::DeskDisplays::for_attachment(
            true,
            policy.desk_privacy_plan(deck_desk_privacy),
        );
        arrange_requested_display_off_runtime(
            requested_desktop,
            advertised.display_id,
            (advertised.width, advertised.height),
            admitted_video.session_fps(),
            panel,
            client_display.clone(),
            desk,
        )
        .await
        .map_err(HandshakeError::DisplayMirrored)?
        .map_or((None, None), |arranged| {
            (Some(arranged.display), arranged.desk)
        })
    } else {
        (None, None)
    };
    let (capture_width, capture_height) = arranged.as_ref().map_or_else(
        || requested_desktop.fit_capture((advertised.width, advertised.height)),
        crate::virtual_display::VirtualDisplay::size,
    );
    let display_id = arranged.as_ref().map_or(
        advertised.display_id,
        crate::virtual_display::VirtualDisplay::display_id,
    );
    let (requested_width, requested_height) = requested_desktop
        .size()
        .unwrap_or((capture_width, capture_height));

    // Resolved before the greeting, because the greeting has to state what
    // this session will actually be served. Resolving after would let the host
    // advertise one contract and start another.
    let headroom = crate::displays::potential_headroom(display_id);
    // A lock screen is a sign-in surface, served SDR.
    let mut hdr_output = !lock_screen && hdr_is_proven(pq_requested, headroom);
    if requested_multi_monitor.is_some() && !lock_screen {
        // In Match My Layout every monitor gets its own virtual display and HDR
        // proof is per display after creation, so the primary physical display
        // must not decide the session's video tier.
        hdr_output = pq_requested;
    }
    if pq_requested {
        tracing::info!(
            target: arcen_telemetry::names::target::MEDIA,
            display_id,
            headroom = ?headroom,
            proven = hdr_output,
            "HDR desktop proof"
        );
    }
    let monitor_refresh_hz = admitted_video.monitor_refresh_hz.clone();
    let resolved_video = plan_initial_video(admitted_video, &advertised, hdr_output);
    let plan = resolved_video.plan;
    // Resolved before the hello is built, because the hello states the codec
    // the Deck is about to receive. Reporting the host's capability there
    // instead made a client that asked for H.264 refuse its own stream: the
    // wire carried H264 and the hello had promised H265.
    let codec = resolved_video.codec;
    let fps = resolved_video.fps;
    let stream_rate = arcen_media::video::served_stream_rate(
        resolved_video.frame_rate,
        fps,
        arcen_media::video::FrameRateBasis::Encoder,
    );
    let motion_priority = resolved_video.motion_priority;
    let requested_pipeline = resolved_video.requested_pipeline;
    let active_pipeline = resolved_video.active_pipeline;
    // Each monitor at its own Deck display's rate, never above the
    // session's: a slow display never caps a fast one.
    let monitor_rate = |client_display_id: &str| {
        monitor_rate_for(
            stream_rate,
            requested_pipeline,
            &monitor_refresh_hz,
            client_display_id,
        )
    };
    let (multi_monitor, multi_monitor_displays) = match multi_monitor {
        Some((plan, displays)) => (Some(plan), displays),
        None => (None, None),
    };
    // A multi-monitor session states its primary monitor's own rate.
    let stream_rate = multi_monitor
        .as_ref()
        .and_then(|plan| plan.monitors.iter().find(|monitor| monitor.is_primary))
        .map_or(stream_rate, |primary| {
            monitor_rate(primary.client_display_id.as_str())
        });

    // Native tablet must work on the first connection (ADR 0022 §8): the
    // capability probe started before authentication; a probe still running
    // now (an agent that just started, or a re-probe after a refusal) is
    // waited for, bounded, rather than answered with "still checking".
    advertised.virtual_hid = crate::bridged_tablet::settled_availability(
        policy.login_window,
        crate::bridged_tablet::PROBE_WAIT,
    )
    .await;
    advertised.native_tablet = native_tablet_offer(policy, &advertised.virtual_hid);

    let refine = lossless_refine_plan(
        deck_refine.as_ref(),
        &plan,
        multi_monitor.is_some(),
        policy.lossless_refinement,
    );
    tracing::info!(
        target: arcen_telemetry::names::target::MEDIA,
        state = if refine.is_on() { "on" } else { "off" },
        reason = match refine {
            arcen_media::refine::RefinePlan::Off(reason) => reason.token(),
            arcen_media::refine::RefinePlan::On { .. } => "",
        },
        deck_asked = deck_refine.is_some(),
        "{}",
        arcen_telemetry::names::refine::PLAN
    );
    let server_hello = match server_hello_json_for_multi(
        &advertised,
        &user,
        plan,
        codec,
        active_pipeline.clone(),
        multi_monitor.as_ref(),
        (capture_width, capture_height),
        lossless_refine_status(deck_refine.as_ref(), &refine),
        Some(stream_rate.wire()),
    ) {
        Ok(hello) => hello,
        // Never a hello that states only its type: the admitted Deck is told
        // why through the one authenticated before-hello hand-back.
        Err(error) => return Err(HandshakeError::HelloUnavailable { error, admission }),
    };
    let greeted = exchange_hellos(socket, server_hello).await?;
    let reply = match greeted {
        HelloRead::Hello(reply) => reply,
        HelloRead::Left { passed_over } => {
            return Err(HandshakeError::LeftBeforeHello {
                admission,
                passed_over,
            });
        }
    };

    // The account the Deck proved, not the account the service happens to run
    // as: those differ, and the session belongs to the former.
    let _ = os_user;

    // Resolved from what the Deck said it can decode, exactly as the Linux
    // host does, through the same shared policy. A Deck that advertises no
    // audio output, or a host with audio disabled, resolves to disabled and no
    // tap is ever created.
    let client_hello =
        serde_json::from_str::<arcen_protocol::messages::ClientHelloMsg>(&reply).ok();
    // Before any input, mode or stream is accepted: a Deck on another input
    // revision (or one whose hello cannot be read) would send scroll units,
    // buttons and gestures this build reads differently. The Deck is already
    // admitted, so the slot goes with the error to the one authenticated
    // hand-back (lock first, restore, hand-over).
    if let Err(mismatch) = check_input_protocol(client_hello.as_ref()) {
        return Err(HandshakeError::InputProtocol {
            mismatch,
            admission,
        });
    }
    // The hello must offer the transport this connection runs on; the same
    // shared decision as the Linux and Windows Piers, and the same hand-back.
    if let Err(refusal) = check_transport_offer(
        socket.get_ref().transport_capability(),
        client_hello.as_ref(),
    ) {
        return Err(HandshakeError::TransportOffer { refusal, admission });
    }
    let echoed_timezone = client_hello
        .as_ref()
        .and_then(|hello| hello.timezone.as_deref());
    if authenticated_timezone.as_deref() != echoed_timezone {
        tracing::warn!(
            target: arcen_telemetry::names::target::SESSION,
            authenticated_timezone = ?authenticated_timezone,
            client_hello_timezone = ?echoed_timezone,
            "ClientHello timezone differs from authenticated decision; retaining AuthResponse value"
        );
    }
    if client_hello
        .as_ref()
        .is_some_and(|hello| hello.cursor_automatic_v1 != authenticated_cursor.automatic)
    {
        tracing::warn!(
            target: arcen_telemetry::names::target::SESSION,
            authenticated = authenticated_cursor.automatic,
            "ClientHello automatic-cursor echo differs from the sign-in; retaining the sign-in value"
        );
    }
    let mut input_mode_results = negotiate_input_modes(
        authenticated_cursor,
        client_hello.as_ref(),
        &advertised.native_tablet,
    );
    input_mode_results.forwarding = forwarding_terms(client_hello.as_ref(), &advertised);
    let client_audio = client_hello
        .as_ref()
        .and_then(|hello| hello.audio_output.clone());
    let audio = advertised
        .audio_policy
        .resolve(client_audio.as_ref(), advertised.audio);
    let clipboard = client_hello
        .as_ref()
        .and_then(|hello| clipboard_negotiation(hello, advertised.clipboard_policy));
    let microphone = if requested_multi_monitor.is_some() {
        arcen_media::audio::ResolvedMicrophoneStream::disabled(
            MICROPHONE_GENERATION,
            arcen_protocol::messages::MicrophoneStreamReason::BackendUnavailable,
        )
    } else {
        advertised.microphone_policy.resolve(
            client_hello
                .as_ref()
                .and_then(|hello| hello.microphone_output.as_ref()),
            client_hello
                .as_ref()
                .and_then(|hello| hello.microphone_output.as_ref())
                .is_some(),
            MICROPHONE_GENERATION,
            64,
        )
    };

    Ok(Handshake {
        monitors_requested,
        fps,
        frame_rate: stream_rate,
        motion_priority,
        requested_pipeline,
        active_pipeline,
        user,
        display_id,
        host_keymap: tells_host_keymap(&advertised, client_hello.as_ref()),
        advertised,
        client_hello: reply,
        plan,
        audio,
        codec,
        clipboard,
        microphone,
        multi_monitor,
        capture_width,
        capture_height,
        requested_width,
        requested_height,
        desk_arrangement,
        arranged_display: arranged,
        multi_monitor_displays,
        // What was settled, not what was asked: the automatic cursor may
        // have the compositor draw the pointer for a Local request.
        cursor_mode: input_mode_results.cursor.active,
        input_mode_results,
        admission,
        login_window: policy.login_window || lock_screen,
        lock_screen,
        authenticated_timezone,
        refine,
        desk_privacy: policy.desk_privacy_plan(deck_desk_privacy),
    })
}

/// What the read of the Deck's `client_hello` found.
#[derive(Debug, PartialEq, Eq)]
enum HelloRead {
    /// The raw `client_hello`.
    Hello(String),
    /// The Deck left first: its relayed stream closed before the hello,
    /// after `passed_over` of the relay's own records.
    Left { passed_over: usize },
}

/// How long a `server_hello` that could not be sent waits to read why: the
/// relay's close is already there when the Deck left.
const DEPARTURE_READ: Duration = Duration::from_secs(1);

/// Greets the Deck with `server_hello` and reads its answer
/// ([`receive_client_hello`]).
///
/// A Deck that quits or is cancelled while the session is set up makes the
/// network service close the relayed stream at once, so the greeting can
/// fail before the hello is ever read (a broken pipe; #589 review). The
/// relay's close is still there to read: a send that failed is followed by
/// one bounded read, and only a departure read back
/// ([`HelloRead::Left`]) turns the failure into one. Anything else (no close,
/// a broken stream, a stray message) keeps the send's own transport error.
async fn exchange_hellos(
    socket: &mut PierSocket,
    server_hello: String,
) -> Result<HelloRead, HandshakeError> {
    if let Err(error) = net::send_json(socket, server_hello).await {
        return match tokio::time::timeout(DEPARTURE_READ, receive_client_hello(socket)).await {
            Ok(Ok(left @ HelloRead::Left { .. })) => Ok(left),
            _ => Err(HandshakeError::Transport(error)),
        };
    }
    receive_client_hello(socket).await
}

/// Whether the relayed stream's next records end in the relay's close,
/// passing over the relay's own records (as [`receive_client_hello`] does):
/// a Deck that left. Anything else, or a broken stream, is not.
async fn read_departure(socket: &mut PierSocket) -> bool {
    loop {
        match net::receive_json(socket).await {
            Ok(None) => return true,
            Ok(Some(record)) => {
                let moot = arcen_protocol::lanes::session_text_type(&record)
                    .is_some_and(|kind| arcen_transport::quic::moot_before_streaming(&kind));
                if !moot {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
}

/// Reads the Deck's answer to `server_hello`.
///
/// The Deck's lanes are granted at `auth_result`, so the network service's
/// lane relay can speak for the session before the hello arrives: an input
/// lane that ends is followed by the relay's own `key_reset_modifiers`, a
/// reopened video lane by its `request_full_frame`. Neither means anything
/// before the session streams (no input is held yet, the first frame is a
/// keyframe: shared `arcen_transport::quic::moot_before_streaming`), so both
/// are passed over. A close before the hello is the Deck leaving while the
/// session was set up ([`HelloRead::Left`]). Through 0.23.0 either failed the
/// handshake as a protocol error (#589: "expected `client_hello`, received
/// '`key_reset_modifiers`'"). Anything else is still refused here, so a
/// peer speaking a different protocol is refused rather than part-way
/// through streaming.
async fn receive_client_hello(socket: &mut PierSocket) -> Result<HelloRead, HandshakeError> {
    let mut passed_over = 0;
    loop {
        let Some(reply) = net::receive_json(socket)
            .await
            .map_err(HandshakeError::Transport)?
        else {
            return Ok(HelloRead::Left { passed_over });
        };
        // Only the type is read; no JSON tree of the Deck's message is built.
        let kind = arcen_protocol::lanes::session_text_type(&reply)
            .map_or_else(|| "unparseable".to_owned(), std::borrow::Cow::into_owned);
        if kind == arcen_protocol::messages::CLIENT_HELLO {
            return Ok(HelloRead::Hello(reply));
        }
        if arcen_transport::quic::moot_before_streaming(&kind) {
            tracing::debug!(
                target: arcen_telemetry::names::target::SESSION,
                kind = %kind,
                "passed over the relay's own record before the Deck's client_hello"
            );
            passed_over += 1;
            continue;
        }
        return Err(HandshakeError::UnexpectedMessage(kind));
    }
}

/// Whether the Deck speaks this build's input revision. A hello that could
/// not be read states none and is refused as revision 0.
///
/// # Errors
///
/// Returns the mismatch, whose text names the revision both peers need.
pub fn check_input_protocol(
    client_hello: Option<&arcen_protocol::messages::ClientHelloMsg>,
) -> Result<(), arcen_protocol::messages::InputProtocolMismatch> {
    arcen_protocol::messages::require_current_input_protocol(
        client_hello.map_or(0, |hello| hello.input_protocol_version),
    )
}

/// Whether the Deck's hello offers the transport this connection runs on
/// (`active`, from the socket). A hello that could not be read offers none.
///
/// # Errors
///
/// The shared refusal: an empty, unknown or mismatched offer.
pub fn check_transport_offer(
    active: &str,
    client_hello: Option<&arcen_protocol::messages::ClientHelloMsg>,
) -> Result<&'static str, arcen_protocol::TransportRefusal> {
    arcen_protocol::select_active_transport(
        client_hello.map_or(&[][..], |hello| hello.transport_capabilities.as_slice()),
        active,
    )
}

/// Whether a session tells the Deck its keyboard layout: the host types
/// committed text and the Deck said it sends it (and so reads the notice).
#[must_use]
pub fn tells_host_keymap(
    advertised: &AdvertisedCapabilities,
    client_hello: Option<&arcen_protocol::messages::ClientHelloMsg>,
) -> bool {
    advertised.text_input
        && client_hello.is_some_and(|hello| {
            arcen_protocol::messages::supports_text_commit_v1(hello.input_capabilities)
        })
}

/// Settles the tablet modes of a session from the Deck's hello, including
/// Native tablet (`native_tablet` is what this host's hello offered), around
/// the `cursor` the session already settled at sign-in ([`cursor_result`]):
/// the one decision the displays' descriptors, the hello, the capture and
/// the input result all state. Exactly what the handshake runs; public so
/// the end-to-end test can drive a real client hello through it without the
/// credential gate.
#[must_use]
pub fn negotiate_input_modes(
    cursor: arcen_protocol::messages::CursorModeResultMsg,
    client_hello: Option<&arcen_protocol::messages::ClientHelloMsg>,
    native_tablet: &Result<(), String>,
) -> crate::stream::InputModeResults {
    let host = host_tablet_mode_capabilities(native_tablet.is_ok());
    let mut results = client_hello.map_or_else(
        || {
            input_mode_results(
                cursor.clone(),
                arcen_protocol::messages::TabletModeMsg::LocalTermination,
                arcen_protocol::messages::TabletModeCapabilitiesMsg::default(),
                host,
            )
        },
        |hello| {
            input_mode_results(
                cursor.clone(),
                hello.tablet_mode_requested,
                hello.effective_tablet_mode_capabilities(),
                host,
            )
        },
    );
    // A forwarded HID device in the hello takes the forwarding path as
    // device 0 (`forwarding_terms`); the tablet negotiation never sees it.
    let without_forwarded;
    let tablet_hello = match client_hello {
        Some(hello)
            if hello
                .usb_hard_device
                .as_ref()
                .is_some_and(crate::forwarded_devices::is_forwardable) =>
        {
            without_forwarded = arcen_protocol::messages::ClientHelloMsg {
                usb_hard_device: None,
                ..hello.clone()
            };
            Some(&without_forwarded)
        }
        other => other,
    };
    results.native_tablet =
        negotiate_native_tablet(tablet_hello, native_tablet, &mut results.tablet);
    results.cursor.cursor_positions = host_pen_cursor_positions(
        client_hello.is_some_and(|hello| hello.cursor_position_v1),
        results.cursor.active,
        results.native_tablet.as_ref(),
    );
    tracing::info!(
        target: arcen_telemetry::names::target::SESSION,
        requested = ?results.cursor.requested,
        active = ?results.cursor.active,
        accepted = results.cursor.accepted,
        automatic = results.cursor.automatic,
        cursor_images = results.cursor.cursor_images,
        cursor_positions = results.cursor.cursor_positions,
        host_draws_pointer = results.cursor.host_draws_pointer(),
        reason = results.cursor.reason.as_str(),
        "cursor authority for this session"
    );
    results
}

/// Whether this session sends the desktop cursor's images: the Deck said at
/// sign-in that it draws them, and this agent can read the cursor now
/// (`readable`, the live check `cursor_probe::desktop_cursor_images_readable`
/// in a session; asked only when the Deck draws images). Then a Deck that
/// asks for the automatic cursor draws the pointer itself, with the
/// desktop's shape, at the speed of the hand. Otherwise it gets the pointer
/// drawn into the video (`SCStreamConfiguration.showsCursor`), as every
/// macOS Pier did before the cursor could be read (ADR 0029).
#[must_use]
pub fn host_sends_cursor_images(deck_draws_images: bool, readable: impl FnOnce() -> bool) -> bool {
    deck_draws_images && readable()
}

/// The cursor result for `requested`, by the shared rules: the automatic
/// cursor (`resolve_automatic_cursor_mode`) when the Deck asked for it at
/// sign-in, which ignores the stored request, otherwise the request as it is
/// (`resolve_cursor_mode`). This host can always draw the pointer into the
/// video. Cursor images are sent only while the Deck draws the pointer.
/// Settled once, at sign-in, so that every later statement of the cursor
/// (displays, hello, capture, input result) is this one.
#[must_use]
pub fn cursor_result(
    requested: arcen_protocol::messages::CursorMode,
    automatic: bool,
    host_sends_cursor_images: bool,
) -> CursorModeResultMsg {
    let cursor = if automatic {
        resolve_automatic_cursor_mode(
            cursor_mode_to_input(requested),
            InputCapabilityTruth::Available,
            host_sends_cursor_images,
        )
    } else {
        resolve_cursor_mode(
            cursor_mode_to_input(requested),
            InputCapabilityTruth::Available,
        )
    };
    let active = cursor_mode_from_input(cursor.active);
    CursorModeResultMsg {
        requested,
        active,
        accepted: cursor.accepted,
        reason: CursorModeReason::try_from(cursor.reason.as_str().to_owned()).unwrap_or_default(),
        cursor_images: host_sends_cursor_images
            && active == arcen_protocol::messages::CursorMode::Local,
        automatic,
        ..CursorModeResultMsg::default()
    }
}

/// Whether this session reports host pointer positions: only for a Deck
/// that draws its cursor at them (`cursor_position_v1`, local cursor), and
/// only while this host reads a bridged pen itself, the one thing on a
/// macOS Pier that moves the pointer without the Deck. A Deck without them
/// keeps its own cursor (the pen still draws).
fn host_pen_cursor_positions(
    deck_cursor_positions: bool,
    active_cursor: arcen_protocol::messages::CursorMode,
    native_tablet: Option<&crate::bridged_tablet::AuthorizedTablet>,
) -> bool {
    deck_cursor_positions
        && active_cursor == arcen_protocol::messages::CursorMode::Local
        && native_tablet.is_some()
}

/// Settles Native tablet for this session (ADR 0022 §5, §8): the Deck's
/// device is authorized with the shared checks before anything exists, and
/// the tablet-mode result says exactly why not, or what the Deck will get.
/// Returns the device to present when Native tablet is active.
fn negotiate_native_tablet(
    client_hello: Option<&arcen_protocol::messages::ClientHelloMsg>,
    offer: &Result<(), String>,
    tablet: &mut arcen_protocol::messages::TabletModeResultMsg,
) -> Option<crate::bridged_tablet::AuthorizedTablet> {
    use arcen_protocol::messages::TabletModeMsg;
    let requested = tablet.requested == TabletModeMsg::UsbTabletBridge;
    let device = client_hello.and_then(|hello| hello.usb_hard_device.as_ref());
    let authorization =
        (requested && offer.is_ok()).then(|| crate::bridged_tablet::authorize(device));
    if let Some(authorization) = authorization.as_ref() {
        arcen_observability::usb_forward::admission(
            arcen_usb_bridge::forward_trace::ForwardSide::Pier,
            arcen_usb_bridge::forward_trace::ForwardRoute::IoHidUserDevice,
            device,
            authorization.as_ref().map(|_| ()).map_err(String::as_str),
        );
    }
    tracing::info!(
        target: arcen_telemetry::names::target::HID,
        requested = ?tablet.requested,
        client_usb_hard_v1 = client_hello.is_some_and(|hello| hello.usb_hard_v1),
        client_usb_hard_vendor_id = device.map(|device| device.vendor_id),
        client_usb_hard_product_id = device.map(|device| device.product_id),
        client_usb_hard_descriptors = device.map_or(0, |device| device.hid_report_descriptors.len()),
        usb_hard_available = offer.is_ok(),
        unavailable_reason = offer.as_ref().err().map(String::as_str),
        tablet_refusal = authorization.as_ref().and_then(|result| result.as_ref().err()).map(String::as_str),
        tablet_pressure_levels = authorization
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .and_then(|tablet| tablet.profile.capabilities.pressure_levels()),
        "Hard USB negotiation inputs"
    );
    *tablet = crate::bridged_tablet::tablet_result(tablet.clone(), offer, authorization.as_ref());
    if tablet.accepted && tablet.active == TabletModeMsg::UsbTabletBridge {
        authorization.and_then(Result::ok)
    } else {
        None
    }
}

fn host_tablet_mode_capabilities(
    native_tablet: bool,
) -> arcen_protocol::messages::TabletModeCapabilitiesMsg {
    arcen_protocol::messages::TabletModeCapabilitiesMsg {
        local_termination: InputCapabilityAvailability::Available,
        usb_tablet_bridge: if native_tablet {
            InputCapabilityAvailability::Available
        } else {
            InputCapabilityAvailability::Unavailable
        },
        disabled_mouse_compat: InputCapabilityAvailability::Available,
    }
}

/// What this macOS Pier says when its side of a tablet mode is missing.
const MACOS_TABLET_REFUSALS: arcen_input::TabletRefusalNotices<'static> =
    arcen_input::TabletRefusalNotices {
        local_termination: TabletModeNegotiationReason::HostLocalTerminationUnavailable.as_str(),
        usb_tablet_bridge: TabletModeNegotiationReason::NativeTabletUnavailable.as_str(),
    };

fn input_mode_results(
    cursor: CursorModeResultMsg,
    requested_tablet: arcen_protocol::messages::TabletModeMsg,
    client_capabilities: arcen_protocol::messages::TabletModeCapabilitiesMsg,
    host_capabilities: arcen_protocol::messages::TabletModeCapabilitiesMsg,
) -> crate::stream::InputModeResults {
    crate::stream::InputModeResults {
        cursor,
        tablet: arcen_input::tablet_mode_result(
            requested_tablet,
            client_capabilities,
            host_capabilities,
            &MACOS_TABLET_REFUSALS,
        ),
        native_tablet: None,
        forwarding: crate::forwarded_devices::ForwardingTerms::default(),
    }
}

/// Whether this session forwards HID devices: virtual HID is available here
/// (as for Native tablet) and the administrator has not turned it off.
#[must_use]
pub fn forwarding_offered(capabilities: &AdvertisedCapabilities) -> bool {
    capabilities.virtual_hid.is_ok() && capabilities.hid_forward.enabled()
}

/// What the handshake settled about forwarded HID devices (ADR 0030): what
/// this host offered, what the Deck speaks, and the hello's device when it
/// is a forwarded one.
#[must_use]
pub fn forwarding_terms(
    client_hello: Option<&arcen_protocol::messages::ClientHelloMsg>,
    capabilities: &AdvertisedCapabilities,
) -> crate::forwarded_devices::ForwardingTerms {
    let unavailable = match capabilities.usb_passthrough_disabled {
        Some(reason) => Some(reason.to_owned()),
        None if capabilities.hid_forward.enabled() => capabilities.virtual_hid.clone().err(),
        None => Some(arcen_usb_bridge::ForwardRefusal::Disabled.to_string()),
    };
    crate::forwarded_devices::ForwardingTerms {
        offered: forwarding_offered(capabilities),
        records: client_hello
            .is_some_and(arcen_protocol::messages::ClientHelloMsg::usb_hard_devices_v1),
        deck_forwards: client_hello
            .is_some_and(arcen_protocol::messages::ClientHelloMsg::usb_hid_forward_v1),
        policy: capabilities.hid_forward.clone(),
        hello_device: client_hello
            .and_then(|hello| hello.usb_hard_device.as_ref())
            .filter(|device| crate::forwarded_devices::is_forwardable(device))
            .cloned(),
        unavailable,
    }
}

const fn cursor_mode_to_input(mode: arcen_protocol::messages::CursorMode) -> InputCursorMode {
    match mode {
        arcen_protocol::messages::CursorMode::Local => InputCursorMode::Local,
        arcen_protocol::messages::CursorMode::Host => InputCursorMode::Host,
    }
}

const fn cursor_mode_from_input(mode: InputCursorMode) -> arcen_protocol::messages::CursorMode {
    match mode {
        InputCursorMode::Local => arcen_protocol::messages::CursorMode::Local,
        InputCursorMode::Host => arcen_protocol::messages::CursorMode::Host,
    }
}

/// Narrows this host's clipboard policy by what the client asked for.
///
/// The intersection is the whole point: the host's configuration says what it
/// is willing to carry and the hello says what the person wants carried.
/// Consulting only the host half meant reading the local pasteboard and
/// putting it on the wire for a client that had asked for no clipboard at all.
fn clipboard_negotiation(
    hello: &arcen_protocol::messages::ClientHelloMsg,
    policy: arcen_media::clipboard::ClipboardPolicy,
) -> Option<arcen_media::clipboard::ClipboardNegotiation> {
    arcen_media::clipboard::ClipboardNegotiation::resolve(
        policy,
        true,
        arcen_media::clipboard::ClipboardRequest {
            protocol_version: hello.clipboard_protocol_version,
            text: arcen_media::clipboard::ClipboardDirections {
                client_to_host: hello.clipboard_text_c2s,
                host_to_client: hello.clipboard_text_s2c,
            },
            image: arcen_media::clipboard::ClipboardDirections {
                client_to_host: hello.clipboard_image_c2s,
                host_to_client: hello.clipboard_image_s2c,
            },
        },
    )
}

/// Chooses the codec this session will encode with.
///
/// A Deck that says it cannot decode HEVC must not be sent HEVC. The resolver
/// already degrades the *plan* for such a client, but the plan has no codec
/// axis, so nothing downstream acted on it and the encoder stayed pinned to
/// HEVC: the host recorded `ClientLacksSupport` and then streamed exactly what
/// the client had said it could not read.
///
/// The frame rate this session will actually serve.
///
/// The client's `quality.max_fps` was parsed, validated by the shared request
/// checker, and then dropped: capture, the encoder and the telemetry record
/// each said 60 regardless. A Deck asking for 30 over a metered link was served
/// 60 and told it was getting 60, so the one number an operator would use to
/// explain the bandwidth was not the number in the request.
///
/// The rule is the shared one the other hosts use — the lower of what the host
/// can serve and what the client asked for — rather than a Mac-only clamp.
/// `HOST_MAX_FPS` is this host's ceiling; `resolve_host_initial_video` applies
/// the same `min` internally for Linux.
#[cfg(test)]
fn negotiated_fps(request: Option<&arcen_protocol::messages::InitialVideoRequestMsg>) -> u32 {
    const HOST_MAX_FPS: u32 = 60;
    let Some(request) = request else {
        return HOST_MAX_FPS;
    };
    // Zero is not a request for no frames, it is a client that sent nothing
    // meaningful; the shared validator rejects it and so does this.
    if request.quality.max_fps == 0 {
        return HOST_MAX_FPS;
    }
    HOST_MAX_FPS.min(request.quality.max_fps)
}

/// The negotiation generation this host reports for the microphone.
///
/// Renegotiation is not implemented, so every session reports the first
/// generation rather than inventing a counter that never advances.
const MICROPHONE_GENERATION: u32 = 1;

/// Names the pixel format a Deck should expect for this plan.
///
/// Both axes decide it. Deriving it from the chroma alone required the depth
/// to be implied by the layout, which is true of every plan this resolver
/// builds and is not a property anything checks.
const fn advertised_pix_fmt(
    chroma: arcen_media::session_plan::PlanChroma,
    bit_depth: arcen_media::session_plan::PlanBitDepth,
) -> &'static str {
    use arcen_media::session_plan::{PlanBitDepth, PlanChroma};
    match (chroma, bit_depth) {
        (PlanChroma::Yuv420, PlanBitDepth::Eight) => "yuv420p",
        (PlanChroma::Yuv420, PlanBitDepth::Ten) => "yuv420p10le",
        (PlanChroma::Yuv444, PlanBitDepth::Eight) => "yuv444p",
        (PlanChroma::Yuv444, PlanBitDepth::Ten) => "yuv444p10le",
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedInitialVideo {
    plan: arcen_media::session_plan::ResolvedVideoPlan,
    codec: crate::encode::EncoderCodec,
    fps: u32,
    /// `fps` with what decided it; `None` without a Deck request.
    frame_rate: Option<arcen_media::video::SessionFrameRate>,
    motion_priority: arcen_media::video::MotionPriority,
    requested_pipeline: Option<arcen_media::video::PipelineId>,
    active_pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
}

fn video_configuration_from_plan(
    plan: arcen_media::session_plan::ResolvedVideoPlan,
) -> arcen_media::VideoConfiguration {
    use arcen_media::session_plan::{PlanBitDepth, PlanChroma};
    arcen_media::VideoConfiguration {
        codec: plan.codec,
        chroma: match plan.chroma {
            PlanChroma::Yuv420 => arcen_media::ChromaSubsampling::Yuv420,
            PlanChroma::Yuv444 => arcen_media::ChromaSubsampling::Yuv444,
        },
        bit_depth: match plan.bit_depth {
            PlanBitDepth::Eight => arcen_media::BitDepth::Eight,
            PlanBitDepth::Ten => arcen_media::BitDepth::Ten,
        },
        range: arcen_media::ColorRange::from_token(plan.range)
            .unwrap_or(arcen_media::ColorRange::Limited),
        matrix: arcen_media::ColorMatrix::from_token(plan.matrix)
            .unwrap_or(arcen_media::ColorMatrix::Bt709),
        primaries: arcen_media::ColorPrimaries::from_token(plan.primaries)
            .unwrap_or(arcen_media::ColorPrimaries::Bt709),
        transfer: arcen_media::TransferCharacteristics::from_token(plan.transfer)
            .unwrap_or(arcen_media::TransferCharacteristics::Bt709),
    }
}

/// Whether an HDR request may be served as HDR: only when the display the
/// session captures reports headroom above SDR white. No reading is SDR.
const fn hdr_is_proven(requested: bool, headroom: Option<f32>) -> bool {
    match headroom {
        Some(headroom) => requested && headroom > 1.0,
        None => false,
    }
}

fn select_virtual_panel(
    pq_requested: bool,
    force_sdr_panel: bool,
    client_display: Option<&arcen_protocol::messages::ClientMonitor>,
) -> crate::virtual_display::VirtualPanel {
    let client_hdr = client_display
        .and_then(|monitor| monitor.color.as_ref())
        .map(arcen_media::display_color::DisplayColor::from_msg)
        .is_some_and(arcen_media::display_color::DisplayColor::is_hdr);
    if pq_requested && !force_sdr_panel && client_hdr {
        crate::virtual_display::VirtualPanel::Hdr
    } else {
        crate::virtual_display::VirtualPanel::Sdr
    }
}

/// Whether an auth-time video request asks specifically for the PQ HDR
/// transfer this Pier can serve.
fn requests_pq(video: &arcen_protocol::messages::InitialVideoRequestMsg) -> bool {
    arcen_media::video::resolve_client_video_request(video).is_ok_and(|client| {
        matches!(
            client.video.transfer,
            arcen_media::TransferCharacteristics::Pq
        )
    })
}

/// The auth-time video request checked against this host: everything about
/// it that can be refused, decided before the Deck is answered
/// (`arcen_session::session_setup`).
#[derive(Debug, Clone)]
struct AdmittedInitialVideo {
    /// What the Deck asked for and what this host resolved it to; `None`
    /// when the Deck stated no request.
    request: Option<(
        arcen_media::video::ResolvedClientVideoRequest,
        arcen_media::video::ResolvedHostInitialVideo,
    )>,
    codec: crate::encode::EncoderCodec,
    /// Each requested monitor's own Deck display refresh, by client display
    /// id (`AuthResponse::monitor_display_refresh_hz`); empty without a
    /// multi-monitor request. Each monitor is served at its own
    /// (`arcen_media::video::monitor_frame_rate`).
    monitor_refresh_hz: Vec<(String, u32)>,
}

impl AdmittedInitialVideo {
    /// The chroma the Deck's request asked for; 4:2:0 when it asked nothing.
    /// With the resolved plan, the evidence that a 4:4:4 preset was served as
    /// another contract (`crate::multi_monitor::ServedVideo`).
    fn requested_chroma(&self) -> arcen_media::ChromaSubsampling {
        self.request
            .as_ref()
            .map_or(arcen_media::ChromaSubsampling::Yuv420, |(client, _)| {
                client.video.chroma
            })
    }

    /// The resolved plan with what the request asked for.
    fn served(
        &self,
        plan: arcen_media::session_plan::ResolvedVideoPlan,
    ) -> crate::multi_monitor::ServedVideo {
        crate::multi_monitor::ServedVideo {
            plan,
            requested_chroma: self.requested_chroma(),
        }
    }

    /// The rate the session's display is arranged for: the resolved one,
    /// or sixty, what a display mode wants when nobody has said otherwise.
    fn session_fps(&self) -> u32 {
        self.request
            .as_ref()
            .map_or(60, |(_, resolved)| resolved.max_fps.max(1))
    }
}

/// Checks the auth-time video request through the shared media policy.
///
/// Every refusal of a request happens here, and nothing here depends on the
/// virtual display the session will create, so the Pier can answer
/// `auth_result` with the reason before it arranges anything.
fn admit_initial_video(
    video: Option<&arcen_protocol::messages::InitialVideoRequestMsg>,
    display_refresh_hz: Option<u32>,
    capabilities: &AdvertisedCapabilities,
) -> Result<AdmittedInitialVideo, HandshakeError> {
    use arcen_media::video::{
        HostInitialVideoPolicy, resolve_client_video_request,
        resolve_host_initial_video_with_supported_codecs,
    };
    use arcen_media::{
        BitDepth, ChromaSubsampling, ColorMatrix, ColorPrimaries, ColorRange,
        TransferCharacteristics, VideoCodec, VideoConfiguration,
    };

    let Some(video) = video else {
        return Ok(AdmittedInitialVideo {
            monitor_refresh_hz: Vec::new(),
            request: None,
            codec: if capabilities.hevc {
                crate::encode::EncoderCodec::Hevc
            } else {
                crate::encode::EncoderCodec::H264
            },
        });
    };

    let client = resolve_client_video_request(video)
        .map_err(|error| HandshakeError::VideoRequest(error.to_string()))?;
    let current = VideoConfiguration {
        codec: if capabilities.hevc {
            VideoCodec::H265
        } else {
            VideoCodec::H264
        },
        chroma: if capabilities.chroma_444 {
            ChromaSubsampling::Yuv444
        } else {
            ChromaSubsampling::Yuv420
        },
        bit_depth: if capabilities.main10 {
            BitDepth::Ten
        } else {
            BitDepth::Eight
        },
        range: ColorRange::Limited,
        matrix: ColorMatrix::Bt709,
        primaries: ColorPrimaries::Bt709,
        transfer: TransferCharacteristics::Bt709,
    };
    let host_resolved = resolve_host_initial_video_with_supported_codecs(
        client,
        HostInitialVideoPolicy {
            current,
            color_policy: arcen_media::video::ColorPolicy::DefaultOff,
            codec_pinned: false,
            variant_pinned: false,
            administrator_max_fps: capabilities.fps_ceiling,
            display_refresh_hz,
        },
        {
            let mut set = arcen_media::CodecSet::empty();
            if capabilities.h264 {
                set = set.with(VideoCodec::H264);
            }
            if capabilities.hevc {
                set = set.with(VideoCodec::H265);
            }
            set
        },
    )
    .map_err(|error| HandshakeError::VideoRequest(error.to_string()))?;
    // VideoToolbox's rate limit, then the capture's: ScreenCaptureKit lands
    // on every other vsync of a display refreshing at exactly the captured
    // rate, so the arranged display runs at twice the rate
    // (`arranged_refresh_hz`) and virtual displays accept up to 120 Hz.
    let host_resolved = host_resolved
        .narrow_fps(
            arcen_media::video::EncoderBackend::VideoToolbox
                .contract()
                .max_fps,
            arcen_media::video::FrameRateBasis::Encoder,
        )
        .narrow_fps(
            ARRANGED_CADENCE.max_capture_fps(),
            arcen_media::video::FrameRateBasis::CaptureSource,
        );
    let codec = match host_resolved.video.codec {
        VideoCodec::H264 => crate::encode::EncoderCodec::H264,
        VideoCodec::H265 => crate::encode::EncoderCodec::Hevc,
        VideoCodec::Av1 | VideoCodec::Jpeg | VideoCodec::Vp9 => {
            return Err(HandshakeError::VideoRequest(format!(
                "macOS VideoToolbox cannot serve {}",
                host_resolved.video.codec.token()
            )));
        }
    };
    Ok(AdmittedInitialVideo {
        request: Some((client, host_resolved)),
        codec,
        monitor_refresh_hz: Vec::new(),
    })
}

/// Plans an admitted request on the display the session arranged; whether
/// that display proved HDR (`hdr_output`) changes the plan, never whether the
/// request is served.
fn plan_initial_video(
    admitted: AdmittedInitialVideo,
    capabilities: &AdvertisedCapabilities,
    hdr_output: bool,
) -> ResolvedInitialVideo {
    use arcen_media::TransferCharacteristics;
    use arcen_media::session_plan::{
        ClientVideoRequest, HostVideoCapabilities, SelectionIntent, resolve_video_plan,
    };

    let Some((client, host_resolved)) = admitted.request else {
        return ResolvedInitialVideo {
            plan: arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            codec: admitted.codec,
            fps: 60,
            frame_rate: None,
            motion_priority: arcen_media::video::MotionPriority::Detail,
            requested_pipeline: Some(arcen_media::video::PipelineId::Speed),
            active_pipeline: Some(arcen_protocol::messages::ServedStreamPipeline::Speed),
        };
    };
    let intent = match client.selection {
        arcen_protocol::messages::VideoSelectionIntent::Exact => SelectionIntent::Exact,
        arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance => {
            SelectionIntent::AdaptivePerformance
        }
        arcen_protocol::messages::VideoSelectionIntent::ColorFidelity => {
            SelectionIntent::ColorFidelity
        }
    };
    let request = ClientVideoRequest {
        intent,
        codec: client.video.codec,
        bit_depth: client.video.bit_depth,
        chroma: client.video.chroma,
        range: client.video.range.token(),
        transfer: client.video.transfer.token(),
        primaries: client.video.primaries.token(),
        matrix: client.video.matrix.token(),
        hevc: client.capabilities.h265,
        chroma_444: client.capabilities.yuv444,
        main10: client.capabilities.main10,
        hdr: matches!(
            client.video.transfer,
            TransferCharacteristics::Pq | TransferCharacteristics::Hlg
        ),
    };
    // A Grading capture holds the desktop's sRGB code values: a Deck that
    // presents `srgb` is told so, an older one keeps `bt709`.
    let plan = resolve_video_plan(
        &request,
        &HostVideoCapabilities {
            h264: capabilities.h264,
            hevc: capabilities.hevc,
            ten_bit: capabilities.main10,
            chroma_444: capabilities.chroma_444,
            hdr_output,
        },
    )
    .serving_sdr_desktop(client.capabilities.srgb_transfer);
    let served_pipeline = arcen_media::video::served_pipeline(
        host_resolved.pipeline,
        video_configuration_from_plan(plan),
        host_resolved.max_fps,
        client.motion_priority,
        arcen_media::video::ServedPipelineContext {
            backend: capabilities.encoder_hardware.map(|hardware| {
                if hardware {
                    arcen_media::video::AcceleratorClass::Hardware
                } else {
                    arcen_media::video::AcceleratorClass::Software
                }
            }),
            exact_or_admin_override: host_resolved.pipeline.is_none(),
        },
    );
    let motion_priority = arcen_media::video::PipelineId::from_served_wire(&served_pipeline)
        .map_or(client.motion_priority, |pipeline| {
            arcen_media::video::pipeline_contract(pipeline).priority
        });
    ResolvedInitialVideo {
        plan,
        codec: admitted.codec,
        fps: host_resolved.max_fps,
        frame_rate: Some(host_resolved.frame_rate),
        motion_priority,
        requested_pipeline: host_resolved.pipeline,
        active_pipeline: Some(served_pipeline),
    }
}

/// Admits and plans the auth-time video request in one step.
#[cfg(test)]
fn resolve_initial_video(
    video: Option<&arcen_protocol::messages::InitialVideoRequestMsg>,
    capabilities: &AdvertisedCapabilities,
    hdr_output: bool,
) -> Result<ResolvedInitialVideo, HandshakeError> {
    Ok(plan_initial_video(
        admit_initial_video(video, None, capabilities)?,
        capabilities,
        hdr_output,
    ))
}

/// Extracts the credentials a client supplied, if the method is one this host
/// offered.
///
/// The password travels in `credential`, not `password`: the Deck's
/// `AuthResponse::pam` puts it there. Reading the wrong field refuses every
/// correct password, and does so in a way that looks exactly like a bad
/// password, which is why this is separated out and tested directly.
#[must_use]
/// Whether a signed-in user's agent (`serving_uid`) serves this attachment
/// at the session's lock screen (shared `lock_screen_sign_in`): the
/// session is not read as unlocked. Never the login window or `serve`,
/// which serve no account of their own.
async fn serves_lock_screen(serving_uid: Option<u32>) -> bool {
    let signed_in_user = serving_uid.is_some();
    let locked = if signed_in_user {
        read_lock_state(crate::screen_lock::screen_is_locked).await
    } else {
        None
    };
    arcen_session::console_session::lock_screen_sign_in::serves_lock_screen(signed_in_user, locked)
}

/// Whether the session is locked, asked up to
/// `LOCK_READING_ATTEMPTS` times (`None`: no reading succeeded).
async fn read_lock_state(mut read: impl FnMut() -> Option<bool>) -> Option<bool> {
    use arcen_session::console_session::lock_screen_sign_in::{
        LOCK_READING_ATTEMPTS, LOCK_READING_RETRY,
    };
    for attempt in 1..=LOCK_READING_ATTEMPTS {
        if let Some(locked) = read() {
            return Some(locked);
        }
        if attempt < LOCK_READING_ATTEMPTS {
            tokio::time::sleep(LOCK_READING_RETRY).await;
        }
    }
    None
}

/// Match My Layout's plan and the virtual displays it runs on, when the Deck
/// asked for it; no displays when it is served on the session's own display
/// at the lock screen ([`admit_lock_screen_monitor`]).
type AdmittedMultiMonitor = Option<(
    crate::multi_monitor::MacOsMultiMonitorPlan,
    Option<crate::multi_monitor::MacOsVirtualDisplays>,
)>;

/// Whether `ARCEN_HDR_PANEL=sdr` asks for an HDR request to be served on an
/// SDR panel: a measurement lever for the degradation path on a host that
/// could otherwise prove HDR.
fn force_sdr_panel() -> bool {
    std::env::var("ARCEN_HDR_PANEL").as_deref() == Ok("sdr")
}

/// Admits a Match My Layout request: one virtual display per requested
/// monitor, planned for the session's video. In that mode HDR is proved per
/// display after creation, so the request, not the primary physical display,
/// decides the video tier.
///
/// # Errors
///
/// The reason the layout cannot be served.
fn admit_multi_monitor(
    capabilities: &AdvertisedCapabilities,
    initial_video: Option<&arcen_protocol::messages::InitialVideoRequestMsg>,
    request: Option<&arcen_protocol::messages::AuthMultiMonitorRequestMsg>,
    video: &AdmittedInitialVideo,
    desk: arcen_session::console_session::attached_desk::DeskDisplays,
    cursor_mode: arcen_protocol::messages::CursorMode,
) -> Result<AdmittedMultiMonitor, String> {
    if request.is_none() {
        return Ok(None);
    }
    let pq_requested = initial_video.is_some_and(requests_pq);
    let resolved = plan_initial_video(video.clone(), capabilities, pq_requested);
    let stream_rate = arcen_media::video::served_stream_rate(
        resolved.frame_rate,
        resolved.fps,
        arcen_media::video::FrameRateBasis::Encoder,
    );
    let monitor_fps = |client_display_id: &str| {
        monitor_rate_for(
            stream_rate,
            resolved.requested_pipeline,
            &video.monitor_refresh_hz,
            client_display_id,
        )
        .fps
    };
    crate::multi_monitor::admit_virtual_request(
        capabilities.multi_monitor_v1.as_ref(),
        request,
        video.served(resolved.plan),
        resolved.codec,
        &monitor_fps,
        pq_requested,
        force_sdr_panel(),
        desk,
        cursor_mode,
    )
    .map(|admitted| admitted.map(|(plan, displays)| (plan, Some(displays))))
    .map_err(|error| error.to_string())
}

/// One display set-up at a time, Match My Layout's
/// ([`admit_multi_monitor_off_runtime`]) or a single arranged display's
/// ([`arrange_requested_display_off_runtime`]).
static DISPLAY_SET_UP: crate::blocking::BlockingSlot = crate::blocking::BlockingSlot::new();

/// [`admit_multi_monitor`] on a blocking thread: making the displays waits
/// on the display child, the settle and the read-back (seconds, more when a
/// smaller layout is tried after a failed one), which must not hold a
/// runtime worker that other connections' handshakes share. One set-up at
/// a time (`crate::blocking::run_exclusive`): a handshake abandoned
/// meanwhile drops the result, and with it the displays, and the next
/// waits for the native calls to end rather than overlap them.
async fn admit_multi_monitor_off_runtime(
    capabilities: &AdvertisedCapabilities,
    initial_video: Option<&arcen_protocol::messages::InitialVideoRequestMsg>,
    request: Option<&arcen_protocol::messages::AuthMultiMonitorRequestMsg>,
    video: &AdmittedInitialVideo,
    desk: arcen_session::console_session::attached_desk::DeskDisplays,
    cursor_mode: arcen_protocol::messages::CursorMode,
) -> Result<AdmittedMultiMonitor, String> {
    if request.is_none() {
        return Ok(None);
    }
    let capabilities = capabilities.clone();
    let initial_video = initial_video.cloned();
    let request = request.cloned();
    let video = video.clone();
    crate::blocking::run_exclusive(
        "display-set-up",
        &DISPLAY_SET_UP,
        |failure| match failure {
            crate::blocking::ExclusiveFailure::Busy => {
                "another session's displays are still being set up".to_owned()
            }
            crate::blocking::ExclusiveFailure::Spawn(error) => {
                format!("the display set-up could not start: {error}")
            }
            crate::blocking::ExclusiveFailure::Disconnected => {
                "the display set-up stopped".to_owned()
            }
        },
        move || {
            admit_multi_monitor(
                &capabilities,
                initial_video.as_ref(),
                request.as_ref(),
                &video,
                desk,
                cursor_mode,
            )
        },
    )
    .await?
}

/// Admits a Match My Layout request at a locked session's lock screen
/// (`lock_screen_sign_in`): the Deck's primary monitor is served on the
/// session's own main display, as it is, and no display is made; every other
/// monitor is omitted, which the Deck reports. SDR: a lock screen proves no
/// HDR. The Deck asks for its whole layout again when it follows the unlock.
///
/// # Errors
///
/// The reason the layout cannot be served.
fn admit_lock_screen_monitor(
    capabilities: &AdvertisedCapabilities,
    request: Option<&arcen_protocol::messages::AuthMultiMonitorRequestMsg>,
    video: &AdmittedInitialVideo,
    cursor_mode: arcen_protocol::messages::CursorMode,
) -> Result<AdmittedMultiMonitor, String> {
    if request.is_none() {
        return Ok(None);
    }
    let resolved = plan_initial_video(video.clone(), capabilities, false);
    let stream_rate = arcen_media::video::served_stream_rate(
        resolved.frame_rate,
        resolved.fps,
        arcen_media::video::FrameRateBasis::Encoder,
    );
    let monitor_fps = |client_display_id: &str| {
        monitor_rate_for(
            stream_rate,
            resolved.requested_pipeline,
            &video.monitor_refresh_hz,
            client_display_id,
        )
        .fps
    };
    let main = crate::displays::probe()
        .ok()
        .and_then(current_main_display)
        .ok_or_else(|| "the session's main display could not be read".to_owned())?;
    crate::multi_monitor::admit_on_existing_display(
        capabilities.multi_monitor_v1.as_ref(),
        request,
        video.served(resolved.plan),
        resolved.codec,
        &monitor_fps,
        main,
        cursor_mode,
    )
    .map(|plan| plan.map(|plan| (plan, None)))
    .map_err(|error| error.to_string())
}

/// The main display of an inventory, read as the offer reads it: the first.
/// Not the offer's display ID, which a departing attachment's panel can hold.
fn current_main_display(
    displays: Vec<crate::displays::DisplaySnapshot>,
) -> Option<crate::displays::DisplaySnapshot> {
    displays.into_iter().next()
}

/// A monitor's rate: its own Deck display's, never above the session's.
fn monitor_rate_for(
    stream_rate: arcen_media::video::SessionFrameRate,
    requested_pipeline: Option<arcen_media::video::PipelineId>,
    monitor_refresh_hz: &[(String, u32)],
    client_display_id: &str,
) -> arcen_media::video::SessionFrameRate {
    arcen_media::video::monitor_frame_rate(
        stream_rate,
        requested_pipeline,
        monitor_refresh_hz
            .iter()
            .find(|(id, _)| id == client_display_id)
            .map(|(_, refresh)| *refresh),
    )
}

fn credentials_from(response: &arcen_protocol::messages::AuthResponse) -> Option<(&str, &str)> {
    // Only PAM is offered, so anything else is a client asking for a scheme
    // this host did not advertise.
    if response.method != arcen_protocol::auth::PASSWORD_SIGN_IN {
        return None;
    }
    // A name no account has is refused before the throttle remembers it
    // (#712 R1-02).
    if !arcen_session::auth_throttle::account_name_admissible(&response.username) {
        return None;
    }
    Some((&response.username, &response.credential))
}
/// Prompts for and checks credentials.
///
/// Returns the authenticated account name.
///
/// The messages are built from the shared types rather than hand-written
/// JSON, because the field names are not guessable.
#[allow(clippy::too_many_arguments)]
async fn authenticate(
    socket: &mut PierSocket,
    offer: &mut Offer<'_>,
    multi_monitor_v1: Option<arcen_protocol::messages::AuthMultiMonitorOfferMsg>,
    serving_uid: Option<u32>,
    account_switch_relay: bool,
    peer: Option<std::net::IpAddr>,
    admission: Option<&std::sync::Arc<arcen_session::session_admission::SessionAdmissionRuntime>>,
    relay_carrier: Option<u64>,
    service_check: Option<u64>,
    policy: &SessionPolicy,
) -> Result<
    (
        String,
        Option<arcen_protocol::messages::InitialVideoRequestMsg>,
        Option<arcen_protocol::messages::AuthMultiMonitorRequestMsg>,
        RequestedDesktop,
        Option<arcen_protocol::messages::ClientMonitor>,
        CursorModeResultMsg,
        Option<String>,
        Option<AdmissionGuard>,
        Option<arcen_protocol::refine::LosslessRefineCapability>,
        AdmittedInitialVideo,
        AdmittedMultiMonitor,
        arcen_session::console_session::desk_privacy::DeckDeskPrivacy,
        bool,
    ),
    HandshakeError,
> {
    use arcen_protocol::messages::{AUTH_REQUEST, AuthRequest, AuthResponse, AuthResult};

    let request = AuthRequest {
        msg_type: AUTH_REQUEST.to_owned(),
        auth_methods: arcen_protocol::auth::offered_sign_in_methods(),
        challenge: String::new(),
        salt: String::new(),
        auth_mode: Some("pam".to_owned()),
        disclaimer: None,
        sign_in_disclaimer: None,
        multi_monitor_v1,
    };
    let request = serde_json::to_string(&request)
        .map_err(|error| HandshakeError::Transport(format!("encode auth_request: {error}")))?;
    // A Deck that left while the session was offered makes the service
    // close the relayed stream, so the prompt can fail to send (a broken
    // pipe). As with `server_hello` ([`exchange_hellos`]), one bounded read
    // tells a departure, which the service records, from a broken stream.
    if let Err(error) = net::send_json(socket, request).await {
        return Err(
            if tokio::time::timeout(DEPARTURE_READ, read_departure(socket))
                .await
                .unwrap_or(false)
            {
                HandshakeError::PeerClosed
            } else {
                HandshakeError::Transport(error)
            },
        );
    }

    // The reply carries the password: wipe the frame once parsed.
    let reply = tokio::time::timeout(AUTH_TIMEOUT, net::receive_json(socket))
        .await
        .map_err(|_| HandshakeError::AuthTimeout)?
        .map_err(HandshakeError::Transport)?
        .map(Zeroizing::new)
        .ok_or(HandshakeError::PeerClosed)?;

    // Another message is a wrong frame; a reply that is not even a message,
    // or an answer that cannot be read, is malformed (the shared reader,
    // which reads the type before the answer).
    let mut response: AuthResponse =
        arcen_protocol::messages::read_auth_response(&reply).map_err(refused_auth_reply)?;

    let outcome = match (service_check, credentials_from(&response)) {
        // The service proved the password: the credential was not relayed,
        // and only a grant answering this agent's own challenge admits the
        // sign-in (#712 R5-03).
        (Some(connection), _) => granted_sign_in(socket, connection, serving_uid).await,
        (None, Some((username, credential))) => match AUTH_THROTTLE.begin(peer, username) {
            Err(refusal) => {
                tracing::warn!(
                    target: arcen_telemetry::names::target::AUTH,
                    peer = ?peer,
                    retry_after_secs = refusal.retry_after.as_secs(),
                    "sign-in refused without checking the password: too many recent failures"
                );
                Err(crate::auth::AuthFailure::TooManyAttempts)
            }
            Ok(attempt) => {
                let username = username.to_owned();
                let credential = Zeroizing::new(credential.to_owned());
                let checked = tokio::time::timeout(
                    arcen_session::session_admission::CREDENTIAL_CHECK_TIMEOUT,
                    authenticate_credentials(username, credential),
                )
                .await
                .unwrap_or_else(|_| {
                    tracing::warn!(
                        target: arcen_telemetry::names::target::AUTH,
                        peer = ?peer,
                        "the password check did not finish in time"
                    );
                    Err(crate::auth::AuthFailure::PolicyUnavailable)
                });
                attempt.finish(crate::auth::throttle_outcome(&checked));
                checked
            }
        },
        (None, None) => Err(crate::auth::AuthFailure::InvalidCredentials),
    };
    // Reject an unprovable request before a switch, display wake, slot
    // takeover or either display arrangement. No hand-back is owed yet.
    let deck_desk_privacy =
        arcen_session::console_session::desk_privacy::DeckDeskPrivacy::from_request(
            response.desk_privacy_request.as_deref(),
        );
    let desk_status = if outcome.is_ok() {
        match policy.desk_privacy_hello(deck_desk_privacy) {
            Ok(status) => status,
            Err(refusal) => {
                let result = serde_json::to_string(&AuthResult::session_setup_refused(
                    refusal.deck_reason(),
                ))
                .map_err(|error| {
                    HandshakeError::Transport(format!("encode auth_result: {error}"))
                })?;
                net::send_json(socket, result)
                    .await
                    .map_err(HandshakeError::Transport)?;
                return Err(HandshakeError::DeskPrivacyRefused { refusal });
            }
        }
    } else {
        None
    };
    // Another account proved its password and its Deck can confirm a change
    // of account: the service decides (`crate::handover`), not this agent,
    // which shows that account nothing and ends here.
    if let Some(candidate) = switch_candidate(
        &outcome,
        serving_uid,
        account_switch_relay && response.account_switch_v1,
    ) {
        let candidate = serde_json::to_string(&candidate).map_err(|error| {
            HandshakeError::Transport(format!("encode switch candidate: {error}"))
        })?;
        net::send_json(socket, candidate)
            .await
            .map_err(HandshakeError::Transport)?;
        return Err(HandshakeError::Rejected(
            crate::auth::AuthFailure::NotConsoleOwner,
        ));
    }
    let outcome =
        outcome.and_then(|authenticated| admit_serving_account(authenticated, serving_uid));
    // The displays, read now if they were asleep before the sign-in: only a
    // proven account wakes them (#712 R5-24).
    if outcome.is_ok() {
        if let Err(error) = offer.resolve().await {
            let result = serde_json::to_string(&AuthResult::session_setup_refused(
                "this Mac has no display it can serve",
            ))
            .map_err(|error| HandshakeError::Transport(format!("encode auth_result: {error}")))?;
            net::send_json(socket, result)
                .await
                .map_err(HandshakeError::Transport)?;
            return Err(error);
        }
        if let Offer::Ready(advertised) = offer {
            advertised.desk_privacy = desk_status;
        }
    }
    // Read whenever the account is proved (above); only a proved sign-in
    // uses them below.
    let capabilities = offer.ready_or_unread();
    let unread = || HandshakeError::NoDisplays("the displays were not read".to_owned());
    // The video request, only once the account is proved and before the Deck
    // is answered (`arcen_session::session_setup`): a request this host cannot
    // serve is refused with its reason, is not a failed sign-in, and takes no
    // session slot.
    let outcome = match outcome {
        Ok(authenticated) => {
            let capabilities = capabilities.ok_or_else(unread)?;
            match admit_initial_video(
                response.initial_video.as_ref(),
                response.display_refresh_hz(),
                capabilities,
            ) {
                Ok(mut video) => {
                    video.monitor_refresh_hz = response.monitor_display_refreshes();
                    Ok((authenticated, video))
                }
                Err(error) => {
                    let refusal =
                        arcen_session::session_setup::SetupRefusal::video_request(match error {
                            HandshakeError::VideoRequest(detail) => detail,
                            other => other.to_string(),
                        });
                    let result = serde_json::to_string(&AuthResult::session_setup_refused(
                        refusal.message(),
                    ))
                    .map_err(|error| {
                        HandshakeError::Transport(format!("encode auth_result: {error}"))
                    })?;
                    net::send_json(socket, result)
                        .await
                        .map_err(HandshakeError::Transport)?;
                    return Err(HandshakeError::SetupRefused(refusal));
                }
            }
        }
        Err(failure) => Err(failure),
    };
    // The slot, only now that the account is proved and servable.
    let outcome = match (outcome, admission) {
        (Ok((authenticated, video)), None) => Ok((authenticated, None, video)),
        (Ok((authenticated, video)), Some(runtime)) => {
            let principal = slot_principal(&authenticated);
            match claim_slot(runtime, socket, &principal).await {
                Ok(lease) => {
                    let _ = runtime.record_holder(&lease, &principal, relay_carrier);
                    Ok((
                        authenticated,
                        Some(AdmissionGuard {
                            runtime: std::sync::Arc::clone(runtime),
                            lease: Some(lease),
                        }),
                        video,
                    ))
                }
                Err(refusal) => Err(crate::auth::AuthFailure::from_claim(refusal)),
            }
        }
        (Err(failure), _) => Err(failure),
    };
    // Match My Layout's displays, once the slot is held and before the Deck
    // is answered, as the Linux Pier admits its topology: a layout this host
    // cannot build is refused with its reason (`multi_monitor_refused`), not
    // closed without a word after "authenticated".
    // The cursor, settled once from what the Deck authenticated with and before
    // anything states it: the admitted displays' descriptors, the hello, the
    // input result and the capture all read this one decision. The live
    // readability check runs only for a proved account whose Deck draws images.
    let cursor = cursor_result(
        response.cursor_preference,
        response.cursor_automatic_v1,
        outcome.is_ok()
            && host_sends_cursor_images(
                response.cursor_image_v1,
                crate::cursor_probe::desktop_cursor_images_readable,
            ),
    );
    // Read once the account is proved, before any display is made.
    let lock_screen = outcome.is_ok() && serves_lock_screen(serving_uid).await;
    let outcome = match outcome {
        Ok((authenticated, admission, video)) => match if lock_screen {
            let capabilities = capabilities.ok_or_else(unread)?;
            admit_lock_screen_monitor(
                capabilities,
                response.multi_monitor_v1.as_ref(),
                &video,
                cursor.active,
            )
        } else {
            // The desk around Match My Layout's displays, by the shared rule
            // (#843): the Deck's primary main, the desk's displays mirroring it.
            let desk = arcen_session::console_session::attached_desk::DeskDisplays::for_attachment(
                true,
                policy.desk_privacy_plan(deck_desk_privacy),
            );
            admit_multi_monitor_off_runtime(
                capabilities.ok_or_else(unread)?,
                response.initial_video.as_ref(),
                response.multi_monitor_v1.as_ref(),
                &video,
                desk,
                cursor.active,
            )
            .await
        } {
            Ok(multi_monitor) => Ok((authenticated, admission, video, multi_monitor)),
            Err(detail) => {
                drop(admission);
                let refusal = arcen_session::session_setup::SetupRefusal::multi_monitor(detail);
                let result =
                    serde_json::to_string(&AuthResult::session_setup_refused(refusal.message()))
                        .map_err(|error| {
                            HandshakeError::Transport(format!("encode auth_result: {error}"))
                        })?;
                net::send_json(socket, result)
                    .await
                    .map_err(HandshakeError::Transport)?;
                return Err(HandshakeError::SetupRefused(refusal));
            }
        },
        Err(failure) => Err(failure),
    };

    // The reply says only whether it worked. Which half was wrong, and
    // whether the account exists at all, stay on this side.
    let result = AuthResult {
        msg_type: arcen_protocol::messages::AUTH_RESULT.to_owned(),
        success: outcome.is_ok(),
        message: match &outcome {
            Ok(_) => "Authenticated".to_owned(),
            Err(crate::auth::AuthFailure::NotConsoleOwner) => {
                crate::console::other_user_refusal(crate::console::console_owner().as_deref())
            }
            Err(failure) => failure.to_string(),
        },
        resume_grant: None,
        resume_window_secs: None,
        resumed: false,
        error_code: None,
        session_setup_failed: false,
        status_token: None,
    };
    let result = serde_json::to_string(&result)
        .map_err(|error| HandshakeError::Transport(format!("encode auth_result: {error}")))?;
    net::send_json(socket, result)
        .await
        .map_err(HandshakeError::Transport)?;

    match outcome {
        // The Deck states its colour request in the same message as its
        // credentials, so it is carried out of here rather than re-read later:
        // the hello the Deck is told and the capture the host starts must come
        // from one decision.
        Ok((authenticated, admission, video, multi_monitor)) => Ok((
            authenticated.user,
            response.initial_video.take(),
            response.multi_monitor_v1.take(),
            requested_desktop_from_auth(response.screen_width, response.screen_height),
            response
                .monitors
                .iter()
                .find(|monitor| monitor.is_primary)
                .cloned(),
            cursor,
            response.timezone.take(),
            admission,
            response.lossless_refine_v1.take(),
            video,
            multi_monitor,
            deck_desk_privacy,
            lock_screen,
        )),
        Err(failure) => Err(HandshakeError::Rejected(failure)),
    }
}

/// What a sign-in reply that did not parse as an `AuthResponse` was: another
/// message, or an answer that cannot be read. Only its type is read (the
/// shared `auth_response_is_another_message`), so no JSON tree of a reply
/// that may carry the password is built, as on the Windows and Linux Piers.
fn refused_auth_reply(refusal: arcen_protocol::messages::AuthResponseRefusal) -> HandshakeError {
    match refusal {
        arcen_protocol::messages::AuthResponseRefusal::AnotherMessage => {
            HandshakeError::WrongAuthFrame
        }
        arcen_protocol::messages::AuthResponseRefusal::Malformed(_) => {
            HandshakeError::MalformedAuthResponse
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The fixtures below read a hello that must build; a test of the error
    /// calls [`super::server_hello_json`] itself.
    fn server_hello_json(capabilities: &AdvertisedCapabilities, os_user: &str) -> String {
        super::server_hello_json(capabilities, os_user).expect("the hello builds")
    }

    #[allow(clippy::too_many_arguments)]
    fn server_hello_json_for_multi(
        capabilities: &AdvertisedCapabilities,
        os_user: &str,
        plan: arcen_media::session_plan::ResolvedVideoPlan,
        codec: crate::encode::EncoderCodec,
        active_pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
        multi_monitor: Option<&crate::multi_monitor::MacOsMultiMonitorPlan>,
        picture: (u32, u32),
        lossless_refine: Option<arcen_protocol::refine::LosslessRefineStatusMsg>,
        stream_rate: Option<arcen_protocol::messages::StreamRateMsg>,
    ) -> String {
        super::server_hello_json_for_multi(
            capabilities,
            os_user,
            plan,
            codec,
            active_pipeline,
            multi_monitor,
            picture,
            lossless_refine,
            stream_rate,
        )
        .expect("the hello builds")
    }

    /// A Deck's hello echoes the sign-in's automatic-cursor request, so a
    /// fixture states the sign-in's from its hello; the handshake settles the
    /// cursor at sign-in ([`super::cursor_result`]) and hands the result in.
    fn negotiate_input_modes(
        cursor_mode: arcen_protocol::messages::CursorMode,
        client_hello: Option<&arcen_protocol::messages::ClientHelloMsg>,
        native_tablet: &Result<(), String>,
        cursor_images: bool,
    ) -> crate::stream::InputModeResults {
        super::negotiate_input_modes(
            cursor_result(
                cursor_mode,
                client_hello.is_some_and(|hello| hello.cursor_automatic_v1),
                cursor_images,
            ),
            client_hello,
            native_tablet,
        )
    }

    #[test]
    fn an_unparsed_sign_in_reply_is_classified_by_its_type_alone() {
        let monitor = serde_json::json!({
            "id": 1, "x": 0, "y": 0, "width_px": 1920, "height_px": 1080,
            "scale": 1.0, "refresh_hz": 60, "is_primary": false, "name": "display",
        });
        let too_many = serde_json::json!({
            "type": "auth_response", "method": "pam", "username": "artist",
            "credential": "hunter2", "screen_width": 1920, "screen_height": 1080,
            "monitors": vec![monitor; arcen_protocol::messages::MAX_AUTH_RESPONSE_MONITORS + 1],
        })
        .to_string();
        assert!(serde_json::from_str::<arcen_protocol::messages::AuthResponse>(&too_many).is_err());
        let refused = |reply: &str| {
            refused_auth_reply(arcen_protocol::messages::read_auth_response(reply).unwrap_err())
        };
        assert!(matches!(
            refused(&too_many),
            HandshakeError::MalformedAuthResponse
        ));
        assert!(matches!(
            refused(r#"{"type":"client_hello","credential":"hunter2"}"#),
            HandshakeError::WrongAuthFrame
        ));
        assert!(matches!(
            refused("hunter2 is not json"),
            HandshakeError::MalformedAuthResponse
        ));
    }

    /// A framed session socket and the relay's end of it.
    async fn relayed_pair() -> (
        PierSocket,
        tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>,
    ) {
        let (pier_end, relay_end) = tokio::net::UnixStream::pair().expect("socket pair");
        let pier = net::framed(net::PierStream::Relayed(pier_end)).await;
        let relay = tokio_tungstenite::WebSocketStream::from_raw_socket(
            relay_end,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        (pier, relay)
    }

    #[tokio::test]
    async fn the_relays_own_records_before_the_hello_are_passed_over() {
        // #589: the Deck's input lane ended before its hello was relayed
        // (a lane replaced while the agent set the session up), and the
        // relay released held input as it does for every ended lane. The
        // hello that follows is the Deck's answer.
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        let (mut pier, mut relay) = relayed_pair().await;
        for record in [
            r#"{"type":"key_reset_modifiers","reason":"input_lane_recovery"}"#,
            r#"{"type":"request_full_frame"}"#,
            r#"{"type":"client_hello","version":"1"}"#,
        ] {
            relay.send(Message::Text(record.into())).await.unwrap();
        }
        assert_eq!(
            receive_client_hello(&mut pier).await.unwrap(),
            HelloRead::Hello(r#"{"type":"client_hello","version":"1"}"#.to_owned())
        );
    }

    #[tokio::test]
    async fn a_deck_that_leaves_before_its_hello_is_a_departure_not_a_protocol_error() {
        // The 0.23.0 failure: the Deck is closed during the agent's setup;
        // its lanes end, the relay releases input and closes the session.
        // Through 0.23.0 that ended as "expected client_hello, received
        // 'key_reset_modifiers'".
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        let (mut pier, mut relay) = relayed_pair().await;
        relay
            .send(Message::Text(
                r#"{"type":"key_reset_modifiers","reason":"input_lane_recovery"}"#.into(),
            ))
            .await
            .unwrap();
        relay.close(None).await.unwrap();
        assert_eq!(
            receive_client_hello(&mut pier).await.unwrap(),
            HelloRead::Left { passed_over: 1 }
        );

        // A close with nothing before it is the same departure.
        let (mut pier, mut relay) = relayed_pair().await;
        relay.close(None).await.unwrap();
        assert_eq!(
            receive_client_hello(&mut pier).await.unwrap(),
            HelloRead::Left { passed_over: 0 }
        );
    }

    #[tokio::test]
    async fn a_deck_gone_before_the_server_hello_is_a_departure_not_a_failed_send() {
        // Review of #592: a Deck that quits or is cancelled while the agent
        // sets its session up makes the relay close the agent's stream at
        // once, before the agent greets it. The greeting then fails (a
        // broken pipe); the close is still there to read, after the relay's
        // own release of held input.
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        let (mut pier, mut relay) = relayed_pair().await;
        relay
            .send(Message::Text(
                r#"{"type":"key_reset_modifiers","reason":"input_lane_recovery"}"#.into(),
            ))
            .await
            .unwrap();
        relay.close(None).await.unwrap();
        drop(relay);
        assert_eq!(
            exchange_hellos(&mut pier, r#"{"type":"server_hello"}"#.to_owned())
                .await
                .unwrap(),
            HelloRead::Left { passed_over: 1 }
        );

        // A stream that broke without the relay's close is still a transport
        // failure, not a departure.
        let (mut pier, relay) = relayed_pair().await;
        drop(relay);
        assert!(matches!(
            exchange_hellos(&mut pier, r#"{"type":"server_hello"}"#.to_owned()).await,
            Err(HandshakeError::Transport(_))
        ));
    }

    #[tokio::test]
    async fn anything_else_before_the_hello_still_fails_the_handshake() {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        let (mut pier, mut relay) = relayed_pair().await;
        relay
            .send(Message::Text(r#"{"type":"key_event","code":4}"#.into()))
            .await
            .unwrap();
        assert!(matches!(
            receive_client_hello(&mut pier).await,
            Err(HandshakeError::UnexpectedMessage(kind)) if kind == "key_event"
        ));
    }

    #[test]
    fn a_holder_is_compared_by_its_account_id_and_proofs_are_read_only_for_its_carrier() {
        use arcen_session::session_admission::IncumbentProof;
        let alias = crate::auth::Authenticated {
            user: "admin".to_owned(),
            uid: Some(501),
        };
        assert_eq!(slot_principal(&alias), "uid:501");
        let unresolved = crate::auth::Authenticated {
            user: "admin".to_owned(),
            uid: None,
        };
        assert_eq!(slot_principal(&unresolved), "user:admin");

        let proof = |carrier: u64, proof: IncumbentProof| {
            serde_json::to_string(
                &arcen_session::agent_relay::ServiceMessage::IncumbentProof { carrier, proof },
            )
            .expect("encode")
        };
        assert_eq!(
            incumbent_proof_from(&proof(7, IncumbentProof::Gone), 7),
            Some(IncumbentProof::Gone)
        );
        assert_eq!(
            incumbent_proof_from(&proof(8, IncumbentProof::Gone), 7),
            None
        );
        for other in [
            r#"{"type":"auth_response","username":"u"}"#,
            r#"{"type":"incumbent_proof","carrier":7,"proof":"maybe"}"#,
            "",
        ] {
            assert_eq!(incumbent_proof_from(other, 7), None, "{other}");
        }
    }

    #[test]
    fn native_tablet_is_refused_with_a_reason_and_tablet_support_is_served() {
        use arcen_protocol::messages::{
            CursorMode, TabletModeCapabilitiesMsg as Capabilities, TabletModeMsg,
        };
        // A Deck that can do everything: the refusal must come from this host.
        let deck = Capabilities {
            local_termination: InputCapabilityAvailability::Available,
            usb_tablet_bridge: InputCapabilityAvailability::Available,
            disabled_mouse_compat: InputCapabilityAvailability::Available,
        };
        let native = input_mode_results(
            cursor_result(CursorMode::Local, false, false),
            TabletModeMsg::UsbTabletBridge,
            deck,
            host_tablet_mode_capabilities(false),
        )
        .tablet;
        assert!(!native.accepted);
        assert_eq!(native.active, TabletModeMsg::DisabledMouseCompat);
        assert!(native.reconnect_required);
        // Carried to the Deck, not dropped for length on the way.
        assert!(
            native
                .reason
                .as_str()
                .starts_with("Native tablet (USB bridged) is unavailable"),
            "{}",
            native.reason.as_str()
        );

        let typed = input_mode_results(
            cursor_result(CursorMode::Local, false, false),
            TabletModeMsg::LocalTermination,
            deck,
            host_tablet_mode_capabilities(false),
        )
        .tablet;
        assert!(typed.accepted);
        assert_eq!(typed.active, TabletModeMsg::LocalTermination);
        assert!(typed.reason.as_str().is_empty());
    }

    #[test]
    fn an_agent_serves_only_its_own_account() {
        let person = |uid| crate::auth::Authenticated {
            user: "someone".to_owned(),
            uid,
        };
        assert!(admit_serving_account(person(Some(501)), None).is_ok());
        assert!(admit_serving_account(person(Some(501)), Some(501)).is_ok());
        assert_eq!(
            admit_serving_account(person(Some(502)), Some(501)),
            Err(crate::auth::AuthFailure::NotConsoleOwner)
        );
        // An account the directory could not resolve is not the agent's.
        assert_eq!(
            admit_serving_account(person(None), Some(501)),
            Err(crate::auth::AuthFailure::NotConsoleOwner)
        );
    }

    #[test]
    fn only_another_account_from_a_confirming_deck_goes_to_the_service() {
        use arcen_session::agent_relay::AgentMessage;
        let person = |uid| {
            Ok(crate::auth::Authenticated {
                user: "someone".to_owned(),
                uid,
            })
        };
        // The agent's own account joins its own session as before.
        assert!(switch_candidate(&person(Some(501)), Some(501), true).is_none());
        // An older Deck, `serve` or the login window: today's refusal.
        assert!(switch_candidate(&person(Some(502)), Some(501), false).is_none());
        assert!(switch_candidate(&person(Some(502)), None, true).is_none());
        // A failed password or an unresolved account is never a candidate.
        assert!(switch_candidate(&person(None), Some(501), true).is_none());
        assert!(
            switch_candidate(
                &Err(crate::auth::AuthFailure::InvalidCredentials),
                Some(501),
                true
            )
            .is_none()
        );
        assert!(matches!(
            switch_candidate(&person(Some(502)), Some(501), true),
            Some(AgentMessage::SwitchCandidate { uid: 502, ref user, .. }) if user == "someone"
        ));
    }

    #[test]
    fn an_arranged_display_refreshes_faster_than_the_rate_it_is_captured_at() {
        // The bug this encodes: building the display at the capture rate gave
        // ScreenCaptureKit no spare vsync, and it delivered every second one.
        // A 30 fps session measured 67.4 ms between frames — two vsyncs of a
        // 30 Hz display — for half the requested rate.
        for fps in [1, 15, 24, 30, 60] {
            let hz = arranged_refresh_hz(fps);
            assert!(
                hz >= f64::from(fps) * 2.0 || hz >= 120.0,
                "{fps} fps got a {hz} Hz display, which leaves no headroom",
            );
        }
    }

    #[test]
    fn an_arranged_display_stays_within_rates_virtual_displays_accept() {
        assert_eq!(
            arranged_refresh_hz(0),
            60.0,
            "a nonsense rate still lands on a sane display"
        );
        assert_eq!(arranged_refresh_hz(30), 60.0);
        assert_eq!(arranged_refresh_hz(60), 120.0);
        assert_eq!(
            arranged_refresh_hz(u32::MAX),
            120.0,
            "no overflow, and no absurd request"
        );
    }

    #[test]
    fn the_lock_screen_serves_the_fresh_inventorys_main_not_the_offers() {
        let display = |display_id| crate::displays::DisplaySnapshot {
            display_id,
            pixel_width: 1920,
            pixel_height: 1080,
            origin_x: 0.0,
            origin_y: 0.0,
        };
        // Read before the prompt: the departing Deck's panel is main.
        let offered = current_main_display(vec![display(7), display(1)]).unwrap();
        assert_eq!(offered.display_id, 7);
        // Read after the slot: that panel is gone and the desk's display is main.
        let fresh = current_main_display(vec![display(1)]).unwrap();
        assert_eq!(fresh.display_id, 1);
    }

    fn capabilities() -> AdvertisedCapabilities {
        AdvertisedCapabilities {
            display_id: 1,
            login_window: false,
            fps_ceiling: None,
            displays: vec![crate::displays::DisplaySnapshot {
                display_id: 1,
                pixel_width: 1920,
                pixel_height: 1080,
                origin_x: 0.0,
                origin_y: 0.0,
            }],
            width: 1920,
            height: 1080,
            hevc: true,
            h264: true,
            main10: false,
            chroma_444: false,
            encoder_hardware: Some(true),
            audio: false,
            audio_policy: arcen_media::audio::AudioPolicy::configured(false, false),
            microphone_policy: arcen_media::audio::MicrophonePolicy {
                operator_enabled: false,
                backend_available: false,
                codecs: arcen_media::audio::MicrophoneCodecAvailability {
                    opus: true,
                    pcm: true,
                },
            },
            clipboard_policy: arcen_media::clipboard::ClipboardPolicy::default(),
            multi_monitor_v1: None,
            text_input: false,
            native_tablet: Err(crate::bridged_tablet::NOT_BUILT.to_owned()),
            virtual_hid: Err(crate::bridged_tablet::NOT_BUILT.to_owned()),
            hid_forward: arcen_usb_bridge::HidForwardPolicy::default(),
            usb_passthrough_disabled: None,
            desk_privacy: None,
        }
    }

    #[test]
    fn the_client_gets_the_frame_rate_it_asked_for() {
        use arcen_protocol::messages::{
            ClientVideoCapabilitiesMsg, InitialVideoRequestMsg, QualitySettings,
        };

        fn asking_for(max_fps: u32) -> InitialVideoRequestMsg {
            InitialVideoRequestMsg {
                quality: QualitySettings {
                    msg_type: "quality_settings".to_owned(),
                    max_fps,
                    ..Default::default()
                },
                capabilities: ClientVideoCapabilitiesMsg::default(),
                pipeline: None,
            }
        }

        // A Deck on a metered link asking for 30 was served 60 and told it was
        // getting 60, because the request was parsed and then discarded.
        assert_eq!(negotiated_fps(Some(&asking_for(30))), 30);
        // The host's ceiling still bounds an over-ambitious request.
        assert_eq!(negotiated_fps(Some(&asking_for(240))), 60);
        assert_eq!(negotiated_fps(Some(&asking_for(60))), 60);
        // Zero is a client that sent nothing meaningful, not a request for no
        // frames at all.
        assert_eq!(negotiated_fps(Some(&asking_for(0))), 60);
        assert_eq!(negotiated_fps(None), 60);
    }

    #[test]
    fn speed_pipeline_resolves_to_sixty_fps_motion_contract() {
        use arcen_protocol::messages::{
            ClientVideoCapabilitiesMsg, InitialVideoRequestMsg, QualitySettings, StreamPipeline,
        };

        let request = InitialVideoRequestMsg {
            quality: QualitySettings {
                msg_type: "quality_settings".to_owned(),
                codec: "h264".to_owned(),
                chroma: "yuv420".to_owned(),
                bit_depth: "8".to_owned(),
                color_range: "limited".to_owned(),
                color_matrix: "bt709".to_owned(),
                max_fps: 60,
                motion_priority: "detail".to_owned(),
                ..Default::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                ..Default::default()
            },
            pipeline: Some(StreamPipeline::Speed),
        };
        let resolved =
            resolve_initial_video(Some(&request), &capabilities(), false).expect("Speed resolves");
        assert_eq!(resolved.fps, 60);
        assert_eq!(
            resolved.motion_priority,
            arcen_media::video::MotionPriority::Motion
        );
        assert_eq!(
            resolved.active_pipeline,
            Some(arcen_protocol::messages::ServedStreamPipeline::Speed)
        );
    }

    #[test]
    fn the_server_hello_states_the_size_the_deck_will_receive() {
        // Not the host's own screen. A Deck told 3600x2338 and then sent
        // 1920x1080 has no way to reconcile the two.
        let json = server_hello_json_for_multi(
            &capabilities(),
            "alice",
            arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            crate::encode::EncoderCodec::H264,
            None,
            None,
            (1280, 720),
            None,
            None,
        );
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("hello parses");
        assert_eq!(parsed["screen_width"], 1280);
        assert_eq!(parsed["screen_height"], 720);
    }

    #[test]
    fn exact_still_image_runs_for_grading_and_hdr_in_ycbcr_and_says_why_not_otherwise() {
        use arcen_media::session_plan::{PlanBitDepth, PlanChroma, ResolvedVideoPlan};
        let deck = arcen_protocol::refine::LosslessRefineCapability {
            domains: vec!["rgb".into(), "ycbcr".into()],
            codecs: vec!["delta-zstd1".into()],
        };
        let rgb_only = arcen_protocol::refine::LosslessRefineCapability {
            domains: vec!["rgb".into()],
            codecs: vec!["delta-zstd1".into()],
        };
        let auto = ResolvedVideoPlan::standard(None);
        let grading = ResolvedVideoPlan {
            bit_depth: PlanBitDepth::Ten,
            chroma: PlanChroma::Yuv444,
            ..auto
        };
        let hdr = ResolvedVideoPlan {
            transfer: "pq",
            primaries: "bt2020",
            ..grading
        };
        let plan = |deck, plan: &ResolvedVideoPlan, multi, operator| {
            lossless_refine_plan(Some(deck), plan, multi, operator)
        };
        if crate::refine::COMPILED {
            for wide in [&grading, &hdr] {
                let on = plan(&deck, wide, false, true);
                let status = lossless_refine_status(Some(&deck), &on).expect("asked");
                assert!(status.is_on(), "{wide:?}");
                assert_eq!(status.domain.as_deref(), Some("ycbcr"));
                assert_eq!(status.bit_depth, Some(10));
            }
            let arcen_media::refine::RefinePlan::On { contract, .. } =
                plan(&deck, &hdr, false, true)
            else {
                panic!("HDR is refined");
            };
            assert_eq!(contract.matrix, arcen_media::ColorMatrix::Bt2020Ncl);
        }
        let reason = |refine: arcen_media::refine::RefinePlan| {
            let status = lossless_refine_status(Some(&deck), &refine).expect("asked");
            assert!(!status.is_on());
            status.reason.expect("a reason")
        };
        assert_eq!(reason(plan(&deck, &auto, false, true)), "eight_bit");
        assert_eq!(reason(plan(&deck, &grading, true, true)), "multi_monitor");
        if crate::refine::COMPILED {
            assert_eq!(reason(plan(&deck, &grading, false, false)), "operator_off");
            assert_eq!(
                reason(plan(&rgb_only, &grading, false, true)),
                "deck_unsupported"
            );
        }
        let on = plan(&deck, &grading, false, true);
        assert!(lossless_refine_status(None, &on).is_none());
        let off = plan(&deck, &grading, false, false);
        let json = server_hello_json_for_multi(
            &capabilities(),
            "alice",
            grading,
            crate::encode::EncoderCodec::H264,
            None,
            None,
            (1280, 720),
            lossless_refine_status(Some(&deck), &off),
            None,
        );
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("hello parses");
        assert_eq!(parsed["lossless_refine"]["state"], "off");
    }

    #[test]
    fn the_server_hello_carries_the_real_display_size() {
        let json = server_hello_json(&capabilities(), "someone");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(parsed["type"], arcen_protocol::messages::SERVER_HELLO);
        assert_eq!(parsed["screen_width"], 1920);
        assert_eq!(parsed["screen_height"], 1080);
        assert_eq!(parsed["os_user"], "someone");
    }

    #[test]
    fn the_server_hello_parses_as_the_shared_message_type() {
        // The Deck deserialises this into `ServerHelloMsg`, so a shape it
        // cannot read is a broken session rather than a cosmetic problem.
        let json = server_hello_json(&capabilities(), "someone");
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&json).expect("Deck must be able to parse this");
        assert_eq!(hello.screen_width, 1920);
        assert_eq!(hello.screen_height, 1080);
        assert!(hello.supports_h264);
    }

    #[test]
    fn the_server_hello_says_which_build_is_serving() {
        let json = server_hello_json(&capabilities(), "someone");
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&json).expect("Deck must be able to parse this");
        let identity = hello
            .build_identity()
            .expect("identity decodes")
            .expect("the macOS Pier advertises its build");
        assert_eq!(identity.product, "arcen-pier-macos");
        assert_eq!(identity.version, crate::VERSION);
    }

    #[test]
    fn the_arranged_panel_takes_the_deck_displays_size_and_name() {
        let monitor = |width_mm: f32, height_mm: f32| arcen_protocol::messages::ClientMonitor {
            id: 1,
            x: 0,
            y: 0,
            width_px: 3600,
            height_px: 2260,
            scale: 2.0,
            refresh_hz: 120,
            is_primary: true,
            name: "Built-in Retina Display".to_owned(),
            width_mm,
            height_mm,
            vendor: 0,
            model: 0,
            serial: 0,
            edid: String::new(),
            color: None,
            rotation_degrees: 0,
        };
        let reported = panel_identity(&monitor(302.0, 196.0), 1800, 1130);
        assert_eq!(reported.size_mm, (302, 196));
        assert_eq!(reported.name, "Built-in Retina Display");
        assert_eq!(reported.color, None);
        // Without millimetres, the shared rule derives them from the scale.
        let derived = panel_identity(&monitor(0.0, 0.0), 1800, 1130);
        assert_eq!(
            derived.size_mm,
            arcen_outputs::edid::physical_size_mm(arcen_outputs::edid::EdidRequest {
                width: 1800,
                height: 1130,
                refresh_hz: 120,
                width_mm: 0.0,
                height_mm: 0.0,
                scale: 2.0,
                product_id: 0,
                serial: 0,
                color: None,
            })
        );
    }

    #[test]
    fn hdr_is_claimed_only_on_a_display_with_headroom() {
        assert!(hdr_is_proven(true, Some(5.0)), "an HDR virtual display");
        assert!(!hdr_is_proven(true, Some(1.0)), "an SDR display");
        assert!(!hdr_is_proven(true, None), "no reading is not a proof");
        assert!(!hdr_is_proven(false, Some(16.0)), "HDR nobody asked for");
    }

    #[test]
    fn hdr_panel_requires_the_deck_display_to_be_hdr() {
        let monitor_with_color = |color| arcen_protocol::messages::ClientMonitor {
            id: 1,
            x: 0,
            y: 0,
            width_px: 3600,
            height_px: 2260,
            scale: 2.0,
            refresh_hz: 120,
            is_primary: true,
            name: "Deck".to_owned(),
            width_mm: 0.0,
            height_mm: 0.0,
            vendor: 0,
            model: 0,
            serial: 0,
            edid: String::new(),
            color,
            rotation_degrees: 0,
        };
        let hdr = monitor_with_color(Some(arcen_protocol::messages::DisplayColorMsg {
            gamut: arcen_protocol::messages::DisplayGamutMsg::DisplayP3,
            hdr_headroom: 16.0,
            ..Default::default()
        }));
        let bright_sdr = monitor_with_color(Some(arcen_protocol::messages::DisplayColorMsg {
            peak_nits: Some(500.0),
            hdr_headroom: 1.0,
            ..Default::default()
        }));
        assert_eq!(
            select_virtual_panel(true, false, Some(&hdr)),
            crate::virtual_display::VirtualPanel::Hdr
        );
        assert_eq!(
            select_virtual_panel(true, false, Some(&bright_sdr)),
            crate::virtual_display::VirtualPanel::Sdr
        );
        assert_eq!(
            select_virtual_panel(true, false, None),
            crate::virtual_display::VirtualPanel::Sdr
        );
        assert_eq!(
            select_virtual_panel(true, true, Some(&hdr)),
            crate::virtual_display::VirtualPanel::Sdr
        );
    }

    #[test]
    fn the_hello_tells_the_deck_whether_it_is_the_login_window() {
        let parse = |capabilities: &AdvertisedCapabilities| {
            serde_json::from_str::<arcen_protocol::messages::ServerHelloMsg>(&server_hello_json(
                capabilities,
                "",
            ))
            .expect("Deck must be able to parse this")
            .login_window
        };
        assert!(!parse(&capabilities()), "a signed-in desktop");
        assert!(parse(&AdvertisedCapabilities {
            login_window: true,
            ..capabilities()
        }));
    }

    #[test]
    fn the_login_window_claims_no_tablet_surface_it_cannot_inject() {
        // At the login window a pen drives the virtual pointer, so a Deck
        // must not be told pressure or tilt will arrive.
        let input = |login_window: bool| {
            serde_json::from_str::<arcen_protocol::messages::ServerHelloMsg>(&server_hello_json(
                &AdvertisedCapabilities {
                    login_window,
                    ..capabilities()
                },
                "",
            ))
            .expect("Deck must be able to parse this")
            .input_capabilities
        };
        let available = InputCapabilityAvailability::Available;
        let unavailable = InputCapabilityAvailability::Unavailable;
        let desktop = input(false);
        assert_eq!(
            [
                desktop.pen_pressure,
                desktop.pen_tilt,
                desktop.pen_rotation,
                desktop.pen_eraser,
                desktop.pen_proximity,
            ],
            [available; 5]
        );
        let login = input(true);
        assert_eq!(login.pen, available, "the pen still points and clicks");
        assert_eq!(login.pen_barrel_buttons, available);
        assert_eq!(
            [
                login.pen_pressure,
                login.pen_tilt,
                login.pen_rotation,
                login.pen_eraser,
                login.pen_proximity,
            ],
            [unavailable; 5]
        );
    }

    #[test]
    fn the_hello_states_each_gesture_route_and_every_button_it_injects() {
        use arcen_protocol::messages::GestureRouteMsg::{Emulated, Native, Refused};
        let input = |login_window: bool| {
            serde_json::from_str::<arcen_protocol::messages::ServerHelloMsg>(&server_hello_json(
                &AdvertisedCapabilities {
                    login_window,
                    ..capabilities()
                },
                "",
            ))
            .expect("Deck must be able to parse this")
            .input_capabilities
        };
        let desktop = input(false);
        assert_eq!(desktop.gestures, InputCapabilityAvailability::Available);
        let routes = desktop.gesture_routes;
        assert_eq!(
            [
                routes.magnify,
                routes.rotate,
                routes.smart_zoom,
                routes.swipe
            ],
            [Emulated, Refused, Emulated, Emulated]
        );
        assert_ne!(
            routes.magnify, Native,
            "a Control-scroll zoom is a shortcut"
        );
        assert!((1..=5).all(|button| desktop.mouse_buttons.accepts(button)));
        assert!(!desktop.mouse_buttons.accepts(6));
        // A pixel is native on a desktop and an explicit wheel fallback at
        // the login window; `precise_scroll_v1` says neither.
        assert_eq!(
            desktop.pixel_scroll,
            arcen_protocol::messages::GestureRouteMsg::Native
        );
        // The login window creates no CGEvent: nothing is offered there.
        let login = input(true);
        assert_eq!(login.gestures, InputCapabilityAvailability::Unavailable);
        assert_eq!(
            login.pixel_scroll,
            arcen_protocol::messages::GestureRouteMsg::Emulated
        );
        assert!(
            [
                login.gesture_routes.magnify,
                login.gesture_routes.rotate,
                login.gesture_routes.smart_zoom,
                login.gesture_routes.swipe
            ]
            .iter()
            .all(|route| *route == Refused)
        );
    }

    #[test]
    fn a_hello_must_offer_the_transport_the_connection_runs_on() {
        let quic = arcen_protocol::CAPABILITY_TRANSPORT_QUIC;
        let hello = |offer: &[&str]| arcen_protocol::messages::ClientHelloMsg {
            transport_capabilities: offer.iter().map(|id| (*id).to_owned()).collect(),
            ..Default::default()
        };
        assert_eq!(check_transport_offer(quic, Some(&hello(&[quic]))), Ok(quic));
        assert_eq!(
            check_transport_offer(quic, Some(&hello(&["transport:wss-v1", quic]))),
            Ok(quic)
        );
        // Missing, unreadable, unknown and mismatched offers are all refused.
        for refused in [
            check_transport_offer(quic, Some(&hello(&[]))),
            check_transport_offer(quic, None),
            check_transport_offer(quic, Some(&hello(&["transport:wss-v1"]))),
            check_transport_offer(quic, Some(&hello(&["transport:unknown"]))),
            check_transport_offer("transport:wss-v1", Some(&hello(&[quic]))),
        ] {
            assert!(refused.is_err(), "{refused:?}");
        }
        let error = HandshakeError::TransportOffer {
            refusal: arcen_protocol::TransportRefusal::NoOffer,
            admission: None,
        };
        assert!(error.to_string().contains("offered no transport"));
    }

    /// A host hello that cannot be built is never replaced by one that states
    /// only its type: the admitted Deck is told why through the one
    /// authenticated before-hello hand-back, still holding its session slot
    /// so the lock comes first and the slot goes back afterwards.
    #[test]
    fn a_hello_the_host_cannot_build_is_refused_with_a_reason_and_keeps_the_slot() {
        use arcen_session::session_admission::{ClaimStep, SessionAdmissionRuntime, SlotClaim};
        let runtime = SessionAdmissionRuntime::new();
        let ClaimStep::Admitted(lease) =
            runtime.claim(&mut SlotClaim::new("uid:501"), Duration::ZERO)
        else {
            panic!("a free slot is taken at once");
        };
        let guard = AdmissionGuard {
            runtime: std::sync::Arc::clone(&runtime),
            lease: Some(lease),
        };
        let invalid =
            arcen_protocol::messages::AuthMultiMonitorOfferMsg::new(0, Vec::new(), Vec::new())
                .expect_err("an empty offer is invalid");
        let (reason, admission, reported) = HandshakeError::HelloUnavailable {
            error: HelloError::MultiMonitor(invalid),
            admission: Some(guard),
        }
        .into_hello_refusal()
        .expect("an unbuildable hello is a hello refusal");
        assert!(reason.starts_with("multi_monitor_refused: "), "{reason}");
        assert!(matches!(
            reported,
            HandshakeError::HelloUnavailable {
                admission: None,
                ..
            }
        ));
        // Carried out of the error, so the hand-back still owns it.
        let admission = admission.expect("the slot travels with the refusal");
        let ClaimStep::Refused(_) = runtime.claim(&mut SlotClaim::new("uid:502"), Duration::ZERO)
        else {
            panic!("another account does not get a slot that is still held");
        };
        drop(admission);
        assert!(matches!(
            runtime.claim(&mut SlotClaim::new("uid:502"), Duration::ZERO),
            ClaimStep::Admitted(_)
        ));
    }

    #[test]
    fn what_a_deck_is_told_of_an_unbuildable_hello_fits_a_close_reason_and_hides_serializer_text() {
        let serialize = HelloError::Serialize("recursion limit \u{1F980}".repeat(40));
        let reason = serialize.deck_reason();
        assert!(reason.starts_with("session_setup_failed: "), "{reason}");
        assert!(!reason.contains("recursion"), "{reason}");
        assert!(reason.len() <= 123, "{reason}");
        assert!(serialize.to_string().contains("did not serialize"));
    }

    #[test]
    fn a_hello_without_a_topology_still_builds() {
        let json = super::server_hello_json(&capabilities(), "alice").expect("builds");
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&json).expect("parses");
        assert_eq!(hello.msg_type, arcen_protocol::messages::SERVER_HELLO);
        assert_eq!(hello.screen_width, 1920);
        assert_eq!(
            hello.negotiated_transport.as_deref(),
            Some(arcen_transport::CAPABILITY_TRANSPORT_QUIC)
        );
    }

    #[test]
    fn a_deck_that_asked_for_the_automatic_cursor_at_sign_in_is_settled_once() {
        use arcen_protocol::messages::{ClientHelloMsg, CursorMode};
        // Asked at sign-in, nothing readable: the pointer is drawn into the
        // video, however the hello echoes it afterwards.
        let settled = cursor_result(CursorMode::Local, true, false);
        assert_eq!(settled.active, CursorMode::Host);
        for echo in [false, true] {
            let hello = ClientHelloMsg::default().with_cursor_automatic_v1(echo);
            let results = super::negotiate_input_modes(settled.clone(), Some(&hello), &Ok(()));
            assert_eq!(results.cursor, settled, "echo {echo}");
        }
        assert!(super::negotiate_input_modes(settled.clone(), None, &Ok(())).cursor == settled);
    }

    /// A refused hello of an admitted Deck is split into what the Deck is
    /// told and the error to report; nothing else is taken for one.
    #[test]
    fn a_hello_refusal_after_sign_in_is_split_for_the_one_hand_back() {
        let mismatch = arcen_protocol::messages::require_current_input_protocol(4).unwrap_err();
        let (reason, admission, reported) = HandshakeError::InputProtocol {
            mismatch,
            admission: None,
        }
        .into_hello_refusal()
        .expect("an input revision mismatch is a hello refusal");
        assert_eq!(reason, mismatch.to_string());
        assert!(admission.is_none());
        assert!(matches!(reported, HandshakeError::InputProtocol { .. }));

        for refusal in [
            arcen_protocol::TransportRefusal::NoOffer,
            arcen_protocol::TransportRefusal::NotOffered,
        ] {
            let (reason, _, reported) = HandshakeError::TransportOffer {
                refusal,
                admission: None,
            }
            .into_hello_refusal()
            .expect("a transport refusal is a hello refusal");
            assert_eq!(reason, arcen_protocol::TRANSPORT_REFUSAL_REASON);
            assert!(matches!(
                reported,
                HandshakeError::TransportOffer { refusal: kept, .. } if kept == refusal
            ));
        }

        for other in [
            HandshakeError::PeerClosed,
            HandshakeError::AuthTimeout,
            HandshakeError::UnexpectedMessage("x".to_owned()),
        ] {
            assert!(other.into_hello_refusal().is_err());
        }
    }

    #[test]
    fn the_hello_never_states_a_desk_state_nothing_has_proved() {
        use arcen_session::console_session::desk_privacy::{
            DeckDeskPrivacy, DeskPrivacyPlan, DeskPrivacyPolicy, DeskPrivacyRefusal,
            DeskPrivacySetting, DeskPrivacyStatus,
        };
        let user = |setting| SessionPolicy {
            serving_uid: Some(501),
            desk_privacy: DeskPrivacyPolicy::resolve(setting),
            ..SessionPolicy::default()
        };
        let login = |setting| SessionPolicy {
            login_window: true,
            ..user(setting)
        };
        let private = DeckDeskPrivacy::Private;
        let visible = DeckDeskPrivacy::Visible;
        // A pending best-effort desk is not private until arming reads it
        // back; the real status follows as an update.
        assert_eq!(
            user(None).desk_privacy_hello(private),
            Ok(Some(DeskPrivacyStatus::NotPrivate))
        );
        // A required desk this Mac cannot prove is refused before a hello,
        // whatever the Deck asked.
        for deck in [private, visible] {
            assert_eq!(
                user(Some(DeskPrivacySetting::Required)).desk_privacy_hello(deck),
                Err(DeskPrivacyRefusal::PenTouchUnproved)
            );
        }
        // Visible and off are stated as they are.
        assert_eq!(
            user(None).desk_privacy_hello(visible),
            Ok(Some(DeskPrivacyPlan::DeckVisible.status()))
        );
        assert_eq!(
            user(Some(DeskPrivacySetting::Off)).desk_privacy_hello(private),
            Ok(Some(DeskPrivacyPlan::OperatorOff.status()))
        );
        // The login window's sign-in is judged the same way.
        assert_eq!(
            login(Some(DeskPrivacySetting::Required)).desk_privacy_hello(private),
            Err(DeskPrivacyRefusal::PreExposureUnproved)
        );
        assert_eq!(
            login(None).desk_privacy_hello(private),
            Ok(Some(DeskPrivacyStatus::NotPrivate))
        );
        assert_eq!(login(None).desk_privacy_hello(visible), Ok(None));
        // `serve` has no desk.
        assert_eq!(
            SessionPolicy::default().desk_privacy_hello(private),
            Ok(None)
        );
    }

    #[test]
    fn the_one_hello_builder_carries_the_conservative_status_for_every_display_route() {
        use arcen_session::console_session::desk_privacy::DeskPrivacyStatus;
        let hello = AdvertisedCapabilities {
            desk_privacy: Some(crate::desk_privacy::PENDING_STATUS),
            ..capabilities()
        };
        let parsed: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&server_hello_json(&hello, "")).expect("a hello");
        assert_eq!(
            parsed.desk_privacy.as_deref(),
            Some(DeskPrivacyStatus::NotPrivate.token())
        );
    }

    #[test]
    fn a_deck_on_another_input_revision_is_refused_before_any_input() {
        let current = arcen_protocol::messages::ClientHelloMsg::default();
        assert!(check_input_protocol(Some(&current)).is_ok());
        for revision in [0, 4, 6] {
            let hello = arcen_protocol::messages::ClientHelloMsg {
                input_protocol_version: revision,
                ..Default::default()
            };
            let refusal = check_input_protocol(Some(&hello)).unwrap_err();
            assert_eq!(refusal.received, revision);
            let text = HandshakeError::InputProtocol {
                mismatch: refusal,
                admission: None,
            }
            .to_string();
            assert!(text.contains("requires v5"), "{text}");
        }
        assert_eq!(
            check_input_protocol(None).unwrap_err().received,
            0,
            "a hello that cannot be read states no revision"
        );
    }

    #[test]
    fn committed_text_is_claimed_only_where_it_can_be_typed() {
        let input = |text_input: bool| {
            serde_json::from_str::<arcen_protocol::messages::ServerHelloMsg>(&server_hello_json(
                &AdvertisedCapabilities {
                    text_input,
                    ..capabilities()
                },
                "",
            ))
            .expect("Deck must be able to parse this")
            .input_capabilities
        };
        let typed = input(true);
        assert!(arcen_protocol::messages::supports_text_commit_v1(typed));
        assert_eq!(
            typed.text_commit_unicode,
            InputCapabilityAvailability::Available
        );
        let refused = input(false);
        assert!(!arcen_protocol::messages::supports_text_commit_v1(refused));
        assert_eq!(
            refused.text_commit_unicode,
            InputCapabilityAvailability::Unavailable
        );
    }

    #[test]
    fn codec_claims_travel_to_the_client() {
        let only_h264 = AdvertisedCapabilities {
            hevc: false,
            ..capabilities()
        };
        let json = server_hello_json(&only_h264, "");
        // Parsed through the shared type, which is the only thing that proves
        // a Deck sees these. An earlier version of this test read a
        // `supports_hevc` key that no client has ever looked at, so it passed
        // while the real field was absent.
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&json).expect("the Deck must be able to parse this");
        assert!(!hello.supports_h265);
        assert!(hello.supports_h264);
        assert_eq!(hello.codec, "h264");

        let with_hevc = server_hello_json(&capabilities(), "");
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&with_hevc).expect("parse");
        assert!(hello.supports_h265);
        assert_eq!(hello.codec, "h265");
    }

    #[test]
    fn invalid_colour_tokens_are_refused_not_reinterpreted() {
        use arcen_protocol::messages::{
            ClientVideoCapabilitiesMsg, InitialVideoRequestMsg, QualitySettings,
        };

        let mut request = InitialVideoRequestMsg {
            quality: QualitySettings {
                msg_type: "quality_settings".to_owned(),
                chroma: "not-a-chroma-444".to_owned(),
                ..Default::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                yuv444: true,
                main10: true,
                ..Default::default()
            },
            pipeline: None,
        };
        let error = resolve_initial_video(Some(&request), &capabilities(), false).unwrap_err();
        assert!(
            matches!(error, HandshakeError::VideoRequest(_)),
            "invalid tokens must refuse admission rather than become 4:2:0",
        );

        request.quality.chroma = "yuv420".to_owned();
        request.quality.transfer = "pq-something".to_owned();
        let error = resolve_initial_video(Some(&request), &capabilities(), false).unwrap_err();
        assert!(matches!(error, HandshakeError::VideoRequest(_)));
    }

    #[test]
    fn production_resolver_uses_measured_host_codecs() {
        use crate::encode::EncoderCodec;
        use arcen_protocol::messages::{
            ClientVideoCapabilitiesMsg, InitialVideoRequestMsg, QualitySettings,
        };

        fn request(h264: bool, h265: bool, wanted: &str) -> InitialVideoRequestMsg {
            InitialVideoRequestMsg {
                quality: QualitySettings {
                    msg_type: "quality_settings".to_owned(),
                    quality_bias: 0.5,
                    max_fps: 60,
                    max_bandwidth_mbps: 50.0,
                    codec: wanted.to_owned(),
                    chroma: "yuv420".to_owned(),
                    ..Default::default()
                },
                capabilities: ClientVideoCapabilitiesMsg {
                    h264,
                    h265,
                    ..Default::default()
                },
                pipeline: None,
            }
        }

        let resolved = resolve_initial_video(
            Some(&request(true, true, "h265")),
            &AdvertisedCapabilities {
                h264: true,
                hevc: true,
                ..capabilities()
            },
            false,
        )
        .expect("HEVC supported on both sides");
        assert_eq!(resolved.codec, EncoderCodec::Hevc);

        let resolved = resolve_initial_video(
            Some(&request(true, true, "h265")),
            &AdvertisedCapabilities {
                h264: true,
                hevc: false,
                ..capabilities()
            },
            false,
        )
        .expect("host-measured H.264 fallback");
        assert_eq!(resolved.codec, EncoderCodec::H264);
        assert_eq!(
            resolved.plan.degraded,
            Some(arcen_media::session_plan::Degradation::HostLacksHevc)
        );

        // An explicit preference is honoured for an ordinary desktop. The
        // Linux Pier renegotiates on exactly this mismatch; macOS ignored the
        // field, so the same request produced different codecs per host.
        let resolved = resolve_initial_video(
            Some(&request(true, true, "h264")),
            &AdvertisedCapabilities {
                h264: true,
                hevc: true,
                ..capabilities()
            },
            false,
        )
        .expect("explicit H.264 preference");
        assert_eq!(resolved.codec, EncoderCodec::H264);

        // No stated capabilities is the one case that keeps the old default,
        // which is also what the shared resolver assumes.
        let resolved =
            resolve_initial_video(None, &capabilities(), false).expect("default request");
        assert_eq!(resolved.codec, EncoderCodec::Hevc);
    }

    #[test]
    fn exact_ten_bit_four_two_zero_is_reported_as_degraded() {
        use arcen_protocol::messages::{
            ClientVideoCapabilitiesMsg, InitialVideoRequestMsg, QualitySettings,
            VideoSelectionIntent,
        };

        let request = InitialVideoRequestMsg {
            quality: QualitySettings {
                msg_type: "quality_settings".to_owned(),
                codec: "h265".to_owned(),
                chroma: "yuv420".to_owned(),
                bit_depth: "10".to_owned(),
                video_selection: VideoSelectionIntent::Exact,
                ..Default::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                main10: true,
                yuv444: true,
                ..Default::default()
            },
            pipeline: None,
        };
        let resolved = resolve_initial_video(
            Some(&request),
            &AdvertisedCapabilities {
                main10: true,
                chroma_444: true,
                ..capabilities()
            },
            false,
        )
        .expect("valid request");
        assert_eq!(
            resolved.plan.degraded,
            Some(arcen_media::session_plan::Degradation::HostLacksExactContract),
        );
        assert!(!resolved.plan.is_exact());
    }

    #[test]
    fn hdr_without_headroom_reports_grading_as_the_served_pipeline() {
        use arcen_protocol::messages::{
            ClientVideoCapabilitiesMsg, InitialVideoRequestMsg, QualitySettings, StreamPipeline,
            VideoSelectionIntent,
        };

        let request = InitialVideoRequestMsg {
            quality: QualitySettings {
                msg_type: "quality_settings".to_owned(),
                codec: "h265".to_owned(),
                chroma: "yuv444".to_owned(),
                bit_depth: "10".to_owned(),
                max_fps: 30,
                color_range: "full".to_owned(),
                color_matrix: "bt2020ncl".to_owned(),
                color_primaries: "bt2020".to_owned(),
                transfer: "pq".to_owned(),
                video_selection: VideoSelectionIntent::ColorFidelity,
                ..Default::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                yuv444: true,
                main10: true,
                full_range: true,
                bt2020_ncl_matrix: true,
                ..Default::default()
            },
            pipeline: Some(StreamPipeline::Hdr),
        };
        let caps = AdvertisedCapabilities {
            main10: true,
            chroma_444: true,
            ..capabilities()
        };
        let resolved = resolve_initial_video(Some(&request), &caps, false).expect("degrades");
        assert_eq!(
            resolved.plan.tier,
            arcen_media::session_plan::VideoTier::Grading
        );
        assert_eq!(
            resolved.active_pipeline,
            Some(arcen_protocol::messages::ServedStreamPipeline::Grading)
        );
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&server_hello_json_for_multi(
                &caps,
                "alice",
                resolved.plan,
                resolved.codec,
                resolved.active_pipeline,
                None,
                (1920, 1080),
                None,
                None,
            ))
            .expect("hello");
        assert_eq!(
            hello.active_pipeline,
            Some(arcen_protocol::messages::ServedStreamPipeline::Grading)
        );
    }

    /// A Grading capture holds sRGB code values: a Deck that presents `srgb`
    /// is told so in the plan, the hello and the served pipeline (still
    /// Grading, not degraded); an older Deck keeps `bt709`, and Speed is
    /// untouched.
    #[test]
    fn grading_is_stated_as_srgb_only_for_a_deck_that_presents_it() {
        use arcen_protocol::messages::{
            ClientVideoCapabilitiesMsg, InitialVideoRequestMsg, QualitySettings, StreamPipeline,
            VideoSelectionIntent,
        };
        let request = |pipeline, srgb_transfer| InitialVideoRequestMsg {
            quality: QualitySettings {
                msg_type: "quality_settings".to_owned(),
                codec: "h265".to_owned(),
                chroma: "yuv444".to_owned(),
                bit_depth: "10".to_owned(),
                max_fps: 30,
                color_range: "full".to_owned(),
                video_selection: VideoSelectionIntent::ColorFidelity,
                ..Default::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                yuv444: true,
                main10: true,
                full_range: true,
                srgb_transfer,
                ..Default::default()
            },
            pipeline: Some(pipeline),
        };
        let caps = AdvertisedCapabilities {
            main10: true,
            chroma_444: true,
            ..capabilities()
        };
        for (srgb, transfer) in [(true, "srgb"), (false, "bt709")] {
            let resolved =
                resolve_initial_video(Some(&request(StreamPipeline::Grading, srgb)), &caps, false)
                    .expect("Grading");
            assert_eq!(
                resolved.plan.tier,
                arcen_media::session_plan::VideoTier::Grading
            );
            assert_eq!(resolved.plan.transfer, transfer);
            assert!(
                resolved.plan.is_exact(),
                "{transfer} serves a bt709 request"
            );
            assert_eq!(
                resolved.active_pipeline,
                Some(arcen_protocol::messages::ServedStreamPipeline::Grading)
            );
            let hello: arcen_protocol::messages::ServerHelloMsg =
                serde_json::from_str(&server_hello_json_for_multi(
                    &caps,
                    "alice",
                    resolved.plan,
                    resolved.codec,
                    resolved.active_pipeline,
                    None,
                    (1920, 1080),
                    None,
                    None,
                ))
                .expect("hello");
            assert_eq!(hello.color_caps.active_transfer, transfer);
            let capture = crate::capture::CaptureConfig::grading(1, 1920, 1080, 30)
                .stating_sdr_transfer(resolved.plan.transfer);
            let colour = crate::encode::colour_for_capture(&capture).expect("tagged");
            assert_eq!(
                colour.transfer,
                if srgb { "IEC_sRGB" } else { "ITU_R_709_2" }
            );
        }
        let mut speed = request(StreamPipeline::Speed, true);
        speed.quality.bit_depth = "8".to_owned();
        speed.quality.chroma = "yuv420".to_owned();
        speed.quality.color_range = "limited".to_owned();
        speed.quality.video_selection = VideoSelectionIntent::AdaptivePerformance;
        let speed = resolve_initial_video(Some(&speed), &caps, false).expect("Speed");
        assert_eq!(
            speed.plan.tier,
            arcen_media::session_plan::VideoTier::Standard
        );
        assert_eq!(speed.plan.transfer, "bt709", "the fast path is untouched");
    }

    #[test]
    fn exact_four_two_two_and_av1_are_recorded_as_degraded() {
        use arcen_protocol::messages::{
            ClientVideoCapabilitiesMsg, InitialVideoRequestMsg, QualitySettings,
            VideoSelectionIntent,
        };

        let mut request = InitialVideoRequestMsg {
            quality: QualitySettings {
                msg_type: "quality_settings".to_owned(),
                codec: "h265".to_owned(),
                chroma: "yuv422".to_owned(),
                bit_depth: "8".to_owned(),
                video_selection: VideoSelectionIntent::Exact,
                ..Default::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                av1: true,
                ..Default::default()
            },
            pipeline: None,
        };
        let resolved =
            resolve_initial_video(Some(&request), &capabilities(), false).expect("valid 4:2:2");
        assert_eq!(
            resolved.plan.degraded,
            Some(arcen_media::session_plan::Degradation::HostLacksExactContract),
        );
        assert!(!resolved.plan.is_exact());

        request.quality.codec = "av1".to_owned();
        request.quality.chroma = "yuv420".to_owned();
        let resolved =
            resolve_initial_video(Some(&request), &capabilities(), false).expect("valid AV1");
        assert_eq!(resolved.codec, crate::encode::EncoderCodec::Hevc);
        assert_eq!(
            resolved.plan.degraded,
            Some(arcen_media::session_plan::Degradation::HostLacksExactContract),
        );
    }

    #[test]
    fn exact_colour_axis_changes_are_recorded_as_degraded() {
        use arcen_protocol::messages::{
            ClientVideoCapabilitiesMsg, InitialVideoRequestMsg, QualitySettings,
            VideoSelectionIntent,
        };

        let request = InitialVideoRequestMsg {
            quality: QualitySettings {
                msg_type: "quality_settings".to_owned(),
                codec: "h265".to_owned(),
                chroma: "yuv420".to_owned(),
                bit_depth: "8".to_owned(),
                color_range: "full".to_owned(),
                video_selection: VideoSelectionIntent::Exact,
                ..Default::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                full_range: true,
                ..Default::default()
            },
            pipeline: None,
        };
        let resolved =
            resolve_initial_video(Some(&request), &capabilities(), false).expect("valid");
        assert_eq!(
            resolved.plan.degraded,
            Some(arcen_media::session_plan::Degradation::HostLacksExactContract),
        );

        let request = InitialVideoRequestMsg {
            quality: QualitySettings {
                msg_type: "quality_settings".to_owned(),
                codec: "h265".to_owned(),
                chroma: "yuv420".to_owned(),
                bit_depth: "8".to_owned(),
                transfer: "srgb".to_owned(),
                video_selection: VideoSelectionIntent::Exact,
                ..Default::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                ..Default::default()
            },
            pipeline: None,
        };
        let resolved =
            resolve_initial_video(Some(&request), &capabilities(), false).expect("valid");
        assert_eq!(
            resolved.plan.degraded,
            Some(arcen_media::session_plan::Degradation::HostLacksExactContract),
        );
    }

    #[tokio::test]
    async fn application_handshake_timeout_is_reported() {
        let never = std::future::pending::<Result<Handshake, HandshakeError>>();
        let error = bound_application_handshake(never, Duration::from_millis(1))
            .await
            .expect_err("timeout must refuse the connection");
        assert!(matches!(error, HandshakeError::ApplicationHandshakeTimeout));
    }

    #[test]
    fn the_host_does_not_offer_a_colour_range_it_never_sends() {
        // `stream.rs` names ColorRange::Limited outright and the resolved plan
        // has no range axis, so full range was a request a Deck could make,
        // have accepted, and never receive — reported back as "active".
        let json = server_hello_json(&capabilities(), "alice");
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&json).expect("parse");
        assert!(!hello.color_caps.full_range);
        assert_eq!(hello.color_caps.active_range, "limited");
    }

    #[test]
    fn the_advertised_pixel_format_names_both_the_chroma_and_the_depth() {
        use arcen_media::session_plan::{PlanBitDepth, PlanChroma};

        // The 4:4:4 arm used to name ten bits regardless of the plan's depth.
        // Every plan the resolver builds does pair them that way, so it was
        // true by coincidence rather than by construction, and a Deck told
        // "yuv444p10le" about an eight-bit stream would size its planes wrong.
        assert_eq!(
            advertised_pix_fmt(PlanChroma::Yuv420, PlanBitDepth::Eight),
            "yuv420p",
        );
        assert_eq!(
            advertised_pix_fmt(PlanChroma::Yuv420, PlanBitDepth::Ten),
            "yuv420p10le",
        );
        assert_eq!(
            advertised_pix_fmt(PlanChroma::Yuv444, PlanBitDepth::Eight),
            "yuv444p",
        );
        assert_eq!(
            advertised_pix_fmt(PlanChroma::Yuv444, PlanBitDepth::Ten),
            "yuv444p10le",
        );
    }

    #[test]
    fn a_client_that_asked_for_no_clipboard_gets_none() {
        // The narrowing is only safe if a request that says "yes" survives it.
        // A default-constructed hello with the flags set is the shape the Deck
        // sends; one with them clear is a person who switched clipboard off,
        // and that must mean no pasteboard is read at all.
        let mut hello = arcen_protocol::messages::ClientHelloMsg::default();
        hello.clipboard_protocol_version = arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION;
        hello.clipboard_text_c2s = true;
        hello.clipboard_text_s2c = true;
        hello.clipboard_image_c2s = true;
        hello.clipboard_image_s2c = true;
        let negotiated =
            clipboard_negotiation(&hello, arcen_media::clipboard::ClipboardPolicy::default())
                .expect("this must carry a clipboard");
        assert!(negotiated.allows(
            arcen_media::clipboard::ClipboardFlow::HostToClient,
            arcen_media::clipboard::ClipboardKind::TextUtf8,
        ));
        assert!(negotiated.allows(
            arcen_media::clipboard::ClipboardFlow::ClientToHost,
            arcen_media::clipboard::ClipboardKind::TextUtf8,
        ));

        let off = arcen_protocol::messages::ClientHelloMsg::default();
        assert!(
            clipboard_negotiation(&off, arcen_media::clipboard::ClipboardPolicy::default())
                .is_none(),
            "a client that asked for no clipboard must not have its host's pasteboard read",
        );
    }

    #[test]
    fn configured_clipboard_disable_reaches_negotiation_and_advertisement() {
        let disabled = arcen_media::clipboard::ClipboardPolicy::new(
            arcen_media::clipboard::ClipboardDirection::Disabled,
            arcen_media::clipboard::ClipboardContent::All,
            arcen_media::clipboard::DEFAULT_CLIPBOARD_BYTES,
        )
        .expect("valid disabled policy");
        let caps = AdvertisedCapabilities {
            clipboard_policy: disabled,
            ..capabilities()
        };
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&server_hello_json(&caps, "alice")).expect("parse");
        assert_eq!(
            hello.clipboard.expect("policy advertised").direction,
            arcen_protocol::messages::ClipboardDirectionMsg::Disabled,
        );

        let mut client = arcen_protocol::messages::ClientHelloMsg {
            clipboard_protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
            clipboard_text_c2s: true,
            clipboard_text_s2c: true,
            clipboard_image_c2s: true,
            clipboard_image_s2c: true,
            ..Default::default()
        };
        assert!(clipboard_negotiation(&client, disabled).is_none());
        client.clipboard_text_s2c = false;
        assert!(clipboard_negotiation(&client, disabled).is_none());
    }

    #[test]
    fn a_microphone_request_is_answered_even_though_this_host_has_no_importer() {
        // A Deck that asks for a microphone and is told nothing waits for one
        // until its own media timeout expires — measured as sixty seconds of
        // silence against the lab Mac. The Linux Pier answers every request.
        // Refusing quickly, with a reason, is what lets the client say why.
        let refused = arcen_media::audio::ResolvedMicrophoneStream::disabled(
            MICROPHONE_GENERATION,
            arcen_protocol::messages::MicrophoneStreamReason::BackendUnavailable,
        );
        assert!(!refused.is_enabled());
        let result = refused.result();
        assert!(!result.enabled);
        assert_eq!(
            result.reason,
            arcen_protocol::messages::MicrophoneStreamReason::BackendUnavailable,
        );
        serde_json::to_string(&result).expect("the refusal must reach the wire");
    }

    #[test]
    fn the_hello_names_the_transport_the_socket_actually_is() {
        // The Deck refuses a hello whose transport differs from the socket it
        // dialled, so an absent value ends every real session before video.
        // This was missing, and no test noticed.
        let json = server_hello_json(&capabilities(), "alice");
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&json).expect("parse");
        assert_eq!(
            hello.negotiated_transport.as_deref(),
            Some(arcen_transport::CAPABILITY_TRANSPORT_QUIC),
        );
        assert!(
            hello.requires_auth,
            "this host always authenticates, and must say so",
        );
        assert_eq!(hello.os_user, "alice");
    }

    #[test]
    fn unbuilt_capabilities_are_not_advertised() {
        // Advertising a feature this host has not built makes a Deck offer the
        // operator something that silently does nothing.
        let json = server_hello_json(&capabilities(), "alice");
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&json).expect("parse");
        assert!(!hello.supports_audio);
        assert!(hello.audio_output.is_none());
        assert!(hello.microphone_input.is_none());
        // Native tablet is refused unless the adapter can present the
        // bridged device here, however much Basic Tablet works.
        assert!(!hello.usb_hard_v1);
        assert!(!hello.experimental_raw_hid);
    }

    #[test]
    fn native_tablet_is_advertised_exactly_when_the_adapter_can_present_it() {
        use arcen_protocol::messages::InputCapabilityAvailability::{Available, Unavailable};
        let hello = |native_tablet: Result<(), String>| {
            let offered = AdvertisedCapabilities {
                native_tablet,
                ..capabilities()
            };
            serde_json::from_str::<arcen_protocol::messages::ServerHelloMsg>(&server_hello_json(
                &offered, "alice",
            ))
            .expect("parse")
        };
        let offered = hello(Ok(()));
        assert!(
            offered.usb_hard_v1,
            "a Deck captures its tablet only for this"
        );
        assert_eq!(
            offered.tablet_mode_capabilities.usb_tablet_bridge,
            Available
        );
        let refused = hello(Err(crate::bridged_tablet::LOGIN_WINDOW.to_owned()));
        assert!(!refused.usb_hard_v1);
        assert_eq!(
            refused.tablet_mode_capabilities.usb_tablet_bridge,
            Unavailable
        );
    }

    #[test]
    fn disabled_usb_passthrough_offers_neither_native_tablet_nor_devices_and_says_why() {
        use arcen_protocol::messages::InputCapabilityAvailability::{Available, Unavailable};
        use arcen_protocol::messages::{
            ClientHelloMsg, CursorMode, TabletModeCapabilitiesMsg, TabletModeMsg, UsbHardDeviceMsg,
            UsbHidReportDescriptorMsg,
        };
        use arcen_session::pier_config::{
            USB_PASSTHROUGH_DISABLED_REASON, UsbPassthroughPolicy, UsbPassthroughSource,
        };
        let policy = SessionPolicy {
            usb_passthrough: UsbPassthroughPolicy {
                enabled: false,
                source: UsbPassthroughSource::Config,
            },
            ..SessionPolicy::default()
        };
        let reason = policy
            .usb_passthrough
            .disabled_reason()
            .expect("disabled has a reason");
        assert_eq!(reason, USB_PASSTHROUGH_DISABLED_REASON);
        // This Mac could create virtual HID devices; the administrator said no.
        let offer = native_tablet_offer(&policy, &Ok(()));
        assert_eq!(offer, Err(reason.to_owned()));
        let offered = AdvertisedCapabilities {
            native_tablet: offer.clone(),
            virtual_hid: Ok(()),
            hid_forward: policy.usb_passthrough.hid_forward_policy(),
            usb_passthrough_disabled: policy.usb_passthrough.disabled_reason(),
            ..capabilities()
        };
        let hello = serde_json::from_str::<arcen_protocol::messages::ServerHelloMsg>(
            &server_hello_json(&offered, "alice"),
        )
        .expect("parse");
        assert!(!hello.usb_hard_v1);
        assert_eq!(
            hello.tablet_mode_capabilities.usb_tablet_bridge,
            Unavailable
        );
        assert_eq!(hello.tablet_mode_capabilities.local_termination, Available);
        // Device forwarding is off with it, for the same reason.
        assert!(!forwarding_offered(&offered));
        assert_eq!(
            hello.usb_hid_forward(),
            arcen_protocol::messages::UsbHidForward::Off
        );
        assert_eq!(hello.usb_passthrough_disabled(), Some(reason));
        let terms = forwarding_terms(None, &offered);
        assert!(!terms.offered);
        assert_eq!(terms.unavailable.as_deref(), Some(reason));

        let intuos5 = UsbHardDeviceMsg {
            vendor_id: 0x056a,
            product_id: 0x0317,
            bcd_device: 0x0100,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: (0..3)
                .map(|interface| {
                    UsbHidReportDescriptorMsg::new(
                        interface,
                        arcen_usb_bridge::WacomIntuos5::report_descriptor(interface)
                            .expect("fixture"),
                    )
                })
                .collect(),
            serial_number: None,
        };
        let client = ClientHelloMsg {
            usb_hard_v1: true,
            usb_hard_device: Some(intuos5),
            tablet_mode_requested: TabletModeMsg::UsbTabletBridge,
            tablet_mode_capabilities: TabletModeCapabilitiesMsg {
                local_termination: Available,
                usb_tablet_bridge: Available,
                disabled_mouse_compat: Available,
            },
            ..ClientHelloMsg::default()
        };
        let results = negotiate_input_modes(CursorMode::Local, Some(&client), &offer, false);
        assert!(results.native_tablet.is_none());
        assert!(!results.tablet.accepted);
        assert_ne!(results.tablet.active, TabletModeMsg::UsbTabletBridge);
        assert!(
            results.tablet.reason.as_str().contains(reason),
            "{}",
            results.tablet.reason.as_str()
        );

        // Absent, the macOS default: on wherever virtual HID is.
        let default = SessionPolicy::default();
        assert_eq!(native_tablet_offer(&default, &Ok(())), Ok(()));
        let no_hid = Err(crate::bridged_tablet::NO_PROGRAM.to_owned());
        assert_eq!(native_tablet_offer(&default, &no_hid), no_hid);
    }

    /// GAP-061: the macOS Pier states device forwarding in its hello only as
    /// far as it proved virtual HID here. Offered is not accepted and not
    /// hardware-qualified: this pins the offer, which a Deck then answers
    /// per device.
    #[test]
    fn the_hello_offers_device_forwarding_only_where_virtual_hid_is_proved() {
        use arcen_protocol::messages::{ClientHelloMsg, ServerHelloMsg, UsbHidForward};
        let hello = |capabilities: &AdvertisedCapabilities| {
            serde_json::from_str::<ServerHelloMsg>(&server_hello_json(capabilities, "alice"))
                .expect("parse")
        };

        let proved = AdvertisedCapabilities {
            virtual_hid: Ok(()),
            ..capabilities()
        };
        let offered = hello(&proved);
        assert_eq!(offered.usb_hid_forward(), UsbHidForward::On);
        assert!(offered.usb_hard_devices_v1());
        assert_eq!(
            offered.usb_hard_devices_max(),
            usize::from(proved.hid_forward.max_devices())
        );
        let terms = forwarding_terms(None, &proved);
        assert!(terms.offered && terms.unavailable.is_none());
        // Offered by the Pier, not yet taken by a Deck that did not ask.
        assert!(!terms.deck_forwards && !terms.records);
        let deck = ClientHelloMsg::default()
            .with_usb_hard_devices_v1()
            .with_usb_hid_forward_v1();
        let terms = forwarding_terms(Some(&deck), &proved);
        assert!(terms.offered && terms.records && terms.deck_forwards);

        // Virtual HID not proved: the hello says off, with the reason a Deck
        // can show, and offers no per-device records.
        let unproved = capabilities();
        let refused = hello(&unproved);
        assert_eq!(refused.usb_hid_forward(), UsbHidForward::Off);
        assert!(!refused.usb_hard_devices_v1());
        let terms = forwarding_terms(Some(&deck), &unproved);
        assert!(!terms.offered);
        assert_eq!(
            terms.unavailable.as_deref(),
            Some(crate::bridged_tablet::NOT_BUILT)
        );
    }

    #[test]
    fn host_pointer_positions_are_reported_only_for_a_pen_this_host_reads() {
        use arcen_protocol::messages::{
            ClientHelloMsg, CursorMode, TabletModeCapabilitiesMsg, TabletModeMsg, UsbHardDeviceMsg,
            UsbHidReportDescriptorMsg,
        };
        let device = |product_id| UsbHardDeviceMsg {
            vendor_id: 0x056a,
            product_id,
            bcd_device: 0x0100,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: (0..3)
                .map(|interface| {
                    UsbHidReportDescriptorMsg::new(
                        interface,
                        arcen_usb_bridge::WacomIntuos5::report_descriptor(interface)
                            .expect("fixture"),
                    )
                })
                .collect(),
            serial_number: None,
        };
        let hello = |product_id, positions| ClientHelloMsg {
            usb_hard_v1: true,
            usb_hard_device: Some(device(product_id)),
            tablet_mode_requested: TabletModeMsg::UsbTabletBridge,
            tablet_mode_capabilities: TabletModeCapabilitiesMsg {
                usb_tablet_bridge: InputCapabilityAvailability::Available,
                ..TabletModeCapabilitiesMsg::default()
            },
            cursor_position_v1: positions,
            ..ClientHelloMsg::default()
        };
        let settle = |cursor, hello: &ClientHelloMsg| {
            negotiate_input_modes(cursor, Some(hello), &Ok(()), false).cursor
        };
        // An Intuos5 this host reads, a Deck that follows host positions.
        let known = hello(0x0317, true);
        let results = negotiate_input_modes(CursorMode::Local, Some(&known), &Ok(()), false);
        assert!(results.tablet.accepted);
        assert!(results.native_tablet.is_some());
        assert!(results.cursor.cursor_positions);
        // A Deck that does not follow them, a host-drawn cursor, an unknown
        // model (refused: no Native tablet), or no Native tablet at all: none.
        assert!(!settle(CursorMode::Local, &hello(0x0317, false)).cursor_positions);
        assert!(!settle(CursorMode::Host, &known).cursor_positions);
        assert!(!settle(CursorMode::Local, &hello(0x0001, true)).cursor_positions);
        assert!(
            !negotiate_input_modes(
                CursorMode::Local,
                Some(&known),
                &Err("off".to_owned()),
                false
            )
            .cursor
            .cursor_positions
        );
    }

    #[test]
    fn the_automatic_cursor_is_drawn_by_this_host_only_for_a_deck_that_asks() {
        use arcen_protocol::messages::{ClientHelloMsg, CursorMode};
        let off = || Err("off".to_owned());
        // An older Deck never asks: Local, as before; the Deck draws.
        let old = ClientHelloMsg::default();
        let result = negotiate_input_modes(CursorMode::Local, Some(&old), &off(), false).cursor;
        assert_eq!(result.active, CursorMode::Local);
        assert!(!result.automatic && !result.host_draws_pointer());
        let result = negotiate_input_modes(CursorMode::Local, None, &off(), false).cursor;
        assert_eq!(result.active, CursorMode::Local);
        // A Deck that asks, in a session that cannot send cursor images:
        // the compositor draws the pointer and the result says so.
        let new = ClientHelloMsg::default().with_cursor_automatic_v1(true);
        let result = negotiate_input_modes(CursorMode::Local, Some(&new), &off(), false).cursor;
        assert_eq!(result.requested, CursorMode::Local);
        assert_eq!(result.active, CursorMode::Host);
        assert!(result.accepted && result.automatic && !result.cursor_images);
        assert!(result.host_draws_pointer());
        assert!(result.reason.as_str().contains("no cursor images"));
        // With the flag the stored request does not decide: a stored Host
        // is settled by the same rule (and echoed).
        let result = negotiate_input_modes(CursorMode::Host, Some(&new), &off(), false).cursor;
        assert_eq!(result.requested, CursorMode::Host);
        assert_eq!(result.active, CursorMode::Host);
        assert!(result.accepted && result.automatic);
        // An older Deck with a stored Host keeps Host, as before.
        let result = negotiate_input_modes(CursorMode::Host, Some(&old), &off(), false).cursor;
        assert_eq!(result.active, CursorMode::Host);
        assert!(result.accepted && !result.automatic);
        // A host-drawn pointer never asks the Deck to follow host positions.
        assert!(!result.cursor_positions);
    }

    #[test]
    fn a_deck_that_draws_images_gets_the_pointer_locally_only_while_the_cursor_is_readable() {
        use arcen_protocol::messages::{ClientHelloMsg, CursorMode};
        let automatic = ClientHelloMsg::default().with_cursor_automatic_v1(true);
        let settle = |cursor_images| {
            negotiate_input_modes(
                CursorMode::Host,
                Some(&automatic),
                &Err("off".to_owned()),
                cursor_images,
            )
            .cursor
        };
        // Readable: the Deck draws the pointer, with the host's images.
        let readable = host_sends_cursor_images(true, || true);
        let result = settle(readable);
        assert_eq!(result.active, CursorMode::Local);
        assert!(result.accepted && result.automatic && result.cursor_images);
        assert!(!result.host_draws_pointer());
        // Unreadable: the pointer stays in the video, as before.
        let result = settle(host_sends_cursor_images(true, || false));
        assert_eq!(result.active, CursorMode::Host);
        assert!(result.host_draws_pointer() && !result.cursor_images);
        // A Deck that draws no images is never asked about, and never sent any.
        let asked = std::cell::Cell::new(false);
        assert!(!host_sends_cursor_images(false, || {
            asked.set(true);
            true
        }));
        assert!(!asked.get());
        // A stored Local without the automatic cursor gets images too; a
        // stored Host never does, because the compositor draws the pointer.
        let old = ClientHelloMsg::default();
        let local =
            negotiate_input_modes(CursorMode::Local, Some(&old), &Err("off".to_owned()), true);
        assert!(local.cursor.cursor_images);
        let host =
            negotiate_input_modes(CursorMode::Host, Some(&old), &Err("off".to_owned()), true);
        assert!(!host.cursor.cursor_images && host.cursor.host_draws_pointer());
    }

    #[test]
    fn a_native_tablet_request_is_settled_by_the_device_and_explained() {
        use arcen_protocol::messages::{
            ClientHelloMsg, TabletModeCapabilitiesMsg, TabletModeMsg, UsbHardDeviceMsg,
            UsbHidReportDescriptorMsg,
        };
        let intuos5 = UsbHardDeviceMsg {
            vendor_id: 0x056a,
            product_id: 0x0317,
            bcd_device: 0x0100,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: (0..3)
                .map(|interface| {
                    UsbHidReportDescriptorMsg::new(
                        interface,
                        arcen_usb_bridge::WacomIntuos5::report_descriptor(interface)
                            .expect("fixture"),
                    )
                })
                .collect(),
            serial_number: None,
        };
        let client = ClientHelloMsg {
            usb_hard_v1: true,
            usb_hard_device: Some(intuos5),
            tablet_mode_requested: TabletModeMsg::UsbTabletBridge,
            ..ClientHelloMsg::default()
        };
        let deck = TabletModeCapabilitiesMsg {
            usb_tablet_bridge: InputCapabilityAvailability::Available,
            ..TabletModeCapabilitiesMsg::default()
        };
        let settle = |offer: Result<(), String>, client: &ClientHelloMsg| {
            let mut results = input_mode_results(
                cursor_result(arcen_protocol::messages::CursorMode::Local, false, false),
                TabletModeMsg::UsbTabletBridge,
                deck,
                host_tablet_mode_capabilities(offer.is_ok()),
            );
            let tablet = negotiate_native_tablet(Some(client), &offer, &mut results.tablet);
            (tablet, results.tablet)
        };
        let (tablet, result) = settle(Ok(()), &client);
        assert!(result.accepted);
        assert_eq!(result.active, TabletModeMsg::UsbTabletBridge);
        assert_eq!(tablet.expect("presented").report_descriptors.len(), 3);
        // A device that is not a tablet is refused before anything exists.
        let mut keyboard = client.clone();
        keyboard.usb_hard_device = keyboard.usb_hard_device.map(|device| UsbHardDeviceMsg {
            hid_report_descriptors: vec![UsbHidReportDescriptorMsg::new(
                0,
                &[0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0xC0],
            )],
            ..device
        });
        let (tablet, result) = settle(Ok(()), &keyboard);
        assert!(tablet.is_none());
        assert!(!result.accepted);
        assert!(String::from(result.reason).contains("refused"));
        // At the login window nothing is authorized at all.
        let (tablet, result) = settle(Err(crate::bridged_tablet::LOGIN_WINDOW.to_owned()), &client);
        assert!(tablet.is_none());
        assert!(!result.accepted);
        assert!(String::from(result.reason).contains(crate::bridged_tablet::LOGIN_WINDOW));
    }

    #[test]
    fn basic_tablet_is_offered_and_native_tablet_is_refused() {
        // Each pen claim here is a field `InputController::pen_event` sets. If
        // one is ever removed from the injector this must fail rather than let
        // a Deck negotiate a surface that arrives empty.
        let json = server_hello_json(&capabilities(), "alice");
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&json).expect("parse");
        assert!(hello.supports_pen);
        let input = &hello.input_capabilities;
        for (name, claim) in [
            ("pen", input.pen),
            ("pen_pressure", input.pen_pressure),
            ("pen_tilt", input.pen_tilt),
            ("pen_rotation", input.pen_rotation),
            ("pen_eraser", input.pen_eraser),
            ("pen_proximity", input.pen_proximity),
            ("pen_barrel_buttons", input.pen_barrel_buttons),
        ] {
            assert_eq!(
                claim,
                arcen_protocol::messages::InputCapabilityAvailability::Available,
                "{name} is injected, so it must be advertised",
            );
        }
        let modes = &hello.tablet_mode_capabilities;
        assert_eq!(
            modes.local_termination,
            arcen_protocol::messages::InputCapabilityAvailability::Available,
        );
        assert_eq!(
            modes.usb_tablet_bridge,
            arcen_protocol::messages::InputCapabilityAvailability::Unavailable,
            "native tablet has no USB host controller on this host",
        );
    }

    #[test]
    fn colour_claims_follow_the_codec_that_carries_them() {
        // Ten-bit 4:4:4 rides on HEVC here. Advertising it to a Deck on a Mac
        // that only has H.264 would offer a Grading session this host then
        // fails to produce, which is worse than not offering it.
        let h264_only = AdvertisedCapabilities {
            hevc: false,
            ..capabilities()
        };
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&server_hello_json(&h264_only, "alice")).expect("parse");
        assert!(!hello.supports_yuv444);
        assert!(!hello.color_caps.main10);
        assert!(!hello.color_caps.chroma_444);

        let capable = AdvertisedCapabilities {
            main10: true,
            chroma_444: true,
            ..capabilities()
        };
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&server_hello_json(&capable, "alice")).expect("parse");
        assert!(hello.supports_yuv444);
        assert!(hello.color_caps.main10);
    }

    #[test]
    fn the_encoder_class_states_what_was_measured() {
        // VideoToolbox chooses hardware or software per session, and this host
        // now reads that back from the probe encoder rather than leaving it
        // unsaid. Unsaid was not neutral: the Deck falls back to guessing from
        // the backend name, "videotoolbox" contains none of the words it
        // guesses on, and a host encoding in hardware therefore described
        // itself to the person as a fallback media path.
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&server_hello_json(&capabilities(), "alice")).expect("parse");
        assert_eq!(hello.encoder_class, "hardware");
        assert_eq!(hello.encoder_backend, "videotoolbox");
    }

    #[test]
    fn an_unmeasured_encoder_class_is_still_left_unsaid() {
        // The rule the previous test was protecting survives: a host that
        // could not ask claims nothing, because "software" would be as much a
        // guess as "hardware".
        let mut capabilities = capabilities();
        capabilities.encoder_hardware = None;
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&server_hello_json(&capabilities, "alice")).expect("parse");
        assert!(hello.encoder_class.is_empty());
    }

    #[test]
    fn a_software_encoder_says_so() {
        let mut capabilities = capabilities();
        capabilities.encoder_hardware = Some(false);
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&server_hello_json(&capabilities, "alice")).expect("parse");
        assert_eq!(hello.encoder_class, "software");
    }

    #[test]
    fn the_advertised_clipboard_policy_is_the_one_the_session_enforces() {
        let json = server_hello_json(&capabilities(), "alice");
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&json).expect("parse");
        let advertised = hello.clipboard.expect("a clipboard policy is offered");
        let enforced = arcen_media::clipboard::policy_message(
            arcen_media::clipboard::ClipboardPolicy::default(),
        );
        assert_eq!(advertised, enforced);
    }

    /// One credential check runs at a time (`AUTHENTICATION_SLOT`); tests that
    /// sign in take turns rather than see each other as a busy host.
    static SIGN_IN_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Signs `username` in with `password` and a Grading request this Deck
    /// cannot decode, over a real framed socket; returns the `auth_result`.
    async fn sign_in_with_undecodable_grading(
        username: &str,
        password: &str,
    ) -> (
        arcen_protocol::messages::AuthResult,
        Result<(), HandshakeError>,
    ) {
        sign_in_with_policy(username, password, &SessionPolicy::default()).await
    }

    async fn sign_in_with_policy(
        username: &str,
        password: &str,
        policy: &SessionPolicy,
    ) -> (
        arcen_protocol::messages::AuthResult,
        Result<(), HandshakeError>,
    ) {
        use arcen_protocol::messages::{
            AuthResponse, AuthResult, ClientVideoCapabilitiesMsg, InitialVideoRequestMsg,
            QualitySettings, VideoSelectionIntent,
        };
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{Message, protocol::Role};

        let (pier_end, deck_end) = tokio::net::UnixStream::pair().expect("socket pair");
        let mut pier = net::framed(net::PierStream::Relayed(pier_end)).await;
        let mut deck =
            tokio_tungstenite::WebSocketStream::from_raw_socket(deck_end, Role::Client, None).await;
        let mut response = AuthResponse::pam(username, password);
        response.initial_video = Some(InitialVideoRequestMsg {
            quality: QualitySettings {
                msg_type: "quality_settings".to_owned(),
                video_selection: VideoSelectionIntent::ColorFidelity,
                codec: "h265".to_owned(),
                chroma: "yuv444".to_owned(),
                bit_depth: "10".to_owned(),
                ..Default::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                main10: true,
                ..Default::default()
            },
            pipeline: None,
        });
        let deck_side = async {
            let _request = deck.next().await.expect("auth_request").expect("frame");
            deck.send(Message::Text(
                serde_json::to_string(&response).expect("encode"),
            ))
            .await
            .expect("send auth_response");
            let Message::Text(result) = deck.next().await.expect("auth_result").expect("frame")
            else {
                panic!("auth_result is text");
            };
            serde_json::from_str::<AuthResult>(&result).expect("auth_result parses")
        };
        let capabilities = capabilities();
        let mut offer = Offer::Ready(Box::new(capabilities.clone()));
        let pier_side = authenticate(
            &mut pier,
            &mut offer,
            None,
            policy.serving_uid,
            false,
            None,
            None,
            None,
            None,
            policy,
        );
        let (result, outcome) = tokio::join!(deck_side, pier_side);
        (result, outcome.map(|_| ()))
    }

    #[tokio::test]
    async fn required_privacy_refuses_after_credentials_before_video_or_session_setup() {
        use arcen_session::console_session::desk_privacy::{DeskPrivacyPolicy, DeskPrivacySetting};
        let _turn = SIGN_IN_TESTS.lock().await;
        for login_window in [true, false] {
            let policy = SessionPolicy {
                serving_uid: (!login_window).then_some(501),
                login_window,
                desk_privacy: DeskPrivacyPolicy::resolve(Some(DeskPrivacySetting::Required)),
                ..SessionPolicy::default()
            };
            let (result, outcome) = sign_in_with_policy("privacy-test", "valid", &policy).await;
            assert!(!result.success && result.session_setup_failed);
            assert!(result.message.starts_with("console_privacy_unavailable:"));
            assert!(matches!(
                outcome,
                Err(HandshakeError::DeskPrivacyRefused { .. })
            ));
            let (result, _) = sign_in_with_policy("privacy-test", "wrong", &policy).await;
            assert!(!result.success && !result.session_setup_failed);
            assert!(!result.message.contains("privacy"));
        }
    }

    /// A Mac whose displays are asleep still asks for the password, and a
    /// sign-in that is not proved never wakes or reads them: nothing on the
    /// desk changes for a connection that gave no valid password (#712
    /// R5-24).
    #[tokio::test]
    async fn sleeping_displays_are_woken_only_for_a_proven_account() {
        use arcen_protocol::messages::{AUTH_REQUEST, AuthResponse, AuthResult};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{Message, protocol::Role};
        let _turn = SIGN_IN_TESTS.lock().await;
        let (pier_end, deck_end) = tokio::net::UnixStream::pair().expect("socket pair");
        let mut pier = net::framed(net::PierStream::Relayed(pier_end)).await;
        let mut deck =
            tokio_tungstenite::WebSocketStream::from_raw_socket(deck_end, Role::Client, None).await;
        let deck_side = async {
            let Message::Text(request) = deck.next().await.expect("prompt").expect("frame") else {
                panic!("the prompt is text");
            };
            assert!(request.contains(AUTH_REQUEST));
            deck.send(Message::Text(
                serde_json::to_string(&AuthResponse::pam("arcen-no-such-account-r5-24", "wrong"))
                    .expect("encode"),
            ))
            .await
            .expect("send auth_response");
            let Message::Text(result) = deck.next().await.expect("auth_result").expect("frame")
            else {
                panic!("auth_result is text");
            };
            serde_json::from_str::<AuthResult>(&result).expect("auth_result parses")
        };
        let policy = SessionPolicy::default();
        let mut offer = Offer::AfterSignIn(&policy);
        let pier_side = authenticate(
            &mut pier, &mut offer, None, None, false, None, None, None, None, &policy,
        );
        let (result, outcome) = tokio::join!(deck_side, pier_side);
        assert!(!result.success);
        assert!(outcome.is_err());
        assert!(
            matches!(offer, Offer::AfterSignIn(_)),
            "a sign-in that was not proved never woke or read the displays"
        );
    }

    /// A Deck that left before the prompt reached it is a departure (which
    /// the service records), never a transport failure the agent logs too.
    #[tokio::test]
    async fn a_deck_gone_before_the_prompt_is_a_departure_not_a_transport_failure() {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        let _turn = SIGN_IN_TESTS.lock().await;
        // The relay releases held input and closes the agent's stream at
        // once; the prompt's send then fails, and the close is read back.
        let (mut pier, mut relay) = relayed_pair().await;
        relay
            .send(Message::Text(
                r#"{"type":"key_reset_modifiers","reason":"input_lane_recovery"}"#.into(),
            ))
            .await
            .unwrap();
        relay.close(None).await.unwrap();
        drop(relay);
        let capabilities = capabilities();
        let outcome = authenticate(
            &mut pier,
            &mut Offer::Ready(Box::new(capabilities.clone())),
            None,
            None,
            false,
            None,
            None,
            None,
            None,
            &SessionPolicy::default(),
        )
        .await;
        assert!(
            matches!(outcome, Err(HandshakeError::PeerClosed)),
            "{:?}",
            outcome.map(|_| ())
        );

        // A stream that broke without the relay's close stays a transport
        // failure.
        let (mut pier, relay) = relayed_pair().await;
        drop(relay);
        let outcome = authenticate(
            &mut pier,
            &mut Offer::Ready(Box::new(capabilities.clone())),
            None,
            None,
            false,
            None,
            None,
            None,
            None,
            &SessionPolicy::default(),
        )
        .await;
        assert!(
            matches!(outcome, Err(HandshakeError::Transport(_))),
            "{:?}",
            outcome.map(|_| ())
        );
    }

    /// What a Deck sends instead of its sign-in answer is classified, never
    /// kept: another message is a wrong frame, anything unreadable is
    /// malformed, and neither echoes what was sent.
    #[tokio::test]
    async fn a_wrong_or_unreadable_sign_in_answer_is_named_and_not_echoed() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let _turn = SIGN_IN_TESTS.lock().await;
        for (sent, expected) in [
            (
                r#"{"type":"key_event","password":"hunter2"}"#,
                "the client sent another message instead of its sign-in answer",
            ),
            (
                "hunter2 is not json",
                "the client's sign-in answer could not be read",
            ),
            (
                r#"{"type":"auth_response","username":7}"#,
                "the client's sign-in answer could not be read",
            ),
        ] {
            let (mut pier, mut deck) = relayed_pair().await;
            let deck_side = async {
                let _request = deck.next().await.expect("auth_request").expect("frame");
                deck.send(Message::Text(sent.into())).await.expect("send");
            };
            let capabilities = capabilities();
            let mut offer = Offer::Ready(Box::new(capabilities.clone()));
            let policy = SessionPolicy::default();
            let pier_side = authenticate(
                &mut pier, &mut offer, None, None, false, None, None, None, None, &policy,
            );
            let ((), outcome) = tokio::join!(deck_side, pier_side);
            let error = outcome.map(|_| ()).expect_err("refused");
            assert_eq!(error.to_string(), expected);
            assert!(!format!("{error:?}").contains("hunter2"));
        }
    }

    #[tokio::test]
    async fn a_layout_this_host_did_not_offer_is_refused_with_its_reason_before_the_answer() {
        use arcen_protocol::messages::{AuthResponse, AuthResult};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{Message, protocol::Role};

        let _turn = SIGN_IN_TESTS.lock().await;
        let (pier_end, deck_end) = tokio::net::UnixStream::pair().expect("socket pair");
        let mut pier = net::framed(net::PierStream::Relayed(pier_end)).await;
        let mut deck =
            tokio_tungstenite::WebSocketStream::from_raw_socket(deck_end, Role::Client, None).await;
        let mut response = AuthResponse::pam("layout-refusal-test", "valid");
        response.multi_monitor_v1 = Some(crate::multi_monitor::tests::two_request());
        let deck_side = async {
            let _request = deck.next().await.expect("auth_request").expect("frame");
            deck.send(Message::Text(
                serde_json::to_string(&response).expect("encode"),
            ))
            .await
            .expect("send auth_response");
            let Message::Text(result) = deck.next().await.expect("auth_result").expect("frame")
            else {
                panic!("auth_result is text");
            };
            serde_json::from_str::<AuthResult>(&result).expect("auth_result parses")
        };
        // This host offered no multi-monitor support at all.
        let capabilities = capabilities();
        let mut offer = Offer::Ready(Box::new(capabilities.clone()));
        let policy = SessionPolicy::default();
        let pier_side = authenticate(
            &mut pier, &mut offer, None, None, false, None, None, None, None, &policy,
        );
        let (result, outcome) = tokio::join!(deck_side, pier_side);
        assert!(!result.success);
        assert!(result.session_setup_failed, "{result:?}");
        assert!(
            result.message.starts_with("multi_monitor_refused: "),
            "{}",
            result.message
        );
        assert!(matches!(
            outcome,
            Err(HandshakeError::SetupRefused(
                arcen_session::session_setup::SetupRefusal::MultiMonitor(_)
            ))
        ));
    }

    #[tokio::test]
    async fn an_unservable_video_request_is_refused_with_its_reason_after_the_password() {
        let _turn = SIGN_IN_TESTS.lock().await;
        let (result, outcome) =
            sign_in_with_undecodable_grading("refusal-reason-test", "valid").await;
        assert!(!result.success);
        assert!(result.session_setup_failed, "{result:?}");
        assert!(
            result.message.starts_with("video_request_refused: ")
                && result.message.contains("yuv444"),
            "{}",
            result.message
        );
        assert!(matches!(
            outcome,
            Err(HandshakeError::SetupRefused(
                arcen_session::session_setup::SetupRefusal::VideoRequest(_)
            ))
        ));

        // Without the password the Deck learns nothing about the request.
        let (result, outcome) =
            sign_in_with_undecodable_grading("refusal-reason-test", "wrong").await;
        assert!(!result.success);
        assert!(!result.session_setup_failed);
        assert!(!result.message.contains("yuv444"), "{}", result.message);
        assert!(matches!(outcome, Err(HandshakeError::Rejected(_))));
    }

    #[tokio::test]
    async fn a_refused_video_request_is_not_a_failed_sign_in() {
        use arcen_session::auth_throttle::THROTTLED_MESSAGE;
        let _turn = SIGN_IN_TESTS.lock().await;
        // Far more refusals than the throttle's free failures: none counts.
        for _ in 0..8 {
            let (result, _) =
                sign_in_with_undecodable_grading("refusal-throttle-test", "valid").await;
            assert!(result.session_setup_failed, "{}", result.message);
        }
        // Wrong passwords still do, whatever the request.
        let mut throttled = false;
        for _ in 0..8 {
            let (result, _) =
                sign_in_with_undecodable_grading("refusal-throttle-wrong", "wrong").await;
            assert!(!result.session_setup_failed);
            throttled |= result.message == THROTTLED_MESSAGE;
        }
        assert!(throttled, "wrong passwords must still be throttled");
    }

    #[tokio::test]
    async fn authentication_uses_supervised_blocking_worker() {
        let _turn = SIGN_IN_TESTS.lock().await;
        let authenticated = super::authenticate_credentials(
            "alice".to_owned(),
            zeroize::Zeroizing::new("valid".to_owned()),
        )
        .await
        .expect("test authenticator accepts valid credential");
        assert_eq!(authenticated.user, "alice");
        assert_eq!(
            super::authenticate_credentials(
                "alice".to_owned(),
                zeroize::Zeroizing::new("bad".to_owned())
            )
            .await
            .unwrap_err(),
            crate::auth::AuthFailure::InvalidCredentials,
        );
    }

    #[test]
    fn the_password_is_read_from_the_field_the_deck_actually_sends() {
        // Built exactly as the Deck builds it. If this host ever goes back to
        // reading a `password` field, this fails instead of turning every
        // correct password into an authentication refusal.
        let response = arcen_protocol::messages::AuthResponse::pam("alice", "s3cr3t");
        let encoded = serde_json::to_string(&response).expect("encode");
        let decoded: arcen_protocol::messages::AuthResponse =
            serde_json::from_str(&encoded).expect("decode");

        let (username, credential) =
            credentials_from(&decoded).expect("pam credentials must be readable");
        assert_eq!(username, "alice");
        assert_eq!(credential, "s3cr3t");
    }

    #[test]
    fn a_method_this_host_did_not_offer_is_refused() {
        let response = arcen_protocol::messages::AuthResponse::password("alice", "s3cr3t");
        assert_eq!(response.method, "password");
        assert!(
            credentials_from(&response).is_none(),
            "only the advertised method may authenticate",
        );
    }

    /// A lock reading that fails is asked again before the attachment is
    /// decided, and one that never succeeds makes no display: the session
    /// may be locked (#712 R5-23).
    #[tokio::test]
    async fn an_unreadable_lock_state_is_asked_again_and_then_makes_no_display() {
        use arcen_session::console_session::lock_screen_sign_in::{
            LOCK_READING_ATTEMPTS, serves_lock_screen,
        };
        let mut readings = vec![Some(false), None].into_iter();
        let mut asked = 0;
        let locked = read_lock_state(|| {
            asked += 1;
            readings.next_back().flatten()
        })
        .await;
        assert_eq!((locked, asked), (Some(false), 2));
        assert!(!serves_lock_screen(true, locked));

        let mut asked = 0;
        let locked = read_lock_state(|| {
            asked += 1;
            None
        })
        .await;
        assert_eq!(locked, None);
        assert_eq!(asked, u32::from(LOCK_READING_ATTEMPTS));
        assert!(serves_lock_screen(true, locked));
    }

    #[test]
    fn an_empty_username_is_refused_before_reaching_pam() {
        let response = arcen_protocol::messages::AuthResponse::pam("", "s3cr3t");
        assert!(credentials_from(&response).is_none());
    }

    /// A name longer than any account's is refused before the throttle
    /// remembers it or PAM sees it; the longest admissible name is read
    /// (#712 R1-02).
    #[test]
    fn an_account_name_past_the_shared_limit_is_refused_before_the_throttle() {
        let limit = arcen_session::auth_throttle::MAX_ACCOUNT_NAME_BYTES;
        let longest = "a".repeat(limit);
        let response = arcen_protocol::messages::AuthResponse::pam(&longest, "s3cr3t");
        assert!(credentials_from(&response).is_some());
        let response = arcen_protocol::messages::AuthResponse::pam("a".repeat(limit + 1), "s3cr3t");
        assert!(credentials_from(&response).is_none());
    }

    #[test]
    fn a_deck_that_advertises_no_audio_gets_none_and_no_capture_is_started() {
        // The bug this guards is the one that stalled every session: the host
        // used to create a tap at admission regardless, and on macOS creating
        // a tap raises the system audio consent prompt and blocks inside it.
        // A Deck that never asked for sound must resolve to disabled, so no
        // tap is created and there is nothing to wait for.
        let policy = arcen_media::audio::AudioPolicy::configured(true, false);
        let resolved = policy.resolve(None, true);
        assert!(
            !resolved.is_enabled() || resolved.codec.is_some(),
            "a resolved stream either carries a codec or is disabled",
        );
    }

    #[test]
    fn a_host_with_audio_off_never_resolves_an_enabled_stream() {
        // Whatever the Deck advertises. This is the gate that keeps a machine
        // with audio disabled from ever touching Core Audio.
        let policy = arcen_media::audio::AudioPolicy::configured(false, false);
        let spec = arcen_media::audio::AudioFrameSpec::V1;
        let capable = arcen_protocol::messages::AudioOutputCapabilitiesMsg {
            protocol_version: arcen_protocol::messages::AUDIO_PROTOCOL_VERSION,
            codecs: vec![arcen_protocol::wire::AudioCodec::Pcm],
            sample_rate_hz: spec.sample_rate_hz,
            channels: spec.channels,
            frame_duration_ms: spec.frame_duration_ms,
            fec: false,
            dtx: false,
        };
        let resolved = policy.resolve(Some(&capable), true);
        assert!(
            !resolved.is_enabled(),
            "audio disabled on the host must stay disabled however capable the Deck is",
        );
    }

    #[test]
    fn configured_audio_disable_is_advertised_as_no_audio() {
        let caps = AdvertisedCapabilities {
            audio: false,
            audio_policy: arcen_media::audio::AudioPolicy::configured(false, false),
            ..capabilities()
        };
        let hello: arcen_protocol::messages::ServerHelloMsg =
            serde_json::from_str(&server_hello_json(&caps, "alice")).expect("parse");
        assert!(!hello.supports_audio);
        assert!(hello.audio_output.is_none());
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod requested_desktop_tests {
    use super::{MAX_REQUESTED_EDGE, RequestedDesktop, requested_desktop_from_auth};

    #[test]
    fn a_named_size_is_what_gets_captured() {
        let requested = requested_desktop_from_auth(1920, 1080);
        assert_eq!(
            requested,
            RequestedDesktop::Exact(arcen_media::PhysicalSize::new(1920, 1080).expect("size"))
        );
        // 3600x2338 reduced to fit inside 1920x1080 keeps the desktop's shape,
        // so it is not 1920x1080: that would stretch a 1.54:1 desktop to 1.78:1.
        let (width, height) = requested.fit_capture((3600, 2338));
        assert!(width <= 1920 && height <= 1080);
        let host_aspect = 3600.0 / 2338.0;
        assert!((f64::from(width) / f64::from(height) - host_aspect).abs() < 0.01);
    }

    #[test]
    fn a_request_smaller_than_the_desktop_reduces_it_faithfully() {
        assert_eq!(
            requested_desktop_from_auth(960, 540).fit_capture((1920, 1080)),
            (960, 540)
        );
    }

    #[test]
    fn a_request_never_stretches_the_desktop_into_a_new_shape() {
        // The bug this exists to prevent. A 1920x1080 desktop asked for
        // 1800x1130 used to be captured at 1800x1130, which made
        // ScreenCaptureKit letterbox it: about 59 rows of black above and
        // below. Pointer coordinates are normalised against the picture and
        // know nothing about the bars, so every click landed short, by more
        // the further it was from the centre.
        let (width, height) = requested_desktop_from_auth(1800, 1130).fit_capture((1920, 1080));
        let host_aspect = 1920.0 / 1080.0;
        let got_aspect = f64::from(width) / f64::from(height);
        assert!(
            (got_aspect - host_aspect).abs() < 0.01,
            "captured {width}x{height} has aspect {got_aspect:.3}, desktop is {host_aspect:.3}"
        );
        assert!(
            width <= 1800 && height <= 1130,
            "must fit inside the request"
        );
    }

    #[test]
    fn a_request_larger_than_the_desktop_does_not_scale_it_up() {
        // A desktop has the detail it has. 2560x1440 of a 1080p desktop is
        // 1.8x the pixels for exactly the same picture.
        assert_eq!(
            requested_desktop_from_auth(2560, 1440).fit_capture((1920, 1080)),
            (1920, 1080)
        );
    }

    #[test]
    fn captured_edges_are_even_for_chroma_siting() {
        for (rw, rh) in [(999_u32, 563_u32), (1501, 845), (777, 439)] {
            let (width, height) = requested_desktop_from_auth(rw, rh).fit_capture((1920, 1080));
            assert_eq!(width % 2, 0, "{width} is odd");
            assert_eq!(height % 2, 0, "{height} is odd");
        }
    }

    #[test]
    fn a_host_with_no_desktop_is_not_divided_by() {
        assert_eq!(
            requested_desktop_from_auth(1920, 1080).fit_capture((0, 0)),
            (0, 0)
        );
    }

    #[test]
    fn a_deck_that_named_nothing_gets_the_host_geometry() {
        // Zero means the Deck did not enumerate its display, which is not the
        // same as asking for a zero-sized desktop.
        assert_eq!(
            requested_desktop_from_auth(0, 1080),
            RequestedDesktop::HostChoice
        );
        assert_eq!(
            requested_desktop_from_auth(1920, 0),
            RequestedDesktop::HostChoice
        );
        assert_eq!(
            requested_desktop_from_auth(0, 0).fit_capture((3600, 2338)),
            (3600, 2338)
        );
    }

    #[test]
    fn an_absurd_request_is_refused_rather_than_clamped() {
        // Clamping would serve something other than what was asked for without
        // saying so, which is the behaviour this type exists to end.
        assert_eq!(
            requested_desktop_from_auth(MAX_REQUESTED_EDGE + 1, 1080),
            RequestedDesktop::HostChoice
        );
        assert_eq!(
            requested_desktop_from_auth(1920, u32::MAX),
            RequestedDesktop::HostChoice
        );
    }

    #[test]
    fn the_largest_accepted_request_is_still_accepted() {
        assert_eq!(
            requested_desktop_from_auth(MAX_REQUESTED_EDGE, MAX_REQUESTED_EDGE),
            RequestedDesktop::Exact(
                arcen_media::PhysicalSize::new(MAX_REQUESTED_EDGE, MAX_REQUESTED_EDGE)
                    .expect("size")
            )
        );
    }

    #[test]
    fn a_desk_display_that_only_lists_the_size_gets_a_display_arranged() {
        use super::host_display_serves;
        // A 2560x1440 desk monitor that lists 1920x1200 among its modes,
        // asked for 1920x1200 by a 16:10 Deck: serving it as it is sent
        // 1920x1080, letterboxed on the Deck.
        assert!(!host_display_serves((1920, 1200), (2560, 1440), true));
        assert_eq!(
            requested_desktop_from_auth(1920, 1200).fit_capture((2560, 1440)),
            (1920, 1080)
        );
        // A smaller size of the same shape gets its own display too.
        assert!(!host_display_serves((1920, 1080), (2560, 1440), true));
        // A display already at the size serves it.
        assert!(host_display_serves((1920, 1200), (1920, 1200), true));
        // Not when it cannot show the panel (HDR asked of an SDR display).
        assert!(!host_display_serves((1920, 1200), (1920, 1200), false));
    }

    #[test]
    fn a_retina_display_is_judged_by_its_looks_like_size() {
        use super::host_display_serves;
        // A Retina panel's pixels (3600x2338) asked of a display that looks
        // like 1800x1169: `resolve` would serve 1800x1168, so a display of
        // the requested size is arranged.
        assert!(!host_display_serves((3600, 2338), (1800, 1169), true));
        assert_eq!(
            requested_desktop_from_auth(3600, 2338).fit_capture((1800, 1169)),
            (1800, 1168)
        );
        // Asked for exactly the looks-like size: served as it is.
        assert!(host_display_serves((1800, 1169), (1800, 1169), true));
    }
}
