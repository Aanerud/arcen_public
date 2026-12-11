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

#[cfg(feature = "runtime")]
pub use session_input::{RELATIVE_UNAVAILABLE, SessionInput};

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
    use arcen_protocol::messages::{
        InputCapabilityAvailability, supports_extended_keys_v1, supports_lock_states_v1,
        supports_text_commit_v1,
    };
    let capabilities = hello.input_capabilities;
    arcen_input::deck_events::HostInputFacts {
        platform: hello.host_platform(),
        extended_keys: supports_extended_keys_v1(capabilities),
        precise_scroll: hello.precise_scroll_v1,
        text_commit: supports_text_commit_v1(capabilities),
        unicode_text: capabilities.text_commit_unicode == InputCapabilityAvailability::Available,
        lock_states: supports_lock_states_v1(capabilities),
    }
}
