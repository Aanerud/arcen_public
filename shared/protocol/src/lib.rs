// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Arcen wire protocol — the single source of truth for the on-wire
//! contract shared by Arcen Pier (Linux/Windows) and Arcen Deck (macOS).
//!
//! This crate replaces the legacy Python `common/messages.py` as the authority
//! for the wire. It is deliberately **host-agnostic**: no tokio, no transport,
//! no platform (macOS/Windows/Linux) crates, no I/O — only serde data types,
//! the binary media-framing codecs, the session state machine, and the
//! challenge/response auth hash. Every consumer (client + both hosts) depends on
//! this crate so the wire stays byte-identical across all three.
//!
//! Modules:
//! - [`wire`]     — binary media framing (video/audio headers) + [`wire::PROTOCOL_VERSION`].
//! - [`messages`] — JSON control messages (hellos, auth, health, input, …).
//! - [`fsm`]      — client + server session state-machine contract.
//! - [`broker`]   — the broker conversation (ADR 0034).
//! - [`auth`]     — SHA-256 challenge/response (`hash_password`, `generate_challenge`).
//! - [`lanes`]    — QUIC lane roles and the bounded lane preface (lane protocol v1).
//! - [`cursor`]   — the `CursorUpdate` host cursor image record.
//! - [`cursor_position`] — the `CursorPosition` host pointer position record.
//! - [`keys`]     — `key_event` key identifiers and modifier bits.
//! - [`refine`]   — lossless refinement records (ADR 0016).
//! - [`canvas`]   — canvas records for damage-first software streaming (ADR 0028).
//! - [`served_layout`] — whether a host served the displays a client asked for.
//!
//! Byte-compatibility and any change to the wire is governed by `WIRE.md` in this
//! crate. See it for the authoritative layout + dated changelog.

#![forbid(unsafe_code)]

pub mod auth;
pub mod broker;
pub mod broker_pairing;
pub mod build_identity;
mod bytes;
pub mod canvas;
pub mod clipboard;
pub mod clock;
pub mod cursor;
pub mod cursor_position;
pub mod fsm;
pub mod keys;
pub mod lanes;
pub mod messages;
mod multi_monitor;
pub mod paired_status;
pub mod refine;
mod region_input;
pub mod served_layout;
pub mod share;
pub mod usb_component;
pub mod wire;

pub use wire::{
    decode_audio_header, decode_clipboard_chunk, decode_hid_device_added,
    decode_hid_device_removed, decode_hid_report, decode_microphone_frame, decode_usb_urb_cancel,
    decode_usb_urb_complete, decode_usb_urb_submit, decode_video_header, encode_audio_header,
    encode_clipboard_chunk, encode_hid_device_added, encode_hid_device_removed, encode_hid_report,
    encode_microphone_header, encode_usb_urb_cancel, encode_usb_urb_complete,
    encode_usb_urb_submit, encode_video_header, usb_urb_undelivered_completion, AudioCodec,
    AudioHeader, ChromaSubsampling, ClipboardChunkHeader, FrameType, HidDeviceAddedHeader,
    MicrophoneHeader, ProtocolError, UsbUrbCompletionHeader, UsbUrbSubmitHeader, VideoCodec,
    VideoHeader, AUDIO_HEADER_SIZE, CHUNK_BYTES, CLIPBOARD_CHUNK_PAYLOAD_BYTES,
    CLIPBOARD_HEADER_SIZE, HARD_MAX_CLIPBOARD_BYTES, HID_DEVICE_ADDED_HEADER_SIZE,
    HID_MINIMAL_FRAME_SIZE, JPEG_HEADER_SIZE, MAX_MICROPHONE_OPUS_BYTES, MICROPHONE_HEADER_SIZE,
    MICROPHONE_PCM_BYTES, MICROPHONE_PROTOCOL_VERSION, PNG_MAGIC, PNG_MAX_BYTES, PROTOCOL_VERSION,
    REGION_VIDEO_HEADER_SIZE, USB_URB_CANCEL_SIZE, USB_URB_COMPLETE_HEADER_SIZE,
    USB_URB_SUBMIT_HEADER_SIZE, VIDEO_HEADER_SIZE, VIDEO_KEYFRAME_FLAG,
};

/// Canonical transport capability: QUIC profile.
pub const CAPABILITY_TRANSPORT_QUIC: &str = "transport:quic-v1";
/// Preface a host writes first on the audio priority stream, so a client can
/// tell that unidirectional stream from any other before trusting its frames.
///
/// After the preface the stream carries binary media frames exactly as the
/// session stream does — each one the same bytes a `Message::Binary` would —
/// each prefixed by its length as a big-endian `u32`. Only
/// [`wire::FrameType::Audio`] frames are sent on it today.
pub const AUDIO_PRIORITY_STREAM_V1: &[u8; 16] = b"ARCEN-AUDIO-PRI1";
/// Largest frame the audio priority stream carries.
pub const AUDIO_PRIORITY_MAX_FRAME_BYTES: usize = 64 * 1024;

/// Maximum transport capability identifiers accepted from one hello.
pub const MAX_TRANSPORT_CAPABILITIES: usize = 8;
/// Maximum byte length of a transport capability identifier.
pub const MAX_TRANSPORT_CAPABILITY_ID_BYTES: usize = 64;

fn is_known_transport_capability(capability: &str) -> bool {
    capability == CAPABILITY_TRANSPORT_QUIC
}

/// Returns a bounded, de-duplicated view of known transport capabilities.
#[must_use]
pub fn sanitize_transport_capabilities(capabilities: &[String]) -> Vec<&str> {
    let mut sanitized = Vec::with_capacity(capabilities.len().min(MAX_TRANSPORT_CAPABILITIES));
    for capability in capabilities {
        if capability.len() > MAX_TRANSPORT_CAPABILITY_ID_BYTES {
            continue;
        }
        let capability = capability.as_str();
        if !is_known_transport_capability(capability) {
            continue;
        }
        if !sanitized.contains(&capability) {
            sanitized.push(capability);
        }
        if sanitized.len() == MAX_TRANSPORT_CAPABILITIES {
            break;
        }
    }
    sanitized
}

/// Selects the best common transport capability from the client's offered list
/// and the host's supported list.
///
/// Returns `Some(capability_id)` for the highest-priority common entry, or
/// `None` when the lists are disjoint.
///
/// Arcen negotiates only `"transport:quic-v1"` (ADR 0007); the retired
/// `"transport:wss-v1"` is an unknown capability.
///
/// # Example
///
/// ```rust
/// use arcen_protocol::negotiate_transport;
/// let negotiated = negotiate_transport(
///     &["transport:quic-v1"],  // client offers
///     &["transport:quic-v1"],  // host supports
/// );
/// assert_eq!(negotiated, Some("transport:quic-v1"));
/// ```
#[must_use]
pub fn negotiate_transport<'a>(
    client_capabilities: &[&'a str],
    host_capabilities: &[&'a str],
) -> Option<&'a str> {
    if client_capabilities.contains(&CAPABILITY_TRANSPORT_QUIC)
        && host_capabilities.contains(&CAPABILITY_TRANSPORT_QUIC)
    {
        return Some(CAPABILITY_TRANSPORT_QUIC);
    }
    None
}

/// The reason a Pier gives a Deck whose hello does not offer the transport
/// its connection runs on.
pub const TRANSPORT_REFUSAL_REASON: &str = "no common transport capability";

/// Why a Pier cannot confirm the transport of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportRefusal {
    /// The connection's own capability is not one Arcen serves. This is the
    /// Pier's fault, not the Deck's, and nothing is negotiated.
    ActiveUnsupported,
    /// The hello offered no transport capability.
    NoOffer,
    /// The hello offered transports, none of them the connection's.
    NotOffered,
}

impl TransportRefusal {
    /// A stable, bounded name for logs; never what the peer sent.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::ActiveUnsupported => "active_unsupported",
            Self::NoOffer => "no_offer",
            Self::NotOffered => "not_offered",
        }
    }
}

impl std::fmt::Display for TransportRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ActiveUnsupported => "the connection's transport is not one Arcen serves",
            Self::NoOffer => "the client_hello offered no transport capability",
            Self::NotOffered => "the client_hello did not offer the connection's transport",
        })
    }
}

impl std::error::Error for TransportRefusal {}

/// Confirms that `active`, the capability the connection actually carries,
/// is one Arcen serves, and returns it as the canonical value.
///
/// # Errors
///
/// [`TransportRefusal::ActiveUnsupported`] for any other identifier.
pub fn validate_active_transport(active: &str) -> Result<&'static str, TransportRefusal> {
    if is_known_transport_capability(active) {
        Ok(CAPABILITY_TRANSPORT_QUIC)
    } else {
        Err(TransportRefusal::ActiveUnsupported)
    }
}

/// The one decision every Pier takes on a `client_hello`: the hello must
/// offer the transport its connection really runs on.
///
/// `active` comes from the socket, never from the hello. The result is the
/// value a server hello may state as `negotiated_transport`; it is never a
/// transport the connection is not. An empty, unknown (including the retired
/// `transport:wss-v1`) or mismatched offer is refused and the caller ends the
/// attachment through its authenticated departure path.
///
/// # Errors
///
/// A [`TransportRefusal`] naming which of the three inputs failed.
pub fn select_active_transport(
    offered: &[String],
    active: &str,
) -> Result<&'static str, TransportRefusal> {
    let active = validate_active_transport(active)?;
    if offered.is_empty() {
        return Err(TransportRefusal::NoOffer);
    }
    let sanitized = sanitize_transport_capabilities(offered);
    negotiate_transport(&sanitized, &[active])
        .map(|_| active)
        .ok_or(TransportRefusal::NotOffered)
}

#[cfg(test)]
mod negotiate_tests {
    use super::*;

    #[test]
    fn prefers_quic_when_both_support_it() {
        assert_eq!(
            negotiate_transport(&[CAPABILITY_TRANSPORT_QUIC], &[CAPABILITY_TRANSPORT_QUIC],),
            Some(CAPABILITY_TRANSPORT_QUIC)
        );
    }

    #[test]
    fn legacy_client_empty_list_returns_none() {
        assert_eq!(negotiate_transport(&[], &[CAPABILITY_TRANSPORT_QUIC]), None);
    }

    #[test]
    fn sanitize_transport_capabilities_deduplicates_and_filters_unknown() {
        let offered = vec![
            "transport:wss-v1".to_string(),
            "transport:unknown".to_string(),
            CAPABILITY_TRANSPORT_QUIC.to_string(),
            CAPABILITY_TRANSPORT_QUIC.to_string(),
        ];
        assert_eq!(
            sanitize_transport_capabilities(&offered),
            vec![CAPABILITY_TRANSPORT_QUIC]
        );
    }

    #[test]
    fn sanitize_transport_capabilities_rejects_oversize_ids() {
        let offered = vec!["x".repeat(MAX_TRANSPORT_CAPABILITY_ID_BYTES + 1)];
        assert!(sanitize_transport_capabilities(&offered).is_empty());
    }

    fn offer(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    #[test]
    fn the_active_transport_is_selected_only_from_a_hello_that_offers_it() {
        let quic = CAPABILITY_TRANSPORT_QUIC;
        assert_eq!(select_active_transport(&offer(&[quic]), quic), Ok(quic));
        // Among others, repeated, and after an oversize id.
        let oversize = "x".repeat(MAX_TRANSPORT_CAPABILITY_ID_BYTES + 1);
        assert_eq!(
            select_active_transport(
                &offer(&[
                    "transport:wss-v1",
                    &oversize,
                    quic,
                    quic,
                    "transport:unknown"
                ]),
                quic,
            ),
            Ok(quic)
        );
        assert_eq!(
            select_active_transport(&[], quic),
            Err(TransportRefusal::NoOffer)
        );
        for unknown in [
            &["transport:wss-v1"][..],
            &["transport:unknown"],
            &[""],
            &["Transport:QUIC-V1"],
            &["transport:quic-v1 "],
        ] {
            assert_eq!(
                select_active_transport(&offer(unknown), quic),
                Err(TransportRefusal::NotOffered),
                "{unknown:?}"
            );
        }
        assert_eq!(
            select_active_transport(&offer(&[&oversize]), quic),
            Err(TransportRefusal::NotOffered)
        );
    }

    #[test]
    fn a_connection_that_is_not_quic_never_negotiates_quic() {
        // Whatever the hello offers, the result describes the socket, and a
        // socket Arcen does not serve is refused before the offer is read.
        for active in ["transport:wss-v1", "", "transport:unknown"] {
            for ids in [&[CAPABILITY_TRANSPORT_QUIC][..], &[], &[active]] {
                assert_eq!(
                    select_active_transport(&offer(ids), active),
                    Err(TransportRefusal::ActiveUnsupported)
                );
            }
            assert_eq!(
                validate_active_transport(active),
                Err(TransportRefusal::ActiveUnsupported)
            );
        }
        assert_eq!(
            validate_active_transport(CAPABILITY_TRANSPORT_QUIC),
            Ok(CAPABILITY_TRANSPORT_QUIC)
        );
        for refusal in [
            TransportRefusal::ActiveUnsupported,
            TransportRefusal::NoOffer,
            TransportRefusal::NotOffered,
        ] {
            assert!(refusal
                .token()
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_'));
        }
    }
}
