// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A session's input, from a Deck's portable input events to the wire.
//!
//! Platform adapters read their window system through the shared policies
//! in `arcen-input` and emit [`arcen_input::deck_events::DeckInputEvent`]s;
//! [`region_runtime`] owns the region-authoritative pointer state and wire
//! encoding (shared by every Deck); [`pointer_drag`] follows a held-button
//! drag across Match My Layout's windows; [`viewport_pointer`] turns each
//! pointer event of a further window into a sample of its own;
//! [`pen_path`] is the one pen path of every Deck, from a pen event to the
//! wire (ED-0001).

pub mod overlay_pointer;
pub mod pen_path;
pub mod pointer_drag;
pub mod region_runtime;
#[cfg(feature = "runtime")]
mod session_input;
pub mod viewport_pointer;
pub mod window_scroll;

#[cfg(feature = "runtime")]
pub use session_input::{PasteDelivery, RELATIVE_UNAVAILABLE, SessionInput};

/// What the host does with a pen's barrel buttons, from its hello, with
/// this Deck's pen-button settings. A host that takes no typed pen gets
/// the pen's clicks as mouse buttons ([`pen_path`]'s pointer fallback),
/// which mean what they say.
#[must_use]
pub fn pen_button_map(
    hello: &arcen_protocol::messages::ServerHelloMsg,
    settings: arcen_input::pen_buttons::PenButtonSettings,
) -> arcen_input::pen_buttons::PenButtonMap {
    let host = if crate::settings::host_takes_typed_pen(hello) {
        arcen_input::pen_buttons::HostPenButtons::for_host(
            hello.host_platform(),
            hello.input_capabilities,
        )
    } else {
        arcen_input::pen_buttons::HostPenButtons::Actions
    };
    arcen_input::pen_buttons::PenButtonMap { settings, host }
}

/// What a session's input needs to know of its host, from its hello.
#[must_use]
pub fn host_input_facts(
    hello: &arcen_protocol::messages::ServerHelloMsg,
) -> arcen_input::deck_events::HostInputFacts {
    use arcen_protocol::messages::{supports_extended_keys_v1, supports_lock_states_v1};
    let capabilities = hello.input_capabilities;
    let text = host_text_truth(capabilities);
    arcen_input::deck_events::HostInputFacts {
        platform: hello.host_platform(),
        extended_keys: supports_extended_keys_v1(capabilities),
        precise_scroll: hello.precise_scroll_v1,
        text_commit: text.text_commit,
        unicode_text: text.unicode,
        lock_states: supports_lock_states_v1(capabilities),
    }
}

/// One source of truth for a host's committed-text route: Unicode cannot be
/// offered unless the host also accepts committed text.
#[must_use]
pub fn host_text_truth(
    capabilities: arcen_protocol::messages::InputCapabilitiesMsg,
) -> arcen_input::text::HostTextTruth {
    use arcen_protocol::messages::{InputCapabilityAvailability, supports_text_commit_v1};
    let text_commit = supports_text_commit_v1(capabilities);
    arcen_input::text::HostTextTruth {
        text_commit,
        unicode: text_commit
            && capabilities.text_commit_unicode == InputCapabilityAvailability::Available,
    }
}

/// The host's independently proved input routes. `precise_scroll_v1` alone
/// never authorizes or describes a Pixel sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostInputRoutes {
    pub pixel_scroll: arcen_protocol::messages::GestureRouteMsg,
    pub gestures: arcen_protocol::messages::GestureRoutesMsg,
    pub mouse_buttons: arcen_protocol::messages::MouseButtonsMsg,
}

#[must_use]
pub fn host_input_routes(hello: &arcen_protocol::messages::ServerHelloMsg) -> HostInputRoutes {
    let capabilities = hello.input_capabilities;
    HostInputRoutes {
        pixel_scroll: if hello.precise_scroll_v1 {
            capabilities.pixel_scroll
        } else {
            arcen_protocol::messages::GestureRouteMsg::Refused
        },
        gestures: match capabilities.gestures {
            arcen_protocol::messages::InputCapabilityAvailability::Available => {
                capabilities.gesture_routes
            }
            coarse => {
                let route = if coarse
                    == arcen_protocol::messages::InputCapabilityAvailability::Unavailable
                {
                    arcen_protocol::messages::GestureRouteMsg::Refused
                } else {
                    arcen_protocol::messages::GestureRouteMsg::Unknown
                };
                arcen_protocol::messages::GestureRoutesMsg {
                    magnify: route,
                    rotate: route,
                    smart_zoom: route,
                    swipe: route,
                }
            }
        },
        mouse_buttons: capabilities.mouse_buttons,
    }
}

/// Shared input-help wording from the host's actual Pixel route, not a
/// synonym for the broad precise-wheel flag.
#[must_use]
pub const fn pixel_scroll_route_note(
    route: arcen_protocol::messages::GestureRouteMsg,
) -> &'static str {
    use arcen_protocol::messages::GestureRouteMsg;
    match route {
        GestureRouteMsg::Native => "Trackpad scroll uses native content pixels.",
        GestureRouteMsg::Emulated => {
            "Trackpad scroll uses the remote computer's wheel; distance follows its wheel settings."
        }
        GestureRouteMsg::Refused => "This host does not accept trackpad pixel scrolling.",
        GestureRouteMsg::Unknown => "This host has not proved how it handles trackpad scrolling.",
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;
    use arcen_protocol::messages::{
        GestureRouteMsg, GestureRoutesMsg, InputCapabilityAvailability, SERVER_HELLO,
        ServerHelloMsg,
    };

    #[test]
    fn precise_wheel_alone_never_claims_native_pixel_scrolling() {
        let mut hello: ServerHelloMsg =
            serde_json::from_value(serde_json::json!({"type": SERVER_HELLO})).unwrap();
        hello.precise_scroll_v1 = true;
        assert_eq!(
            host_input_routes(&hello).pixel_scroll,
            GestureRouteMsg::Unknown
        );
        assert!(
            pixel_scroll_route_note(host_input_routes(&hello).pixel_scroll).contains("not proved")
        );
        hello.input_capabilities.pixel_scroll = GestureRouteMsg::Native;
        hello.input_capabilities.mouse_buttons.back = InputCapabilityAvailability::Available;
        assert_eq!(
            host_input_routes(&hello).pixel_scroll,
            GestureRouteMsg::Native
        );
        assert!(host_input_routes(&hello).mouse_buttons.accepts(4));
        hello.precise_scroll_v1 = false;
        assert_eq!(
            host_input_routes(&hello).pixel_scroll,
            GestureRouteMsg::Refused
        );
    }

    #[test]
    fn unavailable_coarse_gesture_offer_overrides_native_route_claims() {
        let mut hello: ServerHelloMsg =
            serde_json::from_value(serde_json::json!({"type": SERVER_HELLO})).unwrap();
        hello.input_capabilities.gesture_routes = GestureRoutesMsg {
            magnify: GestureRouteMsg::Native,
            rotate: GestureRouteMsg::Emulated,
            smart_zoom: GestureRouteMsg::Native,
            swipe: GestureRouteMsg::Native,
        };
        for (coarse, expected) in [
            (
                InputCapabilityAvailability::Unknown,
                GestureRouteMsg::Unknown,
            ),
            (
                InputCapabilityAvailability::Unavailable,
                GestureRouteMsg::Refused,
            ),
        ] {
            hello.input_capabilities.gestures = coarse;
            let routes = host_input_routes(&hello).gestures;
            assert_eq!(routes.magnify, expected);
            assert_eq!(routes.rotate, expected);
            assert_eq!(routes.smart_zoom, expected);
            assert_eq!(routes.swipe, expected);
        }
        hello.input_capabilities.gestures = InputCapabilityAvailability::Available;
        assert_eq!(
            host_input_routes(&hello).gestures.magnify,
            GestureRouteMsg::Native
        );
    }

    #[test]
    fn unicode_without_committed_text_is_neither_a_route_nor_a_promise() {
        let mut hello: ServerHelloMsg =
            serde_json::from_value(serde_json::json!({"type": SERVER_HELLO})).unwrap();
        hello.input_capabilities.text_commit_unicode = InputCapabilityAvailability::Available;
        assert!(!host_text_truth(hello.input_capabilities).unicode);
        assert!(!host_input_facts(&hello).unicode_text);
        hello.input_capabilities.text_commit = InputCapabilityAvailability::Available;
        assert!(host_text_truth(hello.input_capabilities).unicode);
        assert!(host_input_facts(&hello).unicode_text);
    }
}
