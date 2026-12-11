// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The session's bounded clipboard state: the host's policy, the negotiation
//! it allows, the newest checked item from the host and the shared outbox to
//! it (moved from the macOS Deck, ADR 0024 step 4). The platform clipboard
//! adapter (`crate::clipboard::PlatformClipboard`) reads and writes the
//! operating system's clipboard around it.

use std::fmt::{Debug, Formatter};
use std::sync::{Arc, Mutex};

use arcen_media::clipboard::check::{Admitted, ClipboardChecker, WithDib};
use arcen_media::clipboard::latest::LatestClipboard;
use arcen_media::clipboard::relay::{Admission, ClipboardOutbox, Step};
use arcen_media::clipboard::{
    ClipboardDirections, ClipboardFlow, ClipboardKind, ClipboardNegotiation, ClipboardRequest,
    policy_from_message,
};
use arcen_protocol::clipboard::ClipboardFramingError;
use arcen_protocol::messages::{CLIPBOARD_PROTOCOL_VERSION, ClipboardPolicyMsg};
use tokio::sync::Notify;

/// The checked clipboard item every product shares: private bytes,
/// scrubbed on drop.
pub use arcen_media::clipboard::relay::{ClipboardItem, ReceivedHostItem};

/// What a host's clipboard policy lets this Deck carry. The Deck asks for
/// text and images both ways whenever its clipboard is on, so the host's
/// policy alone narrows it. `None` for a policy that is not v1, invalid or
/// disabled: then nothing is read and nothing is sent.
#[must_use]
pub fn deck_negotiation(policy: ClipboardPolicyMsg) -> Option<ClipboardNegotiation> {
    ClipboardNegotiation::resolve(
        policy_from_message(policy).ok()?,
        true,
        ClipboardRequest {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            text: ClipboardDirections::both(),
            image: ClipboardDirections::both(),
        },
    )
}

/// Whether a host's clipboard policy lets text go from this Deck to it,
/// which an explicit typing gesture (Paste as Keystrokes) honours too: an
/// administrator who keeps the Deck's clipboard out of a host keeps it out
/// typed as well. A host that announced no policy (an older Pier) allows
/// it; a policy that is not a valid v1 one does not. Separate from
/// automatic clipboard consent, which an absent policy never grants.
#[must_use]
pub fn policy_allows_typed_paste(policy: Option<ClipboardPolicyMsg>) -> bool {
    policy.is_none_or(|policy| {
        deck_negotiation(policy).is_some_and(|negotiation| {
            negotiation.allows(ClipboardFlow::ClientToHost, ClipboardKind::TextUtf8)
        })
    })
}

#[derive(Debug, Default)]
struct ClipboardSlots {
    policy: Option<ClipboardPolicyMsg>,
    negotiation: Option<ClipboardNegotiation>,
    /// The newest checked host item, with its image's `CF_DIBV5` when the
    /// Deck's clipboard writes one.
    inbound: LatestClipboard<WithDib<ReceivedHostItem>>,
    /// A host image's whole check (a PNG decode), off the session loop and
    /// the clipboard's thread (#716); started with the first image.
    inbound_images: Option<ClipboardChecker<WithDib<ReceivedHostItem>>>,
    /// Whether the Deck's clipboard writes an image as a bitmap (the
    /// Windows Deck's `CF_DIBV5`): the image checker then makes it from the
    /// decode that proves the PNG, never on the clipboard's thread.
    image_bitmaps: bool,
    outbound: ClipboardOutbox,
}

#[derive(Debug)]
struct ClipboardSessionInner {
    slots: Mutex<ClipboardSlots>,
    outbound_ready: Notify,
}

/// The newest host item and the outbox to the host, for one transport
/// generation.
#[derive(Clone)]
pub struct ClipboardSession {
    inner: Arc<ClipboardSessionInner>,
}

impl ClipboardSession {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ClipboardSessionInner {
                slots: Mutex::new(ClipboardSlots::default()),
                outbound_ready: Notify::new(),
            }),
        }
    }

    /// Sets the host's policy. A policy that allows nothing clears both
    /// directions, scrubbing the active and pending items.
    pub fn set_policy(&self, policy: Option<ClipboardPolicyMsg>) {
        let mut slots = self.lock_slots();
        slots.policy = policy;
        slots.negotiation = policy.and_then(deck_negotiation);
        if slots.negotiation.is_none() {
            Self::drop_items(&mut slots);
        }
    }

    #[must_use]
    pub fn policy(&self) -> Option<ClipboardPolicyMsg> {
        self.lock_slots().policy
    }

    /// The negotiation the host's policy allows, `None` when it allows
    /// nothing.
    #[must_use]
    pub fn negotiation(&self) -> Option<ClipboardNegotiation> {
        self.lock_slots().negotiation
    }

    /// Offers a checked item to the host; the newest sequence wins.
    #[must_use]
    pub fn queue_outbound(&self, item: ClipboardItem) -> bool {
        let mut slots = self.lock_slots();
        if slots.negotiation.is_none() {
            return false;
        }
        let accepted = slots.outbound.offer(item) == Admission::Accepted;
        drop(slots);
        if accepted {
            self.inner.outbound_ready.notify_one();
        }
        accepted
    }

    /// The next wire message to the host: one per turn, a newer item
    /// preempting one in progress.
    ///
    /// # Errors
    ///
    /// [`ClipboardFramingError`] when a chunk cannot be framed.
    pub fn step_outbound(&self) -> Result<Step, ClipboardFramingError> {
        self.lock_slots().outbound.step()
    }

    /// Whether [`Self::step_outbound`] has a message.
    #[must_use]
    pub fn has_outbound_work(&self) -> bool {
        self.lock_slots().outbound.has_work()
    }

    pub async fn outbound_notified(&self) {
        self.inner.outbound_ready.notified().await;
    }

    /// Hands over the newest checked host item; an older one is refused.
    #[must_use]
    pub fn queue_inbound(&self, item: ReceivedHostItem) -> bool {
        let mut slots = self.lock_slots();
        if slots.negotiation.is_none() {
            return false;
        }
        slots.inbound.offer(item.sequence(), WithDib::plain(item))
    }

    /// Whether host images reach the Deck's clipboard with their bitmap
    /// made off its thread ([`crate::clipboard::PlatformClipboard::wants_image_bitmap`]).
    pub fn set_image_bitmaps(&self, bitmaps: bool) {
        self.lock_slots().image_bitmaps = bitmaps;
    }

    /// Hands a host image admitted by the cheap checks to the session's
    /// image checker; [`Self::collect_checked_inbound`] takes the result.
    /// Never decodes, so the session loop never waits on a PNG.
    #[must_use]
    pub fn queue_inbound_image(&self, admitted: Admitted<ReceivedHostItem>) -> bool {
        let mut slots = self.lock_slots();
        if slots.negotiation.is_none() {
            return false;
        }
        if slots.inbound_images.is_none() {
            slots.inbound_images = ClipboardChecker::start()
                .map_err(|error| {
                    tracing::warn!(
                        target: crate::log_target::SESSION,
                        %error,
                        "clipboard image checker not started"
                    );
                })
                .ok();
        }
        let admitted = admitted.with_dib(slots.image_bitmaps);
        slots
            .inbound_images
            .as_ref()
            .is_some_and(|checker| checker.submit(admitted))
    }

    /// Moves a checked host image into the inbound slot (an older one than
    /// the slot has seen is refused there) and logs a refused one. Called on
    /// the clipboard's thread before [`Self::take_inbound`].
    pub fn collect_checked_inbound(&self) {
        let mut slots = self.lock_slots();
        let Some(checked) = slots
            .inbound_images
            .as_ref()
            .and_then(ClipboardChecker::try_next)
        else {
            return;
        };
        match checked {
            Ok(prepared) => {
                let sequence = prepared.item().sequence();
                let _ = slots.inbound.offer(sequence, prepared);
            }
            Err(refused) => tracing::warn!(
                target: crate::log_target::TRANSPORT,
                sequence = refused.sequence,
                kind = ?refused.kind,
                reason = refused.error.token(),
                "rejected clipboard item"
            ),
        }
    }

    #[must_use]
    pub fn take_inbound(&self) -> Option<ReceivedHostItem> {
        self.take_inbound_prepared()
            .map(|prepared| prepared.into_parts().0)
    }

    /// [`Self::take_inbound`], with the image's bitmap when the image
    /// checker made one.
    #[must_use]
    pub fn take_inbound_prepared(&self) -> Option<WithDib<ReceivedHostItem>> {
        self.lock_slots().inbound.take().map(|slot| slot.payload)
    }

    /// Ends this generation's clipboard: no policy, and the active and
    /// pending items in both directions dropped (and scrubbed) now.
    pub fn clear(&self) {
        let mut slots = self.lock_slots();
        slots.policy = None;
        slots.negotiation = None;
        Self::drop_items(&mut slots);
        drop(slots);
        self.inner.outbound_ready.notify_one();
    }

    fn drop_items(slots: &mut ClipboardSlots) {
        slots.inbound.clear();
        // Whatever waits for its check is discarded with the checker.
        slots.inbound_images = None;
        // A fresh outbox, not a closed one: the session can carry the
        // clipboard again under a later policy, never resuming this item.
        slots.outbound = ClipboardOutbox::new();
    }

    fn lock_slots(&self) -> std::sync::MutexGuard<'_, ClipboardSlots> {
        self.inner
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for ClipboardSession {
    fn default() -> Self {
        Self::new()
    }
}

impl Debug for ClipboardSession {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let slots = self.lock_slots();
        formatter
            .debug_struct("ClipboardSession")
            .field("policy", &slots.policy)
            .field("inbound", &slots.inbound.pending_sequence())
            .field("outbound", &slots.outbound)
            .finish()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use arcen_media::clipboard::relay::Step;
    use arcen_protocol::clipboard::ClipboardWireMessage;
    use arcen_protocol::messages::{ClipboardContentMsg, ClipboardDirectionMsg};

    pub(crate) fn policy() -> ClipboardPolicyMsg {
        ClipboardPolicyMsg {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            direction: ClipboardDirectionMsg::Both,
            content: ClipboardContentMsg::All,
            max_bytes: 1024,
        }
    }

    pub(crate) fn text(sequence: u64, bytes: &[u8]) -> ClipboardItem {
        ClipboardItem::checked(
            deck_negotiation(policy()).expect("negotiation"),
            ClipboardFlow::ClientToHost,
            sequence,
            ClipboardKind::TextUtf8,
            bytes.to_vec(),
            false,
        )
        .expect("item")
    }

    /// A valid 1x1 RGBA PNG.
    pub(crate) const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x64,
        0x60, 0xf8, 0x5f, 0x0f, 0x00, 0x02, 0x87, 0x01, 0x80, 0xeb, 0x47, 0xba, 0x92, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    pub(crate) fn host_text(sequence: u64, bytes: &[u8]) -> ReceivedHostItem {
        ReceivedHostItem::checked(
            deck_negotiation(policy()).expect("negotiation"),
            sequence,
            ClipboardKind::TextUtf8,
            bytes.to_vec(),
            false,
        )
        .expect("item")
    }

    /// The next whole transfer to the host: its sequence and bytes.
    pub(crate) fn take_outbound(session: &ClipboardSession) -> Option<(u64, Vec<u8>)> {
        let mut sent: Option<(u64, Vec<u8>)> = None;
        loop {
            match session.step_outbound().expect("framing") {
                Step::Ready {
                    sequence,
                    message: ClipboardWireMessage::Offer(_),
                } => {
                    if sent.is_some() {
                        unreachable!("one transfer at a time in these tests");
                    }
                    sent = Some((sequence, Vec::new()));
                }
                Step::Ready {
                    message: ClipboardWireMessage::Chunk(frame),
                    ..
                } => {
                    let (_, payload) = arcen_protocol::decode_clipboard_chunk(&frame).unwrap();
                    sent.as_mut()
                        .expect("offer first")
                        .1
                        .extend_from_slice(payload);
                }
                Step::Idle | Step::Closed => return sent,
            }
        }
    }

    #[test]
    fn latest_slots_replace_and_disabled_state_scrubs() {
        let session = ClipboardSession::new();
        session.set_policy(Some(policy()));
        assert!(session.queue_outbound(text(1, b"one")));
        assert!(!session.queue_outbound(text(1, b"stale")));
        assert!(session.queue_outbound(text(2, b"two")));
        assert_eq!(take_outbound(&session), Some((2, b"two".to_vec())));

        session.set_policy(None);
        assert!(!session.queue_outbound(text(3, b"off")));
        assert!(take_outbound(&session).is_none());
    }

    #[test]
    fn disabling_drops_an_item_in_progress_and_the_pending_one() {
        let session = ClipboardSession::new();
        session.set_policy(Some(policy()));
        assert!(session.queue_outbound(text(1, b"one")));
        assert!(matches!(
            session.step_outbound().unwrap(),
            Step::Ready { sequence: 1, .. }
        ));
        assert!(session.queue_outbound(text(2, b"two")));
        assert!(session.queue_inbound(host_text(3, b"in")));
        session.clear();
        assert!(!session.has_outbound_work());
        assert!(session.take_inbound().is_none());
    }

    #[test]
    fn only_a_valid_enabled_v1_policy_carries_a_clipboard() {
        assert!(deck_negotiation(policy()).is_some());
        let mut other = policy();
        other.protocol_version += 1;
        assert!(deck_negotiation(other).is_none());
        let disabled = ClipboardPolicyMsg {
            direction: ClipboardDirectionMsg::Disabled,
            ..policy()
        };
        assert!(deck_negotiation(disabled).is_none());
    }

    #[test]
    fn typed_paste_follows_the_policy_and_an_absent_one_allows_it() {
        // An older Pier announces no policy: an explicit typing gesture is
        // allowed. A present policy decides, version included.
        assert!(policy_allows_typed_paste(None));
        assert!(policy_allows_typed_paste(Some(policy())));
        let images_only = ClipboardPolicyMsg {
            content: ClipboardContentMsg::Image,
            ..policy()
        };
        assert!(!policy_allows_typed_paste(Some(images_only)));
        let to_deck_only = ClipboardPolicyMsg {
            direction: ClipboardDirectionMsg::HostToClient,
            ..policy()
        };
        assert!(!policy_allows_typed_paste(Some(to_deck_only)));
        let mut unknown_version = policy();
        unknown_version.protocol_version += 1;
        assert!(!policy_allows_typed_paste(Some(unknown_version)));
    }
}
