// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows Pier's clipboard pieces that are not Win32: the shared
//! negotiation, checked item and outbox, and this host's message framing.
//! The Win32 listener, native formats and injection stay in `clipboard.rs`.

use std::sync::Arc;

use arcen_media::clipboard::relay::{Admission, ItemError, SharedOutbox};
use arcen_media::clipboard::{
    dib_to_png, ClipboardFlow, ClipboardImageError, ClipboardKind, ClipboardPolicy,
    ClipboardRequest, ImageLimits,
};
use arcen_protocol::clipboard::ClipboardWireMessage;
use arcen_protocol::messages::ClientHelloMsg;
use tokio_tungstenite::tungstenite::Message;

pub use arcen_media::clipboard::relay::ClipboardItem;
pub use arcen_media::clipboard::{policy_message, ClipboardNegotiation};

/// What this attachment's clipboard carries: the shared intersection of the
/// host policy and the Deck's request. The Windows Pier admits a session to
/// a clipboard by its own session rules, so it states no Linux-style
/// eligibility facts here.
#[must_use]
pub fn negotiate(policy: ClipboardPolicy, hello: &ClientHelloMsg) -> Option<ClipboardNegotiation> {
    ClipboardNegotiation::resolve(policy, true, ClipboardRequest::from_hello(hello))
}

/// A host text copy as a checked item. Text above the negotiated cap is
/// refused whole, never sent as a prefix.
///
/// # Errors
///
/// The [`ItemError`] that refused it.
pub fn host_text_item(
    negotiation: ClipboardNegotiation,
    sequence: u64,
    text: String,
) -> Result<ClipboardItem, ItemError> {
    ClipboardItem::checked(
        negotiation,
        ClipboardFlow::HostToClient,
        sequence,
        ClipboardKind::TextUtf8,
        text.into_bytes(),
        false,
    )
}

/// Why a native clipboard read returned no bytes.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeReadRefusal {
    /// Nothing usable in that format.
    Absent,
    /// Above the read bound: refused before a byte is copied.
    TooLarge,
}

impl NativeReadRefusal {
    /// The `clipboard_host_item_refused` reason for a host copy, if this
    /// refusal is one the user should hear about.
    #[cfg_attr(not(windows), allow(dead_code))]
    #[must_use]
    pub const fn host_copy_reason(self) -> Option<&'static str> {
        match self {
            Self::Absent => None,
            Self::TooLarge => Some("too_large"),
        }
    }
}

/// The `CF_UNICODETEXT` byte bound for host text of at most `max_utf8`
/// UTF-8 bytes, with its NUL. Each UTF-16 code unit is at least one UTF-8
/// byte, so text above this bound is above the cap whatever its script.
#[cfg_attr(not(windows), allow(dead_code))]
#[must_use]
pub fn host_text_read_bound(max_utf8: usize) -> Option<usize> {
    max_utf8.checked_mul(2)?.checked_add(2)
}

/// Admits a clipboard global of `size` bytes against its read `maximum`,
/// before any byte is copied.
///
/// # Errors
///
/// [`NativeReadRefusal::Absent`] for an empty global and
/// [`NativeReadRefusal::TooLarge`] above `maximum`.
#[cfg_attr(not(windows), allow(dead_code))]
pub const fn admit_native_read(size: usize, maximum: usize) -> Result<usize, NativeReadRefusal> {
    if size == 0 {
        Err(NativeReadRefusal::Absent)
    } else if size > maximum {
        Err(NativeReadRefusal::TooLarge)
    } else {
        Ok(size)
    }
}

/// A host DIB or DIBV5 copy as a PNG within the negotiated cap.
///
/// # Errors
///
/// [`NativeReadRefusal::TooLarge`] for an image above the cap or the image
/// limits (encoded size, 8192 pixels a side, the decoder's allocation), which
/// is refused and logged; [`NativeReadRefusal::Absent`] for a malformed or
/// unsupported bitmap, which this Pier does not carry.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn host_dib_png(dib: &[u8], max_bytes: usize) -> Result<Vec<u8>, NativeReadRefusal> {
    dib_to_png(
        dib,
        ImageLimits {
            max_encoded_bytes: max_bytes,
            ..ImageLimits::default()
        },
    )
    .map_err(|error| match error {
        ClipboardImageError::EncodedSize { .. }
        | ClipboardImageError::CappedOutput
        | ClipboardImageError::Dimensions { .. }
        | ClipboardImageError::DecoderLimit => NativeReadRefusal::TooLarge,
        ClipboardImageError::ArithmeticOverflow
        | ClipboardImageError::UnsupportedFormat
        | ClipboardImageError::MalformedInput
        | ClipboardImageError::AllocationFailed => NativeReadRefusal::Absent,
    })
}

/// The Deck-bound clipboard writer: the shared outbox, framed for this
/// host's WebSocket.
pub struct ClipboardWriterQueue {
    outbox: SharedOutbox,
}

impl ClipboardWriterQueue {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            outbox: SharedOutbox::new(),
        })
    }

    pub fn enqueue(&self, item: ClipboardItem) -> bool {
        self.outbox.offer(item) == Admission::Accepted
    }

    /// The next message for the Deck; `None` once closed.
    pub async fn pop(&self) -> Result<Option<Message>, String> {
        let Some((_, message)) = self
            .outbox
            .next_step()
            .await
            .map_err(|error| format!("frame clipboard transfer: {error}"))?
        else {
            return Ok(None);
        };
        match message {
            ClipboardWireMessage::Offer(offer) => serde_json::to_string(&offer)
                .map(|text| Some(Message::Text(text)))
                .map_err(|error| format!("serialize clipboard offer: {error}")),
            ClipboardWireMessage::Chunk(frame) => Ok(Some(Message::Binary(frame))),
        }
    }

    pub fn close(&self) {
        self.outbox.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_media::clipboard::formats::ClipboardPayloadError;
    use arcen_media::clipboard::{
        ClipboardContent, ClipboardDirection, ClipboardPolicyError, HARD_MAX_CLIPBOARD_BYTES,
    };

    fn hello() -> ClientHelloMsg {
        ClientHelloMsg {
            clipboard_protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
            clipboard_text_c2s: true,
            clipboard_text_s2c: true,
            clipboard_image_c2s: true,
            clipboard_image_s2c: true,
            ..ClientHelloMsg::default()
        }
    }

    fn negotiation(max_bytes: usize) -> ClipboardNegotiation {
        negotiate(
            ClipboardPolicy::new(ClipboardDirection::Both, ClipboardContent::All, max_bytes)
                .unwrap(),
            &hello(),
        )
        .unwrap()
    }

    #[test]
    fn host_text_above_the_cap_is_refused_whole_not_truncated() {
        // Golden case for the change from 0.23.2, which sent the first
        // `max_bytes` of UTF-8 with `truncated=true`. Four CJK characters are
        // twelve UTF-8 bytes; the cap is ten.
        let text = "\u{6f22}\u{5b57}\u{6f22}\u{5b57}".to_owned();
        assert_eq!(text.len(), 12);
        assert_eq!(
            host_text_item(negotiation(10), 1, text.clone()).map(|item| item.sequence()),
            Err(ItemError::Payload(ClipboardPayloadError::Refused(
                ClipboardPolicyError::TooLarge {
                    bytes: 12,
                    maximum: 10
                }
            )))
        );
        let item = host_text_item(negotiation(12), 1, text.clone()).unwrap();
        assert_eq!(item.bytes(), text.as_bytes());
        assert!(!item.truncated());
    }

    /// The `CF_UNICODETEXT` global a copy of `text` leaves: UTF-16LE plus NUL.
    fn unicode_global(text: &str) -> Vec<u8> {
        text.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    /// The refusal reason a host text copy logs, from the read bound through
    /// the checked item, or `None` when it is sent.
    fn host_text_refusal(text: &str, max_bytes: usize) -> Option<&'static str> {
        let global = unicode_global(text);
        let bound = host_text_read_bound(max_bytes).unwrap();
        if let Err(refusal) = admit_native_read(global.len(), bound) {
            return Some(refusal.host_copy_reason().unwrap_or("absent"));
        }
        host_text_item(negotiation(max_bytes), 1, text.to_owned())
            .err()
            .map(ItemError::token)
    }

    #[test]
    fn oversized_host_text_is_refused_too_large_in_every_script() {
        // Above the UTF-16 read bound (ASCII), and inside it but above the
        // UTF-8 cap (CJK, Cyrillic): every one logs `too_large`.
        assert_eq!(host_text_refusal(&"a".repeat(11), 10), Some("too_large"));
        assert_eq!(
            host_text_refusal(&"\u{6f22}".repeat(4), 10),
            Some("too_large")
        );
        assert_eq!(
            host_text_refusal(&"\u{0436}".repeat(6), 10),
            Some("too_large")
        );
        assert_eq!(host_text_refusal(&"a".repeat(10), 10), None);
        assert_eq!(host_text_refusal(&"\u{6f22}".repeat(3), 10), None);
        assert_eq!(
            admit_native_read(0, 22),
            Err(NativeReadRefusal::Absent),
            "an empty global is no copy, not a refused one"
        );
        assert_eq!(NativeReadRefusal::Absent.host_copy_reason(), None);
    }

    /// A top-down sRGB `BITMAPV5HEADER` BI_RGB bitmap of opaque grey
    /// pixels; `pixels` false leaves only the header.
    fn dibv5(width: i32, height: i32, pixels: bool) -> Vec<u8> {
        let mut dib = vec![0_u8; 124];
        dib[0..4].copy_from_slice(&124_u32.to_le_bytes());
        dib[4..8].copy_from_slice(&width.to_le_bytes());
        dib[8..12].copy_from_slice(&(-height).to_le_bytes());
        dib[12..14].copy_from_slice(&1_u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32_u16.to_le_bytes());
        dib[56..60].copy_from_slice(&0x7352_4742_u32.to_le_bytes());
        if pixels {
            let count = usize::try_from(width * height).unwrap();
            dib.extend([0x80, 0x80, 0x80, 0xff].repeat(count));
        }
        dib
    }

    /// The 32-bit `BI_BITFIELDS` bitmap Windows writes for a native copy:
    /// standard colour masks, the given alpha mask, one BGRA pixel.
    fn bitfields_dibv5(alpha_mask: u32, pixel: [u8; 4]) -> Vec<u8> {
        let mut dib = dibv5(1, 1, false);
        dib[16..20].copy_from_slice(&3_u32.to_le_bytes());
        dib[40..44].copy_from_slice(&0x00FF_0000_u32.to_le_bytes());
        dib[44..48].copy_from_slice(&0x0000_FF00_u32.to_le_bytes());
        dib[48..52].copy_from_slice(&0x0000_00FF_u32.to_le_bytes());
        dib[52..56].copy_from_slice(&alpha_mask.to_le_bytes());
        dib.extend(pixel);
        dib
    }

    /// The BGRA pixel bytes of a PNG, read back through the shared writer.
    fn png_bgra(png: &[u8]) -> Vec<u8> {
        let dib = arcen_media::clipboard::png_to_dibv5(png, ImageLimits::default()).unwrap();
        dib[124..].to_vec()
    }

    #[test]
    fn a_native_bitfields_bitmap_without_an_alpha_mask_is_delivered_opaque() {
        let dib = bitfields_dibv5(0, [30, 20, 10, 0]);
        let png = host_dib_png(&dib, 1024).expect("converts");
        assert_eq!(png_bgra(&png), [30, 20, 10, 255]);

        let dib = bitfields_dibv5(0xFF00_0000, [30, 20, 10, 100]);
        let png = host_dib_png(&dib, 1024).expect("converts");
        assert_eq!(png_bgra(&png), [30, 20, 10, 100]);
    }

    #[test]
    fn an_oversized_host_image_is_refused_too_large_and_a_bad_one_dropped() {
        assert!(host_dib_png(&dibv5(2, 2, true), 1024).is_ok());
        // A PNG above the negotiated cap, and a bitmap above 8192 pixels a
        // side: refused and logged.
        assert_eq!(
            host_dib_png(&dibv5(64, 64, true), 16),
            Err(NativeReadRefusal::TooLarge)
        );
        assert_eq!(
            host_dib_png(&dibv5(8_193, 1, false), HARD_MAX_CLIPBOARD_BYTES),
            Err(NativeReadRefusal::TooLarge)
        );
        assert_eq!(
            NativeReadRefusal::TooLarge.host_copy_reason(),
            Some("too_large")
        );
        // A malformed or unsupported bitmap is no copy to refuse.
        assert_eq!(
            host_dib_png(&dibv5(2, 2, false), 1024),
            Err(NativeReadRefusal::Absent)
        );
        let mut paletted = dibv5(2, 2, true);
        paletted[14..16].copy_from_slice(&8_u16.to_le_bytes());
        assert_eq!(
            host_dib_png(&paletted, 1024),
            Err(NativeReadRefusal::Absent)
        );
    }

    #[test]
    fn a_deck_that_did_not_ask_for_host_text_gets_none() {
        let mut hello = hello();
        hello.clipboard_text_s2c = false;
        let negotiation = negotiate(
            ClipboardPolicy::new(
                ClipboardDirection::Both,
                ClipboardContent::All,
                HARD_MAX_CLIPBOARD_BYTES,
            )
            .unwrap(),
            &hello,
        )
        .unwrap();
        assert!(host_text_item(negotiation, 1, "a".to_owned()).is_err());
        hello.clipboard_protocol_version += 1;
        assert!(negotiate(ClipboardPolicy::default(), &hello).is_none());
    }

    #[tokio::test]
    async fn the_writer_sends_the_newest_copy_offer_first() {
        let queue = ClipboardWriterQueue::new();
        let item = |sequence| host_text_item(negotiation(1024), sequence, "x".into()).unwrap();
        assert!(queue.enqueue(item(1)));
        assert!(queue.enqueue(item(2)));
        assert!(!queue.enqueue(item(2)));
        let Some(Message::Text(offer)) = queue.pop().await.unwrap() else {
            panic!("offer first");
        };
        assert!(offer.contains("\"sequence\":2"), "{offer}");
        assert!(matches!(
            queue.pop().await.unwrap(),
            Some(Message::Binary(_))
        ));
        queue.close();
        assert!(queue.pop().await.unwrap().is_none());
        assert!(!queue.enqueue(item(3)));
    }
}
