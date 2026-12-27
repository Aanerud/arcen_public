// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! WS handshake: build the `server_hello` the client reads first.
//!
//! The host sends `server_hello` only after capenc has emitted authoritative
//! READY metadata. In no-auth mode it remains the first WebSocket message; in
//! PAM mode it follows authentication.

use crate::cli::{AuthMode, Config};
use crate::session::lifecycle::SessionMetadata;
pub use arcen_input::pen_emulation::PenCapabilityTruth;
use arcen_media::audio::{AudioPolicy, MicrophonePolicy};
use arcen_media::video::{EncoderBackend, ResolvedMediaPlan};
use arcen_media::BitDepth;
use arcen_media::ChromaSubsampling;
#[cfg(test)]
use arcen_media::{VideoCodec, VideoConfiguration};
use arcen_protocol::messages::{
    GestureRouteMsg, GestureRoutesMsg, InputCapabilitiesMsg, InputCapabilityAvailability,
    MouseButtonsMsg, ServerColorCaps, ServerHelloMsg, TabletModeCapabilitiesMsg,
    INPUT_PROTOCOL_VERSION, SERVER_HELLO,
};

/// Every button unavailable, until the attachment's injector says which it
/// takes.
const UNPROVEN_MOUSE_BUTTONS: MouseButtonsMsg = MouseButtonsMsg {
    left: InputCapabilityAvailability::Unavailable,
    middle: InputCapabilityAvailability::Unavailable,
    right: InputCapabilityAvailability::Unavailable,
    back: InputCapabilityAvailability::Unavailable,
    forward: InputCapabilityAvailability::Unavailable,
};

/// Every gesture declined, until the attachment's injector exists.
const NO_GESTURE_ROUTES: GestureRoutesMsg = GestureRoutesMsg {
    magnify: GestureRouteMsg::Refused,
    rotate: GestureRouteMsg::Refused,
    smart_zoom: GestureRouteMsg::Refused,
    swipe: GestureRouteMsg::Refused,
};

/// What the Pier offers a Deck once the attachment's injector (uinput or the
/// Wayland session) exists, and only then: pointer, extended and PC keys,
/// precise (wheel and pixel-fallback) scroll, the five mouse buttons, and a
/// pinch as the emulated Control + wheel shortcut with the other gestures
/// declined (never native). Each statement is the injector's own decision
/// (`input::edges`), not a restatement of what a hello could say.
pub fn offer_injected_input(hello: &mut ServerHelloMsg) {
    let input = &mut hello.input_capabilities;
    input.absolute_pointer = InputCapabilityAvailability::Available;
    input.relative_pointer = InputCapabilityAvailability::Available;
    input.gestures = InputCapabilityAvailability::Available;
    input.gesture_routes = GestureRoutesMsg::shortcut_pinch_only();
    input.mouse_buttons = crate::input::edges::accepted_mouse_buttons();
    input.pixel_scroll = crate::input::edges::PIXEL_SCROLL_ROUTE;
    input.extended_keys = InputCapabilityAvailability::Available;
    // Insert, Print, Scroll Lock, Pause, Menu and F13-F24 by their evdev
    // codes (input/keymap.rs, the shared PC-key table), on Xorg and Wayland.
    input.pc_keys = arcen_input::keyboard::host_keys::advertised_pc_keys(
        arcen_protocol::messages::HostPlatform::Linux,
    );
    hello.precise_scroll_v1 = true;
}

const fn input_availability(
    availability: arcen_input::CapabilityAvailability,
) -> InputCapabilityAvailability {
    match availability {
        arcen_input::CapabilityAvailability::Available => InputCapabilityAvailability::Available,
        arcen_input::CapabilityAvailability::Unavailable => {
            InputCapabilityAvailability::Unavailable
        }
        arcen_input::CapabilityAvailability::Unknown => InputCapabilityAvailability::Unknown,
    }
}

/// Build the `server_hello` for this configuration. Advertises the host's
/// *actual* active codec/chroma so the client's badges and decoder setup match
/// the wire (the honesty directive — no ffmpeg-probe guesses).
///
/// `pen` must be the runtime-established truth from
/// [`crate::input::PierInput::pen_capabilities`] (probed before this is
/// called), never an aspirational default: unavailable when the tablet-tool
/// uinput device was not created or the Wayland session's stylus was not
/// proven, including when the input backend itself is off.
///
/// `region_input_available` must likewise come from
/// `InputController::region_input_available`; it is true only when this
/// attachment owns the shared region adapter for a committed Match My Layout
/// session.
/// What the desk shows while this Deck is attached: a joined console's
/// desk as its sign-in settled it (`privacy.desk`, the Deck's choice and
/// what the launcher could keep private); a headless Wayland desktop is on
/// no desk monitor. A dedicated X11 desktop says nothing.
fn desk_privacy_status(
    cfg: &Config,
    session: Option<&SessionMetadata>,
) -> Option<arcen_session::console_session::desk_privacy::DeskPrivacyStatus> {
    use arcen_session::console_session::desk_privacy::{DeckDeskPrivacy, DeskExposure};
    let session = session?;
    if session.console {
        Some(session.console_desk_privacy.unwrap_or_else(|| {
            cfg.desk_privacy
                .plan(DeskExposure::PhysicalDesk, DeckDeskPrivacy::Private)
                .status()
        }))
    } else if session.wayland.is_some() {
        Some(
            cfg.desk_privacy
                .plan(DeskExposure::NotShown, DeckDeskPrivacy::Private)
                .status(),
        )
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_server_hello(
    cfg: &Config,
    plan: &ResolvedMediaPlan,
    aggregate_backend: Option<arcen_media::video::AcceleratorClass>,
    session: Option<&SessionMetadata>,
    supports_display_update: bool,
    microphone_backend_available: bool,
    pen: PenCapabilityTruth,
    region_input_available: bool,
) -> ServerHelloMsg {
    // The raw bridge where the session can take it; on a joined console,
    // the host-decoded route through the session's own pen device.
    let usb_hard_offered = (crate::usb_bridge::runtime_available()
        && crate::usb_bridge::session_admission(session).is_ok())
        || crate::net::joined_pen::offered(session, pen);
    let hello = ServerHelloMsg {
        msg_type: SERVER_HELLO.to_string(),
        server_name: "Arcen Host (Rust, Linux)".to_string(),
        version: crate::VERSION.to_string(),
        os_user: session.map_or_else(String::new, |session| session.username.clone()),
        session_id: session.map_or_else(String::new, |session| session.session_id.clone()),
        session_type: session.map_or_else(String::new, |session| session.session_type.clone()),
        platform: arcen_protocol::messages::HostPlatform::Linux
            .token()
            .map(str::to_owned),
        desktop: session.map_or_else(String::new, |session| session.desktop.clone()),
        screen_width: plan.width,
        screen_height: plan.height,
        monitors: Vec::new(),
        supports_h264: plan.supports_h264(),
        supports_h265: plan.supports_h265(),
        supports_av1: plan.supports_av1(),
        supports_yuv444: plan.supports_yuv444(),
        supports_audio: cfg.audio_enabled,
        audio_output: cfg
            .audio_enabled
            .then(|| AudioPolicy::configured(true, cfg.audio_compressed).capabilities()),
        microphone_input: MicrophonePolicy {
            operator_enabled: cfg.microphone_input_enabled,
            backend_available: microphone_backend_available,
            codecs: arcen_media::audio::MicrophoneCodecAvailability {
                opus: true,
                pcm: true,
            },
        }
        .capabilities(),
        // A historical broad hint: the typed `input_capabilities.pen` and
        // its axes below are the truth, and this agrees with them.
        supports_pen: input_availability(pen.pen) == InputCapabilityAvailability::Available,
        // SEC-raw-hid. Quarantined: true only when this host binary was built
        // with the default-off `experimental-raw-hid` Cargo feature AND an
        // operator explicitly opted in at runtime (see
        // `crate::input::experimental_raw_hid_runtime_enabled`). Old/default
        // hosts always advertise false, and a false-advertising host must
        // never admit raw HID frames regardless of what a client sends.
        // Like Hard USB, a uhid device would reach the physical seat, never a
        // seatless (Wayland) session.
        experimental_raw_hid: crate::input::experimental_raw_hid_runtime_enabled()
            && crate::usb_bridge::session_admission(session).is_ok()
            && session.is_none_or(|session| session.native_seat.is_none()),
        // A seatless (Wayland) session never offers Hard USB: the bridged
        // device would reach the machine's physical seat, not this session.
        usb_hard_v1: usb_hard_offered,
        // True only when this session actually holds a display guard, so the
        // client never sends display_update to a session that cannot resize.
        supports_display_update,
        requires_auth: cfg.auth_mode == AuthMode::Pam,
        encoder_backend: served_encoder_backend_label(plan, aggregate_backend),
        // Declared by the backend rather than guessed by the client from the
        // token above, so a future hardware vendor is not shown as a fallback.
        encoder_class: aggregate_backend
            .map_or("unknown", arcen_media::video::AcceleratorClass::token)
            .to_string(),
        available_encoders: Default::default(),
        // Active codec so UDP-delivered frames (no in-band codec) would still
        // decode; also drives the client's codec badge.
        codec: plan.codec_token().to_string(),
        active_pipeline: Some(arcen_media::video::served_pipeline(
            cfg.requested_pipeline,
            plan.video,
            plan.fps,
            cfg.requested_motion_priority(),
            arcen_media::video::ServedPipelineContext {
                backend: aggregate_backend,
                exact_or_admin_override: cfg.codec_pinned
                    || cfg.variant_pinned
                    || cfg.requested_pipeline.is_none(),
            },
        )),
        stream_rate: Some(cfg.served_frame_rate(plan.fps).wire()),
        color_caps: ServerColorCaps {
            // Backend capability -- what this resolved backend *could*
            // serve -- not what is currently active; `active_*` below
            // carries the currently active truth. Previously hardcoded
            // `false`/`false` for every host, which made these decorative;
            // they now read the same probed capability sets `supports_h264`
            // &c. above already use, so they cannot drift from them.
            main10: plan.supports_main10(),
            main12: plan.bit_depths.contains(BitDepth::Twelve),
            chroma_422: plan.chroma.contains(ChromaSubsampling::Yuv422),
            chroma_444: plan.supports_yuv444(),
            full_range: plan.supports_full_range(),
            // Identity-matrix encode capability is a static per-backend
            // contract fact, not something the per-GPU probe narrows (see
            // `EncoderBackend::contract`'s doc: whether the *result* survives
            // a client decoder is a separate, measured probe-matrix
            // question).
            identity_matrix: plan.backend.contract().identity_matrix,
            active_bit_depth: plan.bit_depth_token().to_string(),
            active_range: plan.range_token().to_string(),
            active_matrix: plan.matrix_token().to_string(),
            active_primaries: plan.primaries_token().to_string(),
            active_transfer: plan.transfer_token().to_string(),
            advertised_pix_fmt: if plan.video.chroma == ChromaSubsampling::Yuv444 {
                "yuv444p".to_string()
            } else {
                "yuv420p".to_string()
            },
            negotiated_state: if plan.video.chroma == ChromaSubsampling::Yuv444 {
                "active".to_string()
            } else {
                "not_requested".to_string()
            },
        },
        input_protocol_version: INPUT_PROTOCOL_VERSION,
        input_capabilities: InputCapabilitiesMsg {
            absolute_pointer: InputCapabilityAvailability::Unavailable,
            relative_pointer: InputCapabilityAvailability::Unavailable,
            host_cursor: if plan.backend == EncoderBackend::NativeNvenc {
                InputCapabilityAvailability::Available
            } else {
                InputCapabilityAvailability::Unavailable
            },
            region_input: if region_input_available {
                InputCapabilityAvailability::Available
            } else {
                InputCapabilityAvailability::Unavailable
            },
            // No input is offered until the attachment's injector exists:
            // `offer_injected_input` states it, so a Pier without a
            // controller (input disabled) promises nothing here.
            gestures: InputCapabilityAvailability::Unavailable,
            gesture_routes: NO_GESTURE_ROUTES,
            mouse_buttons: UNPROVEN_MOUSE_BUTTONS,
            pixel_scroll: GestureRouteMsg::Refused,
            // Runtime-established truth only, axis by axis. On Xorg every
            // axis but rotation lives on the one tablet-tool uinput device
            // created before this hello (no target has proven the
            // kernel/libinput stack recognizes a rotation axis); in a
            // Wayland session the axes are what the compositor's EIS stylus
            // offered and the session bound.
            pen: input_availability(pen.pen),
            pen_pressure: input_availability(pen.pressure),
            pen_tilt: input_availability(pen.tilt),
            pen_rotation: input_availability(pen.rotation),
            pen_eraser: input_availability(pen.eraser),
            pen_proximity: input_availability(pen.proximity),
            pen_barrel_buttons: input_availability(pen.barrel_buttons),
            // Bit 0 right click (`BTN_STYLUS2`), bit 1 middle (`input/pen.rs`).
            pen_button_actions: input_availability(pen.barrel_buttons),
            // Committed text reaches only a Wayland session that proves it
            // can type (the attachment sets it from its injector); an Xorg
            // session's uinput keyboard types key positions only.
            text_commit: InputCapabilityAvailability::Unavailable,
            text_commit_unicode: InputCapabilityAvailability::Unavailable,
            // AltGr is KEY_RIGHTALT and the ISO key KEY_102ND (input/keymap.rs);
            // offered with the injector (`offer_injected_input`).
            extended_keys: InputCapabilityAvailability::Unavailable,
            meta_pointer_mask: InputCapabilityAvailability::Unavailable,
            // The PC keys likewise (`offer_injected_input`); unknown makes
            // no promise.
            pc_keys: arcen_protocol::messages::PcKeysMsg::default(),
            // Set from the injector by the attachment: an Xorg session whose
            // Caps Lock key types Caps_Lock (input/mod.rs
            // `lock_states_capability`).
            lock_states: InputCapabilityAvailability::Unavailable,
        },
        tablet_mode_capabilities: TabletModeCapabilitiesMsg {
            local_termination: input_availability(pen.pen),
            usb_tablet_bridge: if usb_hard_offered {
                InputCapabilityAvailability::Available
            } else {
                InputCapabilityAvailability::Unavailable
            },
            disabled_mouse_compat: InputCapabilityAvailability::Available,
        },
        clipboard: Some(crate::clipboard::advertised_policy(cfg, session)),
        device_capabilities: Default::default(),
        negotiated_transport: None, // set from the active socket before transmission
        lossless_refine: None,
        canvas: None,
        // This host emits REL_WHEEL_HI_RES/REL_HWHEEL_HI_RES (120 units per
        // detent) plus compatible legacy detents, and Mutter's continuous
        // scroll, once an injector exists (`offer_injected_input`). A Deck may
        // send wheel travel (120ths of a notch) as it is.
        // `pixel_scroll` separately states the pixel route (the wheel
        // fallback, `input::edges::PIXEL_SCROLL_ROUTE`): no exact content
        // pixels, and the application's scroll distance stays the OS wheel
        // policy's.
        precise_scroll_v1: false,
        login_window: false,
        desk_privacy: desk_privacy_status(cfg, session).map(|status| status.token().to_owned()),
        clock: arcen_telemetry::clock::process_status().map(|status| {
            arcen_protocol::clock::ClockClaimMsg::ntp(
                status.server,
                status.synced,
                status.offset_ms,
            )
        }),
    }
    .with_build_identity(crate::build_identity())
    // Device forwarding (ADR 0030): on by default, for any session with a
    // user, and any number of devices up to the safety bound, each with its
    // own lifecycle.
    .with_usb_hid_forward(crate::usb_bridge::forwarded::offered(session))
    .with_usb_hard_devices(crate::usb_bridge::forwarded::max_devices())
    // The bridge gives an OUT transfer back to the kernel with the count in
    // the Deck's completion (#718 R1-05).
    .with_usb_out_written_v1();
    gate_usb_passthrough(hello, crate::usb_bridge::usb_passthrough())
}

/// An administrator who disabled USB passthrough (`usb.passthrough`) is
/// offered neither Native tablet nor device forwarding, whatever the host
/// could provide, and the Deck is given the one shared reason for both.
fn gate_usb_passthrough(
    hello: ServerHelloMsg,
    policy: arcen_session::pier_config::UsbPassthroughPolicy,
) -> ServerHelloMsg {
    let Some(reason) = policy.disabled_reason() else {
        return hello;
    };
    let mut hello = hello
        .with_usb_hid_forward(false)
        .with_usb_passthrough_disabled(reason);
    hello.usb_hard_v1 = false;
    hello.tablet_mode_capabilities.usb_tablet_bridge = InputCapabilityAvailability::Unavailable;
    hello
}

fn served_encoder_backend_label(
    primary: &ResolvedMediaPlan,
    aggregate: Option<arcen_media::video::AcceleratorClass>,
) -> String {
    if aggregate == Some(primary.backend.accelerator_class()) {
        primary.backend.ready_token().to_string()
    } else {
        aggregate
            .map_or("unknown", arcen_media::video::AcceleratorClass::token)
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn native_plan(codec: VideoCodec, yuv444: bool) -> ResolvedMediaPlan {
        ResolvedMediaPlan {
            backend: EncoderBackend::NativeNvenc,
            video: VideoConfiguration {
                codec,
                chroma: if yuv444 {
                    ChromaSubsampling::Yuv444
                } else {
                    ChromaSubsampling::Yuv420
                },
                bit_depth: BitDepth::Eight,
                range: arcen_media::ColorRange::Limited,
                matrix: arcen_media::ColorMatrix::Bt709,
                primaries: arcen_media::ColorPrimaries::Bt709,
                transfer: arcen_media::TransferCharacteristics::Bt709,
            },
            width: 1920,
            height: 1080,
            fps: 60,
            codecs: EncoderBackend::NativeNvenc.contract().codecs,
            chroma: EncoderBackend::NativeNvenc.contract().chroma,
            bit_depths: EncoderBackend::NativeNvenc.contract().bit_depths,
            ranges: EncoderBackend::NativeNvenc.contract().ranges,
            cursor_mode: arcen_protocol::messages::CursorMode::Local,
            cursor_in_video: false,
        }
    }

    #[test]
    fn hello_reports_active_codec_and_chroma() {
        let cfg = Config {
            codec: "h265".to_string(),
            chroma: "yuv444".to_string(),
            ..Config::default()
        };
        let plan = native_plan(VideoCodec::H265, true);
        let hello = build_server_hello(
            &cfg,
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            false,
        );
        assert_eq!(hello.msg_type, SERVER_HELLO);
        assert_eq!(hello.codec, "h265");
        assert!(hello.color_caps.chroma_444, "444 must be advertised active");
        // SEC-001: the default is now PAM, so the hello must advertise that the
        // host requires authentication.
        assert!(
            hello.requires_auth,
            "default mode is PAM and must require auth"
        );
        assert_eq!(hello.input_protocol_version, INPUT_PROTOCOL_VERSION);
        assert_eq!(
            hello.input_capabilities.relative_pointer,
            InputCapabilityAvailability::Unavailable,
            "no injector, no pointer offer"
        );
        assert_eq!(
            hello.input_capabilities.host_cursor,
            InputCapabilityAvailability::Available
        );
        assert_eq!(
            hello.input_capabilities.region_input,
            InputCapabilityAvailability::Unavailable
        );
        // No pen backend was probed for this hello (`pen_available = false`);
        // every pen field must stay honestly `Unavailable`, never a default
        // `Unknown` that could look like a peer that never checked, nor an
        // aspirational `Available`.
        assert_eq!(
            hello.input_capabilities.pen,
            InputCapabilityAvailability::Unavailable
        );
        assert_eq!(
            hello.input_capabilities.pen_rotation,
            InputCapabilityAvailability::Unavailable
        );
        assert!(
            !hello.supports_pen,
            "the coarse hint agrees with the typed pen"
        );
    }

    #[test]
    fn hello_states_each_gesture_route_and_proves_no_button_before_the_injector_is_known() {
        let plan = native_plan(VideoCodec::H264, false);
        let hello = build_server_hello(
            &Config::default(),
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            false,
        );
        let input = hello.input_capabilities;
        // No injector yet: nothing is offered, and nothing is a promise.
        assert_eq!(input.gestures, InputCapabilityAvailability::Unavailable);
        for route in [
            input.gesture_routes.magnify,
            input.gesture_routes.rotate,
            input.gesture_routes.smart_zoom,
            input.gesture_routes.swipe,
        ] {
            assert_eq!(route, GestureRouteMsg::Refused);
        }
        assert!((1..=5).all(|button| !input.mouse_buttons.accepts(button)));
        assert_eq!(
            input.pixel_scroll,
            GestureRouteMsg::Refused,
            "no pixel route before an injector is known"
        );
        for unavailable in [
            input.absolute_pointer,
            input.relative_pointer,
            input.extended_keys,
        ] {
            assert_eq!(unavailable, InputCapabilityAvailability::Unavailable);
        }
        assert!(input.pc_keys.is_unknown());
        assert!(!hello.precise_scroll_v1);
    }

    #[test]
    fn an_injector_brings_the_offer_a_pinch_shortcut_five_buttons_and_the_pixel_fallback() {
        let plan = native_plan(VideoCodec::H264, false);
        let mut hello = build_server_hello(
            &Config::default(),
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            false,
        );
        offer_injected_input(&mut hello);
        let input = hello.input_capabilities;
        // A pinch is the Control + wheel shortcut: emulated, never native.
        assert_eq!(input.gestures, InputCapabilityAvailability::Available);
        assert_eq!(input.gesture_routes.magnify, GestureRouteMsg::Emulated);
        for refused in [
            input.gesture_routes.rotate,
            input.gesture_routes.smart_zoom,
            input.gesture_routes.swipe,
        ] {
            assert_eq!(refused, GestureRouteMsg::Refused);
        }
        assert!((1..=5).all(|button| input.mouse_buttons.accepts(button)));
        assert!(!input.mouse_buttons.accepts(6));
        assert_eq!(input.pixel_scroll, GestureRouteMsg::Emulated);
        assert!(hello.precise_scroll_v1);
        for available in [
            input.absolute_pointer,
            input.relative_pointer,
            input.extended_keys,
        ] {
            assert_eq!(available, InputCapabilityAvailability::Available);
        }
        assert!(!input.pc_keys.is_unknown());
    }

    #[test]
    fn a_pier_with_usb_passthrough_disabled_offers_neither_native_tablet_nor_devices() {
        use arcen_session::pier_config::{
            UsbPassthroughPolicy, UsbPassthroughSource, USB_PASSTHROUGH_DISABLED_REASON,
        };
        let plan = native_plan(VideoCodec::H264, false);
        let mut capable = build_server_hello(
            &Config::default(),
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            false,
        )
        .with_usb_hid_forward(true);
        capable.usb_hard_v1 = true;
        capable.tablet_mode_capabilities.usb_tablet_bridge = InputCapabilityAvailability::Available;

        let enabled = gate_usb_passthrough(capable.clone(), UsbPassthroughPolicy::default());
        assert_eq!(enabled, capable);
        assert_eq!(enabled.usb_passthrough_disabled(), None);

        let disabled = gate_usb_passthrough(
            capable,
            UsbPassthroughPolicy {
                enabled: false,
                source: UsbPassthroughSource::Config,
            },
        );
        assert!(!disabled.usb_hard_v1);
        assert_eq!(
            disabled.tablet_mode_capabilities.usb_tablet_bridge,
            InputCapabilityAvailability::Unavailable
        );
        assert_eq!(
            disabled.usb_hid_forward(),
            arcen_protocol::messages::UsbHidForward::Off
        );
        assert_eq!(
            disabled.usb_passthrough_disabled(),
            Some(USB_PASSTHROUGH_DISABLED_REASON)
        );
    }

    #[test]
    fn hello_authorizes_region_input_only_when_the_runtime_adapter_exists() {
        let cfg = Config::default();
        let plan = native_plan(VideoCodec::H264, false);

        let unavailable = build_server_hello(
            &cfg,
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            false,
        );
        assert_eq!(
            unavailable.input_capabilities.region_input,
            InputCapabilityAvailability::Unavailable
        );

        let available = build_server_hello(
            &cfg,
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            true,
        );
        assert_eq!(available.input_protocol_version, INPUT_PROTOCOL_VERSION);
        assert_eq!(
            available.input_capabilities.region_input,
            InputCapabilityAvailability::Available
        );
        let json = serde_json::to_value(available).expect("ServerHello must serialize");
        assert_eq!(json["input_protocol_version"], INPUT_PROTOCOL_VERSION);
        assert_eq!(json["input_capabilities"]["region_input"], "available");
    }

    #[test]
    fn hello_advertises_pen_truth_only_when_the_tablet_backend_was_established() {
        let cfg = Config::default();
        let plan = native_plan(VideoCodec::H264, false);

        let unavailable = build_server_hello(
            &cfg,
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            false,
        );
        for availability in [
            unavailable.input_capabilities.pen,
            unavailable.input_capabilities.pen_pressure,
            unavailable.input_capabilities.pen_tilt,
            unavailable.input_capabilities.pen_eraser,
            unavailable.input_capabilities.pen_proximity,
        ] {
            assert_eq!(availability, InputCapabilityAvailability::Unavailable);
        }

        let available = build_server_hello(
            &cfg,
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::LINUX_UINPUT_TABLET,
            false,
        );
        for availability in [
            available.input_capabilities.pen,
            available.input_capabilities.pen_pressure,
            available.input_capabilities.pen_tilt,
            available.input_capabilities.pen_eraser,
            available.input_capabilities.pen_proximity,
        ] {
            assert_eq!(availability, InputCapabilityAvailability::Available);
        }
    }

    /// Rotation must never be advertised even when the tablet device was
    /// created and every other pen capability is `Available`: this backend
    /// has not proven a kernel/libinput axis is recognized as tablet
    /// rotation on any target, and the honest `Unavailable` default is
    /// preferable to an unproven claim.
    #[test]
    fn hello_never_advertises_pen_rotation_regardless_of_tablet_availability() {
        let cfg = Config::default();
        let plan = native_plan(VideoCodec::H264, false);
        for pen_available in [false, true] {
            let hello = build_server_hello(
                &cfg,
                &plan,
                Some(plan.backend.accelerator_class()),
                None,
                false,
                false,
                PenCapabilityTruth::linux_uinput(pen_available),
                false,
            );
            assert_eq!(
                hello.input_capabilities.pen_rotation,
                InputCapabilityAvailability::Unavailable
            );
        }
    }

    #[test]
    fn hello_advertises_an_emulated_stylus_axis_by_axis() {
        let cfg = Config::default();
        let plan = native_plan(VideoCodec::H264, false);
        let hello = build_server_hello(
            &cfg,
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::emulated_stylus(arcen_input::pen_emulation::StylusBinding {
                pressure: true,
                tilt: true,
                rotation: true,
                erase: false,
                barrel_buttons: 0,
            }),
            false,
        );
        let input = hello.input_capabilities;
        assert!(
            hello.supports_pen,
            "the coarse hint agrees with the typed pen"
        );
        assert_eq!(input.pen, InputCapabilityAvailability::Available);
        assert_eq!(input.pen_rotation, InputCapabilityAvailability::Available);
        assert_eq!(input.pen_eraser, InputCapabilityAvailability::Unavailable);
        assert_eq!(
            input.pen_barrel_buttons,
            InputCapabilityAvailability::Unavailable
        );
        assert_eq!(
            hello.tablet_mode_capabilities.local_termination,
            InputCapabilityAvailability::Available
        );
    }

    #[test]
    fn hello_advertises_only_the_configured_audio_codec() {
        let plan = native_plan(VideoCodec::H265, true);
        for (compressed, expected) in [
            (false, arcen_protocol::AudioCodec::Pcm),
            (true, arcen_protocol::AudioCodec::Opus),
        ] {
            let cfg = Config {
                audio_enabled: true,
                audio_compressed: compressed,
                ..Config::default()
            };
            assert_eq!(
                build_server_hello(
                    &cfg,
                    &plan,
                    Some(plan.backend.accelerator_class()),
                    None,
                    false,
                    false,
                    PenCapabilityTruth::UNAVAILABLE,
                    false
                )
                .audio_output
                .unwrap()
                .codecs,
                vec![expected]
            );
        }
    }

    #[test]
    fn resolved_plan_overrides_requested_config_truthfully() {
        let cfg = Config {
            codec: "h265".to_string(),
            chroma: "yuv444".to_string(),
            ..Config::default()
        };
        let plan = ResolvedMediaPlan {
            backend: EncoderBackend::OpenH264,
            video: VideoConfiguration {
                codec: VideoCodec::H264,
                chroma: ChromaSubsampling::Yuv420,
                bit_depth: BitDepth::Eight,
                range: arcen_media::ColorRange::Limited,
                matrix: arcen_media::ColorMatrix::Bt709,
                primaries: arcen_media::ColorPrimaries::Bt709,
                transfer: arcen_media::TransferCharacteristics::Bt709,
            },
            width: 1920,
            height: 1080,
            fps: 30,
            codecs: arcen_media::CodecSet::from_slice(&[arcen_media::VideoCodec::H264]),
            chroma: arcen_media::ChromaSet::from_slice(&[arcen_media::ChromaSubsampling::Yuv420]),
            bit_depths: EncoderBackend::OpenH264.contract().bit_depths,
            ranges: EncoderBackend::OpenH264.contract().ranges,
            cursor_mode: arcen_protocol::messages::CursorMode::Local,
            cursor_in_video: false,
        };
        let hello = build_server_hello(
            &cfg,
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            false,
        );
        assert_eq!(hello.encoder_backend, "openh264-sw-h264");
        assert_eq!(hello.codec, "h264");
        assert!(!hello.color_caps.chroma_444);
        assert!(!hello.supports_h265);
        assert!(!hello.supports_yuv444);
    }

    /// `ServerColorCaps` used to hardcode `main10`/`main12`/`chroma_422`/
    /// `full_range`/`identity_matrix` to `false` on every host, which made
    /// them decorative. They now read the resolved backend's real
    /// capability, and the `active_*` fields separately report what the
    /// plan is actually serving right now -- distinct concepts that must
    /// not be conflated (see `ServerColorCaps`'s own doc).
    #[test]
    fn color_caps_report_real_backend_capability_not_hardcoded_false() {
        let cfg = Config::default();
        let plan = native_plan(VideoCodec::H265, true);
        let hello = build_server_hello(
            &cfg,
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            false,
        );
        // NativeNvenc's contract offers ten-bit, 4:4:4, an identity matrix,
        // and full range -- all real capability, not whatever `native_plan`'s
        // active axes happen to be set to.
        assert!(hello.color_caps.main10);
        assert!(hello.color_caps.chroma_444);
        assert!(hello.color_caps.full_range);
        assert!(hello.color_caps.identity_matrix);
        // NVENC has no twelve-bit mode at all.
        assert!(!hello.color_caps.main12);
        // 4:2:2 is absent, and this is the assertion that proves the contract
        // fix reaches the client. Blackwell silicon encodes 4:2:2, but the
        // vendored NVENCAPI 12.1 bindings have no surface format to name it
        // with, so this build cannot. Until this test was written the other
        // way round, every ServerHello told every client 4:2:2 was available
        // and the encoder then refused it at init.
        // See docs/architecture/nvenc-sdk13-blackwell.md.
        assert!(!hello.color_caps.chroma_422);
        // `native_plan(H265, true)`'s active axes are 8-bit/limited/BT.709.
        assert_eq!(hello.color_caps.active_bit_depth, "8");
        assert_eq!(hello.color_caps.active_range, "limited");
        assert_eq!(hello.color_caps.active_matrix, "bt709");
        assert_eq!(hello.color_caps.active_primaries, "bt709");
        assert_eq!(hello.color_caps.active_transfer, "bt709");
    }

    #[test]
    fn hello_serializes_with_type_field() {
        let cfg = Config::default();
        let plan = native_plan(VideoCodec::H264, false);
        let json = serde_json::to_value(build_server_hello(
            &cfg,
            &plan,
            Some(plan.backend.accelerator_class()),
            None,
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            false,
        ))
        .unwrap();
        assert_eq!(json["type"], "server_hello");
        assert_eq!(json["codec"], "h264");
    }

    #[test]
    fn hello_advertises_display_update_only_when_display_is_held() {
        let cfg = Config::default();
        let plan = native_plan(VideoCodec::H264, false);
        assert!(
            !build_server_hello(
                &cfg,
                &plan,
                Some(plan.backend.accelerator_class()),
                None,
                false,
                false,
                PenCapabilityTruth::UNAVAILABLE,
                false
            )
            .supports_display_update
        );
        assert!(
            build_server_hello(
                &cfg,
                &plan,
                Some(plan.backend.accelerator_class()),
                None,
                true,
                false,
                PenCapabilityTruth::UNAVAILABLE,
                false
            )
            .supports_display_update
        );
    }

    #[test]
    fn pam_hello_reports_authentication_requirement() {
        let cfg = Config {
            auth_mode: AuthMode::Pam,
            ..Config::default()
        };
        let plan = native_plan(VideoCodec::H264, false);
        assert!(
            build_server_hello(
                &cfg,
                &plan,
                Some(plan.backend.accelerator_class()),
                None,
                false,
                false,
                PenCapabilityTruth::UNAVAILABLE,
                false
            )
            .requires_auth
        );
    }

    #[test]
    fn hello_reports_authenticated_os_session_without_claiming_isolation() {
        let metadata = SessionMetadata {
            username: "artist".into(),
            uid: 1001,
            session_id: "c7".into(),
            session_type: "x11".into(),
            desktop: "gnome-classic".into(),
            display: ":0".into(),
            agent_pid: 42,
            generation: 1,
            reconnected: false,
            timezone: None,
            multi_monitor_plan: None,
            multi_monitor_carrier: None,
            audio: None,
            wayland: None,
            requested_outputs: None,
            x11_desktop_depth: None,
            native_seat: None,
            console: false,
            console_guest: false,
            console_layout_kept: None,
            console_shown_outputs: None,
            console_desk_privacy: None,
        };
        let plan = native_plan(VideoCodec::H264, false);
        let hello = build_server_hello(
            &Config::default(),
            &plan,
            Some(plan.backend.accelerator_class()),
            Some(&metadata),
            false,
            false,
            PenCapabilityTruth::UNAVAILABLE,
            false,
        );
        assert_eq!(hello.os_user, "artist");
        assert_eq!(hello.session_id, "c7");
        assert_eq!(hello.session_type, "x11");
        assert_eq!(hello.desktop, "gnome-classic");
        assert!(!hello.device_capabilities.contains_key("session"));
        // A dedicated desktop says nothing about the desk.
        assert_eq!(hello.desk_privacy, None);

        let console = SessionMetadata {
            console: true,
            ..metadata.clone()
        };
        let hello_for = |cfg: &Config, metadata: &SessionMetadata| {
            build_server_hello(
                cfg,
                &plan,
                Some(plan.backend.accelerator_class()),
                Some(metadata),
                false,
                false,
                PenCapabilityTruth::UNAVAILABLE,
                false,
            )
            .desk_privacy
        };
        assert_eq!(
            hello_for(&Config::default(), &console).as_deref(),
            Some("blanked")
        );
        let off = Config {
            desk_privacy: arcen_session::console_session::desk_privacy::DeskPrivacyPolicy::resolve(
                Some(arcen_session::console_session::desk_privacy::DeskPrivacySetting::Off),
            ),
            ..Config::default()
        };
        assert_eq!(hello_for(&off, &console).as_deref(), Some("off"));
        // What the sign-in settled is what the Deck is told: a desk whose
        // screens could not all be blanked, or one the Deck asked to see.
        for status in [
            arcen_session::console_session::desk_privacy::DeskPrivacyStatus::ScreensVisible,
            arcen_session::console_session::desk_privacy::DeskPrivacyStatus::Visible,
        ] {
            let settled = SessionMetadata {
                console_desk_privacy: Some(status),
                ..console.clone()
            };
            assert_eq!(
                hello_for(&Config::default(), &settled).as_deref(),
                Some(status.token())
            );
        }
    }
}
