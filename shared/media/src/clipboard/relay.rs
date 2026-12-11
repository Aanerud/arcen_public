// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The one checked clipboard item and the one bounded writer for it.
//!
//! What may cross the clipboard boundary was decided three ways: each Pier
//! built its own item with its own size rule, and each had its own
//! newest-wins writer. This module is the single rule and the single writer.
//! Native clipboard ownership, thread affinity, wake-ups and transport
//! scheduling stay with each product; nothing here blocks, waits or knows a
//! socket.
//!
//! * [`admit_size`] is the cheap check, before a native read, before a
//!   reassembler starts on an offer and before bytes are appended.
//! * [`ClipboardItem::checked`] is the whole check of completed content
//!   (negotiated direction and kind, size, UTF-8 or bounded PNG), once per
//!   trust boundary. An item that exists has passed it; its bytes are private
//!   and scrubbed when it is dropped.
//! * [`ClipboardOutbox`] holds one active transfer and one replaceable pending
//!   item. The newest copy wins, a transfer in progress is preempted at the
//!   next step by a newer one, and each step yields exactly one wire message.

use std::fmt::{Debug, Formatter};

use arcen_protocol::clipboard::{
    ClipboardCursor, ClipboardFramingError, ClipboardTransfer, ClipboardWireMessage,
};
use zeroize::Zeroizing;

use super::formats::{ClipboardPayloadError, validate_payload};
use super::latest::LatestClipboard;
use super::{
    ClipboardFlow, ClipboardKind, ClipboardNegotiation, ClipboardPolicyError,
    HARD_MAX_CLIPBOARD_BYTES,
};

/// Checks a transfer's direction, kind and announced size against the
/// session's negotiation, before anything is read or buffered for it.
///
/// A policy whose maximum is outside `1..=20 MiB` refuses everything, so a
/// policy built as a literal cannot widen the hard limit.
///
/// # Errors
///
/// [`ClipboardPayloadError::Empty`] for a zero size, otherwise
/// [`ClipboardPayloadError::Refused`] with the policy reason.
pub fn admit_size(
    negotiation: ClipboardNegotiation,
    flow: ClipboardFlow,
    kind: ClipboardKind,
    bytes: usize,
) -> Result<(), ClipboardPayloadError> {
    let policy = negotiation.policy();
    if policy.max_bytes == 0 || policy.max_bytes > HARD_MAX_CLIPBOARD_BYTES {
        return Err(ClipboardPayloadError::Refused(
            ClipboardPolicyError::InvalidMaximum {
                max_bytes: policy.max_bytes,
            },
        ));
    }
    policy
        .check_size(flow, kind, bytes)
        .map_err(ClipboardPayloadError::Refused)?;
    if !negotiation.allows(flow, kind) {
        return Err(ClipboardPayloadError::Refused(
            ClipboardPolicyError::ContentNotAllowed,
        ));
    }
    if bytes == 0 {
        return Err(ClipboardPayloadError::Empty);
    }
    Ok(())
}

/// Why a payload did not become a [`ClipboardItem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemError {
    /// Sequence zero is never a transfer.
    ZeroSequence,
    /// Only text may be marked as cut short.
    InvalidTruncation,
    /// A host copy is never cut short: one above the cap is refused whole.
    /// Only text a Deck sends may arrive truncated.
    TruncatedHostCopy,
    /// Refused by the negotiation, malformed or empty.
    Payload(ClipboardPayloadError),
}

impl ItemError {
    /// Stable token for logs and counters.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::ZeroSequence => "zero_sequence",
            Self::InvalidTruncation => "invalid_truncation",
            Self::TruncatedHostCopy => "truncated_host_copy",
            Self::Payload(error) => error.token(),
        }
    }
}

/// A clipboard payload that passed the whole check for one direction.
///
/// Its bytes cannot be changed or copied out, and are scrubbed when the item
/// is dropped (the transfer it owns zeroizes them). `Debug` prints metadata
/// only.
pub struct ClipboardItem {
    transfer: ClipboardTransfer,
}

impl ClipboardItem {
    /// Checks one completed payload against the session's negotiation and
    /// takes ownership of it.
    ///
    /// The bytes are guarded before the first check, so a refused payload is
    /// scrubbed too.
    ///
    /// # Errors
    ///
    /// [`ItemError`] when the sequence is zero, a non-text payload is marked
    /// truncated, a host copy is marked truncated, or [`admit_size`] or
    /// `formats::validate_payload` refuses it.
    pub fn checked(
        negotiation: ClipboardNegotiation,
        flow: ClipboardFlow,
        sequence: u64,
        kind: ClipboardKind,
        bytes: Vec<u8>,
        truncated: bool,
    ) -> Result<Self, ItemError> {
        Self::check(negotiation, flow, sequence, kind, bytes, truncated, false)
    }

    fn check(
        negotiation: ClipboardNegotiation,
        flow: ClipboardFlow,
        sequence: u64,
        kind: ClipboardKind,
        bytes: Vec<u8>,
        truncated: bool,
        truncated_host_text_received: bool,
    ) -> Result<Self, ItemError> {
        let mut bytes = Zeroizing::new(bytes);
        let length = bytes.len();
        if sequence == 0 {
            return Err(ItemError::ZeroSequence);
        }
        if truncated && kind != ClipboardKind::TextUtf8 {
            return Err(ItemError::InvalidTruncation);
        }
        if truncated && flow == ClipboardFlow::HostToClient && !truncated_host_text_received {
            return Err(ItemError::TruncatedHostCopy);
        }
        admit_size(negotiation, flow, kind, length).map_err(ItemError::Payload)?;
        validate_payload(negotiation.policy(), flow, kind, &bytes).map_err(ItemError::Payload)?;
        Self::from_validated(sequence, kind, std::mem::take(&mut *bytes), truncated)
    }

    /// A PNG's whole check and its Windows `CF_DIBV5` form from one decode:
    /// [`Self::checked`] for [`ClipboardKind::ImagePng`], where the bounded
    /// decode that proves the PNG (the same limits) also yields the bitmap.
    pub(crate) fn checked_png_with_dibv5(
        negotiation: ClipboardNegotiation,
        flow: ClipboardFlow,
        sequence: u64,
        bytes: Vec<u8>,
    ) -> Result<(Self, Zeroizing<Vec<u8>>), ItemError> {
        let mut bytes = Zeroizing::new(bytes);
        let kind = ClipboardKind::ImagePng;
        if sequence == 0 {
            return Err(ItemError::ZeroSequence);
        }
        admit_size(negotiation, flow, kind, bytes.len()).map_err(ItemError::Payload)?;
        let policy = negotiation.policy();
        policy
            .check_size(flow, kind, bytes.len())
            .map_err(|error| ItemError::Payload(ClipboardPayloadError::Refused(error)))?;
        let dib = super::image::png_to_dibv5(
            &bytes,
            super::ImageLimits {
                max_encoded_bytes: policy.max_bytes,
                ..super::ImageLimits::default()
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| ItemError::Payload(ClipboardPayloadError::Malformed))?;
        let item = Self::from_validated(sequence, kind, std::mem::take(&mut *bytes), false)?;
        Ok((item, dib))
    }

    /// Takes payload bytes that passed the whole check.
    fn from_validated(
        sequence: u64,
        kind: ClipboardKind,
        bytes: Vec<u8>,
        truncated: bool,
    ) -> Result<Self, ItemError> {
        let length = bytes.len();
        let transfer = ClipboardTransfer::new(sequence, kind.into(), bytes)
            .map_err(|error| {
                ItemError::Payload(match error {
                    ClipboardFramingError::EmptyPayload => ClipboardPayloadError::Empty,
                    ClipboardFramingError::PayloadTooLarge
                    | ClipboardFramingError::ChunkEncoding => {
                        ClipboardPayloadError::Refused(ClipboardPolicyError::TooLarge {
                            bytes: length,
                            maximum: HARD_MAX_CLIPBOARD_BYTES,
                        })
                    }
                })
            })?
            .with_truncated(truncated);
        Ok(Self { transfer })
    }

    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.transfer.sequence()
    }

    #[must_use]
    pub fn kind(&self) -> ClipboardKind {
        self.transfer.kind().into()
    }

    /// The payload, borrowed, for a native write.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.transfer.bytes()
    }

    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.transfer.truncated()
    }

    /// The wire messages that carry this item, offer first; also for a link
    /// that does not preempt, such as a helper pipe.
    #[must_use]
    pub fn into_cursor(self) -> ClipboardCursor {
        self.transfer.into_cursor()
    }
}

/// A host copy a Deck has received, checked as [`ClipboardItem::checked`]
/// does, except that text marked truncated is accepted as the UTF-8 prefix it
/// is: a Pier never sends one ([`ItemError::TruncatedHostCopy`]), but the
/// 0.23.2 Windows Pier did, and a Deck keeps taking it.
///
/// It can be read and written to the Deck's clipboard, never sent: it has no
/// cursor, and its bytes only leave as a borrow. `Debug` prints metadata
/// only.
pub struct ReceivedHostItem {
    item: ClipboardItem,
}

impl ReceivedHostItem {
    /// A host image whose whole check already ran (as
    /// [`ClipboardItem::checked_png_with_dibv5`] for
    /// [`ClipboardFlow::HostToClient`]); never text, whose truncation rule
    /// differs.
    pub(crate) const fn from_checked(item: ClipboardItem) -> Self {
        Self { item }
    }

    /// Checks one host copy a Deck has received.
    ///
    /// # Errors
    ///
    /// As [`ClipboardItem::checked`] for [`ClipboardFlow::HostToClient`],
    /// without [`ItemError::TruncatedHostCopy`].
    pub fn checked(
        negotiation: ClipboardNegotiation,
        sequence: u64,
        kind: ClipboardKind,
        bytes: Vec<u8>,
        truncated: bool,
    ) -> Result<Self, ItemError> {
        ClipboardItem::check(
            negotiation,
            ClipboardFlow::HostToClient,
            sequence,
            kind,
            bytes,
            truncated,
            true,
        )
        .map(|item| Self { item })
    }

    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.item.sequence()
    }

    #[must_use]
    pub fn kind(&self) -> ClipboardKind {
        self.item.kind()
    }

    /// The payload, borrowed, for a native write.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.item.bytes()
    }

    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.item.truncated()
    }
}

impl Debug for ReceivedHostItem {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReceivedHostItem")
            .field("sequence", &self.sequence())
            .field("kind", &self.kind())
            .field("bytes", &self.bytes().len())
            .field("truncated", &self.truncated())
            .finish()
    }
}

impl Debug for ClipboardItem {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClipboardItem")
            .field("sequence", &self.sequence())
            .field("kind", &self.kind())
            .field("bytes", &self.bytes().len())
            .field("truncated", &self.truncated())
            .finish()
    }
}

/// What a [`ClipboardOutbox`] did with an offered item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// It is the pending item now; an older pending one was dropped.
    Accepted,
    /// Not newer than an item already accepted; it was dropped.
    Stale,
    /// The outbox is closed; it was dropped.
    Closed,
}

/// One scheduling turn of a [`ClipboardOutbox`].
pub enum Step {
    /// Send this message; it belongs to transfer `sequence`.
    Ready {
        sequence: u64,
        message: ClipboardWireMessage,
    },
    /// Nothing to send until a new item is offered.
    Idle,
    /// Closed: nothing will be sent again.
    Closed,
}

impl Debug for Step {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready { sequence, message } => formatter
                .debug_struct("Ready")
                .field("sequence", sequence)
                .field(
                    "message",
                    &match message {
                        ClipboardWireMessage::Offer(_) => "offer",
                        ClipboardWireMessage::Chunk(_) => "chunk",
                    },
                )
                .finish(),
            Self::Idle => formatter.write_str("Idle"),
            Self::Closed => formatter.write_str("Closed"),
        }
    }
}

/// The outbound clipboard writer: one active transfer and one replaceable
/// pending item.
///
/// Synchronous and lock-free by itself: a product wraps it in its own mutex
/// and wake-up, never holding that lock across a native call or an await.
#[derive(Default)]
pub struct ClipboardOutbox {
    pending: LatestClipboard<ClipboardItem>,
    active: Option<ClipboardCursor>,
    closed: bool,
}

/// Metadata only (sequence, kind, length, offset): never the payload.
impl Debug for ClipboardOutbox {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClipboardOutbox")
            .field("active", &self.active)
            .field("pending", &self.pending.pending_sequence())
            .field("replaced", &self.pending.replaced())
            .field("closed", &self.closed)
            .finish()
    }
}

impl ClipboardOutbox {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Offers an item; the newest sequence ever offered wins, and the
    /// previous pending item is dropped (and scrubbed).
    pub fn offer(&mut self, item: ClipboardItem) -> Admission {
        if self.closed {
            return Admission::Closed;
        }
        if self.pending.offer(item.sequence(), item) {
            Admission::Accepted
        } else {
            Admission::Stale
        }
    }

    /// The next wire message. A pending item newer than the active transfer
    /// replaces it first, so an older copy never sends another chunk.
    ///
    /// # Errors
    ///
    /// [`ClipboardFramingError`] when a chunk cannot be framed; that
    /// transfer is dropped and a pending item is kept.
    pub fn step(&mut self) -> Result<Step, ClipboardFramingError> {
        if self.closed {
            return Ok(Step::Closed);
        }
        loop {
            if self.pending.is_pending() {
                let pending_is_newer = self.active.as_ref().is_none_or(|active| {
                    self.pending
                        .pending_sequence()
                        .is_some_and(|sequence| sequence > active.transfer().sequence())
                });
                if pending_is_newer {
                    self.active = self.pending.take().map(|slot| slot.payload.into_cursor());
                }
            }
            let Some(active) = self.active.as_mut() else {
                return Ok(Step::Idle);
            };
            let sequence = active.transfer().sequence();
            match active.next_message() {
                Some(Ok(message)) => {
                    if active.finished() {
                        self.active = None;
                    }
                    return Ok(Step::Ready { sequence, message });
                }
                Some(Err(error)) => {
                    self.active = None;
                    return Err(error);
                }
                None => self.active = None,
            }
        }
    }

    /// Drops the rest of transfer `sequence` when it is the active one.
    /// A pending item, newer by construction, is kept.
    pub fn abandon(&mut self, sequence: u64) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.transfer().sequence() == sequence)
        {
            self.active = None;
            return true;
        }
        false
    }

    /// Drops the active and pending items now and refuses every later offer.
    pub fn close(&mut self) {
        self.closed = true;
        self.active = None;
        self.pending.clear();
    }

    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Whether [`Self::step`] would yield a message.
    #[must_use]
    pub const fn has_work(&self) -> bool {
        !self.closed && (self.active.is_some() || self.pending.is_pending())
    }

    /// Pending items replaced before they were sent.
    #[must_use]
    pub const fn replaced(&self) -> u64 {
        self.pending.replaced()
    }
}

/// A [`ClipboardOutbox`] behind a mutex, shared by a writer task and the
/// producers that offer to it on other threads. The lock is held for one
/// offer or one step only, never across a native call or an await.
///
/// [`SharedOutbox::next_step`] is the writer's wake-up: an accepted offer or
/// a close wakes the task waiting on it. It needs no async runtime, so every
/// product's writer awaits the same future.
#[derive(Debug, Default)]
pub struct SharedOutbox {
    state: std::sync::Mutex<SharedOutboxState>,
}

#[derive(Debug, Default)]
struct SharedOutboxState {
    outbox: ClipboardOutbox,
    writer: Option<std::task::Waker>,
}

impl SharedOutbox {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// [`ClipboardOutbox::offer`]; an accepted item wakes the writer.
    pub fn offer(&self, item: ClipboardItem) -> Admission {
        let (admission, writer) = {
            let mut state = self.lock();
            let admission = state.outbox.offer(item);
            let writer = if admission == Admission::Accepted {
                state.writer.take()
            } else {
                None
            };
            (admission, writer)
        };
        if let Some(writer) = writer {
            writer.wake();
        }
        admission
    }

    /// [`ClipboardOutbox::step`].
    ///
    /// # Errors
    ///
    /// As [`ClipboardOutbox::step`].
    pub fn step(&self) -> Result<Step, ClipboardFramingError> {
        self.lock().outbox.step()
    }

    /// The next message for the peer, waiting while the outbox is idle:
    /// `Some((sequence, message))`, or `None` once closed. One writer task
    /// awaits it at a time; a second would replace the first's wake-up.
    ///
    /// # Errors
    ///
    /// As [`ClipboardOutbox::step`].
    pub fn next_step(&self) -> NextStep<'_> {
        NextStep { outbox: self }
    }

    /// [`ClipboardOutbox::abandon`].
    pub fn abandon(&self, sequence: u64) -> bool {
        self.lock().outbox.abandon(sequence)
    }

    /// [`ClipboardOutbox::close`]; wakes the writer to see it.
    pub fn close(&self) {
        let writer = {
            let mut state = self.lock();
            state.outbox.close();
            state.writer.take()
        };
        if let Some(writer) = writer {
            writer.wake();
        }
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.lock().outbox.is_closed()
    }

    /// [`ClipboardOutbox::has_work`].
    #[must_use]
    pub fn has_work(&self) -> bool {
        self.lock().outbox.has_work()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SharedOutboxState> {
        // A panic while holding the lock leaves a consistent outbox: every
        // method leaves it in a valid state before returning.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The future of [`SharedOutbox::next_step`].
#[must_use = "a future does nothing unless awaited"]
#[derive(Debug)]
pub struct NextStep<'a> {
    outbox: &'a SharedOutbox,
}

impl std::future::Future for NextStep<'_> {
    type Output = Result<Option<(u64, ClipboardWireMessage)>, ClipboardFramingError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let mut state = self.outbox.lock();
        match state.outbox.step() {
            Err(error) => std::task::Poll::Ready(Err(error)),
            Ok(Step::Ready { sequence, message }) => {
                std::task::Poll::Ready(Ok(Some((sequence, message))))
            }
            Ok(Step::Closed) => std::task::Poll::Ready(Ok(None)),
            Ok(Step::Idle) => {
                // Registered under the lock an offer takes, so an offer
                // between this step and the wait cannot be missed.
                state.writer = Some(context.waker().clone());
                std::task::Poll::Pending
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use arcen_protocol::clipboard::ClipboardReassembler;

    use super::*;
    use crate::clipboard::{
        ClipboardContent, ClipboardDirection, ClipboardDirections, ClipboardPolicy,
        ClipboardRequest,
    };

    fn negotiation(policy: ClipboardPolicy) -> ClipboardNegotiation {
        ClipboardNegotiation::resolve(
            policy,
            true,
            ClipboardRequest {
                protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
                text: ClipboardDirections::both(),
                image: ClipboardDirections::both(),
            },
        )
        .unwrap()
    }

    fn both(max_bytes: usize) -> ClipboardNegotiation {
        negotiation(
            ClipboardPolicy::new(ClipboardDirection::Both, ClipboardContent::All, max_bytes)
                .unwrap(),
        )
    }

    fn text(sequence: u64, value: &str) -> ClipboardItem {
        ClipboardItem::checked(
            both(1024),
            ClipboardFlow::HostToClient,
            sequence,
            ClipboardKind::TextUtf8,
            value.as_bytes().to_vec(),
            false,
        )
        .unwrap()
    }

    fn sequence_of(step: &Step) -> Option<u64> {
        match step {
            Step::Ready { sequence, .. } => Some(*sequence),
            _ => None,
        }
    }

    #[test]
    fn admission_is_checked_before_anything_is_read() {
        let full = both(16);
        assert_eq!(
            admit_size(
                full,
                ClipboardFlow::ClientToHost,
                ClipboardKind::TextUtf8,
                16
            ),
            Ok(())
        );
        assert_eq!(
            admit_size(
                full,
                ClipboardFlow::ClientToHost,
                ClipboardKind::TextUtf8,
                17
            ),
            Err(ClipboardPayloadError::Refused(
                ClipboardPolicyError::TooLarge {
                    bytes: 17,
                    maximum: 16
                }
            ))
        );
        assert_eq!(
            admit_size(
                full,
                ClipboardFlow::ClientToHost,
                ClipboardKind::TextUtf8,
                0
            ),
            Err(ClipboardPayloadError::Empty)
        );

        // The host allows both ways; the Deck asked for text to the Pier only.
        let narrowed = ClipboardNegotiation::resolve(
            ClipboardPolicy::default(),
            true,
            ClipboardRequest {
                protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
                text: ClipboardDirections {
                    client_to_host: true,
                    host_to_client: false,
                },
                image: ClipboardDirections::default(),
            },
        )
        .unwrap();
        for (flow, kind) in [
            (ClipboardFlow::HostToClient, ClipboardKind::TextUtf8),
            (ClipboardFlow::ClientToHost, ClipboardKind::ImagePng),
            (ClipboardFlow::HostToClient, ClipboardKind::ImagePng),
        ] {
            assert_eq!(
                admit_size(narrowed, flow, kind, 1),
                Err(ClipboardPayloadError::Refused(
                    ClipboardPolicyError::ContentNotAllowed
                )),
                "{flow:?} {kind:?}"
            );
        }

        // A receive-only host refuses its own copies before any read.
        let receive_only = negotiation(
            ClipboardPolicy::new(
                ClipboardDirection::ClientToHost,
                ClipboardContent::All,
                1024,
            )
            .unwrap(),
        );
        assert_eq!(
            admit_size(
                receive_only,
                ClipboardFlow::HostToClient,
                ClipboardKind::TextUtf8,
                1
            ),
            Err(ClipboardPayloadError::Refused(
                ClipboardPolicyError::DirectionNotAllowed
            ))
        );
    }

    #[test]
    fn a_policy_literal_cannot_widen_the_hard_limit() {
        let wide = ClipboardNegotiation::resolve(
            ClipboardPolicy {
                direction: ClipboardDirection::Both,
                content: ClipboardContent::All,
                max_bytes: HARD_MAX_CLIPBOARD_BYTES + 1,
            },
            true,
            ClipboardRequest {
                protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
                text: ClipboardDirections::both(),
                image: ClipboardDirections::both(),
            },
        )
        .unwrap();
        assert_eq!(
            admit_size(
                wide,
                ClipboardFlow::ClientToHost,
                ClipboardKind::TextUtf8,
                1
            ),
            Err(ClipboardPayloadError::Refused(
                ClipboardPolicyError::InvalidMaximum {
                    max_bytes: HARD_MAX_CLIPBOARD_BYTES + 1
                }
            ))
        );
    }

    #[test]
    fn an_item_is_the_whole_check_and_says_why_not() {
        let negotiation = both(8);
        let item = |sequence, kind, bytes: &[u8], truncated| {
            ClipboardItem::checked(
                negotiation,
                ClipboardFlow::ClientToHost,
                sequence,
                kind,
                bytes.to_vec(),
                truncated,
            )
            .map(|item| (item.sequence(), item.bytes().to_vec(), item.truncated()))
        };
        assert_eq!(
            item(3, ClipboardKind::TextUtf8, b"exactly8", true),
            Ok((3, b"exactly8".to_vec(), true))
        );
        assert_eq!(
            item(0, ClipboardKind::TextUtf8, b"a", false),
            Err(ItemError::ZeroSequence)
        );
        // Truncation is directional: a host copy is refused whole, never
        // sent as a prefix.
        assert_eq!(
            ClipboardItem::checked(
                negotiation,
                ClipboardFlow::HostToClient,
                3,
                ClipboardKind::TextUtf8,
                b"exactly8".to_vec(),
                true,
            )
            .map(|item| item.sequence()),
            Err(ItemError::TruncatedHostCopy)
        );
        assert_eq!(ItemError::TruncatedHostCopy.token(), "truncated_host_copy");
        // A Deck still takes the prefix a 0.23.2 Windows Pier sent, UTF-8
        // checked, and nothing else a Pier may not send. A received item has
        // no cursor, so it can never be sent on.
        let received = |kind, bytes: &[u8], truncated| {
            ReceivedHostItem::checked(negotiation, 3, kind, bytes.to_vec(), truncated)
                .map(|item| (item.bytes().to_vec(), item.truncated()))
        };
        assert_eq!(
            received(ClipboardKind::TextUtf8, b"exactly8", true),
            Ok((b"exactly8".to_vec(), true))
        );
        assert_eq!(
            received(ClipboardKind::TextUtf8, b"\xe6\xbc", true),
            Err(ItemError::Payload(ClipboardPayloadError::Malformed))
        );
        assert_eq!(
            received(ClipboardKind::ImagePng, b"a", true),
            Err(ItemError::InvalidTruncation)
        );
        assert!(matches!(
            received(ClipboardKind::TextUtf8, b"nine byte", true),
            Err(ItemError::Payload(ClipboardPayloadError::Refused(_)))
        ));
        assert_eq!(
            item(1, ClipboardKind::ImagePng, b"a", true),
            Err(ItemError::InvalidTruncation)
        );
        assert_eq!(
            item(1, ClipboardKind::TextUtf8, b"", false),
            Err(ItemError::Payload(ClipboardPayloadError::Empty))
        );
        assert_eq!(
            item(1, ClipboardKind::TextUtf8, b"nine byte", false),
            Err(ItemError::Payload(ClipboardPayloadError::Refused(
                ClipboardPolicyError::TooLarge {
                    bytes: 9,
                    maximum: 8
                }
            )))
        );
        // A UTF-8 sequence cut in half is malformed, not shortened.
        assert_eq!(
            item(1, ClipboardKind::TextUtf8, &"é".as_bytes()[..1], false),
            Err(ItemError::Payload(ClipboardPayloadError::Malformed))
        );
        assert_eq!(
            item(1, ClipboardKind::ImagePng, b"not png", false),
            Err(ItemError::Payload(ClipboardPayloadError::Malformed))
        );
        assert_eq!(
            ItemError::Payload(ClipboardPayloadError::Malformed).token(),
            "malformed"
        );
    }

    #[test]
    fn an_item_and_a_step_never_print_the_payload() {
        let item = text(4, "hunter2");
        let printed = format!("{item:?}");
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(printed.contains("bytes: 7"), "{printed}");
        let received = ReceivedHostItem::checked(
            both(1024),
            5,
            ClipboardKind::TextUtf8,
            b"hunter2".to_vec(),
            true,
        )
        .unwrap();
        let printed = format!("{received:?}");
        assert!(!printed.contains("hunter2"), "{printed}");
        assert!(printed.contains("bytes: 7"), "{printed}");
        let mut outbox = ClipboardOutbox::new();
        assert_eq!(outbox.offer(item), Admission::Accepted);
        let offer = outbox.step().unwrap();
        let chunk = outbox.step().unwrap();
        for step in [offer, chunk] {
            let printed = format!("{step:?}");
            assert!(!printed.contains("hunter2"), "{printed}");
            assert!(!printed.contains("104,"), "{printed}");
        }
    }

    #[test]
    fn an_outbox_with_work_never_prints_the_payload() {
        let secret = "correct horse battery staple";
        let mut outbox = ClipboardOutbox::new();
        assert_eq!(outbox.offer(text(1, secret)), Admission::Accepted);
        assert!(matches!(outbox.step().unwrap(), Step::Ready { .. }));
        assert_eq!(outbox.offer(text(2, secret)), Admission::Accepted);
        // An active transfer, part sent, and a pending item.
        let printed = format!("{outbox:?} {outbox:#?}");
        assert!(!printed.contains("horse"), "{printed}");
        // Nor the bytes as numbers: 'c', 'o', 'r', 'r'.
        assert!(!printed.contains("99, 111, 114"), "{printed}");
        assert!(printed.contains("sequence: 1"), "{printed}");
        assert!(printed.contains("pending: Some(2)"), "{printed}");
    }

    #[test]
    fn the_newest_copy_preempts_one_in_progress_at_the_next_step() {
        let big = "x".repeat(arcen_protocol::wire::CLIPBOARD_CHUNK_PAYLOAD_BYTES + 1);
        let negotiation = both(HARD_MAX_CLIPBOARD_BYTES);
        let item = |sequence: u64, value: &str| {
            ClipboardItem::checked(
                negotiation,
                ClipboardFlow::HostToClient,
                sequence,
                ClipboardKind::TextUtf8,
                value.as_bytes().to_vec(),
                false,
            )
            .unwrap()
        };
        let mut outbox = ClipboardOutbox::new();
        assert_eq!(outbox.offer(item(1, &big)), Admission::Accepted);
        let first = outbox.step().unwrap();
        assert!(matches!(
            first,
            Step::Ready {
                sequence: 1,
                message: ClipboardWireMessage::Offer(_)
            }
        ));
        // 1 is active (one chunk sent of two); 2 arrives, then 3 replaces 2.
        assert!(matches!(
            outbox.step().unwrap(),
            Step::Ready {
                sequence: 1,
                message: ClipboardWireMessage::Chunk(_)
            }
        ));
        assert_eq!(outbox.offer(item(2, "two")), Admission::Accepted);
        assert_eq!(outbox.offer(item(3, "three")), Admission::Accepted);
        assert_eq!(outbox.replaced(), 1);
        // The next step is 3's offer: never another chunk of 1, never 2.
        assert!(matches!(
            outbox.step().unwrap(),
            Step::Ready {
                sequence: 3,
                message: ClipboardWireMessage::Offer(_)
            }
        ));
        assert!(matches!(
            outbox.step().unwrap(),
            Step::Ready {
                sequence: 3,
                message: ClipboardWireMessage::Chunk(_)
            }
        ));
        assert!(matches!(outbox.step().unwrap(), Step::Idle));
        assert!(!outbox.has_work());
        // Older than the newest ever accepted, after take and finish.
        assert_eq!(outbox.offer(item(2, "late")), Admission::Stale);
        assert_eq!(outbox.offer(item(3, "again")), Admission::Stale);
        assert_eq!(outbox.offer(item(u64::MAX, "last")), Admission::Accepted);
        assert_eq!(outbox.offer(item(u64::MAX, "wrap")), Admission::Stale);
    }

    #[test]
    fn abandon_drops_only_the_named_active_transfer() {
        let mut outbox = ClipboardOutbox::new();
        assert_eq!(outbox.offer(text(5, "five")), Admission::Accepted);
        assert_eq!(sequence_of(&outbox.step().unwrap()), Some(5));
        assert_eq!(outbox.offer(text(6, "six")), Admission::Accepted);
        // A late notice for an older transfer, and one for the pending item,
        // change nothing.
        assert!(!outbox.abandon(4));
        assert!(!outbox.abandon(6));
        assert!(outbox.abandon(5));
        assert!(!outbox.abandon(5));
        assert_eq!(sequence_of(&outbox.step().unwrap()), Some(6));
    }

    #[test]
    fn close_drops_both_items_now_and_refuses_later_offers() {
        let mut outbox = ClipboardOutbox::new();
        assert!(matches!(outbox.step().unwrap(), Step::Idle));
        assert_eq!(outbox.offer(text(1, "one")), Admission::Accepted);
        assert_eq!(sequence_of(&outbox.step().unwrap()), Some(1));
        assert_eq!(outbox.offer(text(2, "two")), Admission::Accepted);
        assert!(outbox.has_work());
        outbox.close();
        assert!(outbox.is_closed());
        assert!(!outbox.has_work());
        assert!(matches!(outbox.step().unwrap(), Step::Closed));
        assert_eq!(outbox.offer(text(3, "three")), Admission::Closed);
    }

    #[test]
    fn a_reassembler_accepts_exactly_what_the_outbox_sends() {
        let payload: Vec<u8> = (0..(2 * arcen_protocol::wire::CLIPBOARD_CHUNK_PAYLOAD_BYTES + 7))
            .map(|index| b'a' + u8::try_from(index % 26).unwrap())
            .collect();
        let item = ClipboardItem::checked(
            both(HARD_MAX_CLIPBOARD_BYTES),
            ClipboardFlow::HostToClient,
            9,
            ClipboardKind::TextUtf8,
            payload.clone(),
            false,
        )
        .unwrap();
        let mut outbox = ClipboardOutbox::new();
        assert_eq!(outbox.offer(item), Admission::Accepted);
        let mut reassembler = ClipboardReassembler::new(HARD_MAX_CLIPBOARD_BYTES).unwrap();
        let mut completed = None;
        let mut steps = 0;
        loop {
            match outbox.step().unwrap() {
                Step::Ready {
                    message: ClipboardWireMessage::Offer(offer),
                    ..
                } => reassembler.begin(offer).unwrap(),
                Step::Ready {
                    message: ClipboardWireMessage::Chunk(frame),
                    ..
                } => {
                    // Every chunk fits one bulk-lane record.
                    assert!(frame.len() <= arcen_protocol::wire::CHUNK_BYTES);
                    let (header, chunk) =
                        arcen_protocol::wire::decode_clipboard_chunk(&frame).unwrap();
                    if let Some(done) = reassembler.push(header, chunk).unwrap() {
                        completed = Some(done);
                    }
                }
                Step::Idle => break,
                Step::Closed => unreachable!(),
            }
            steps += 1;
        }
        assert_eq!(steps, 4, "one offer and three chunks, one per step");
        assert_eq!(completed.unwrap().take_bytes(), payload);
    }

    #[derive(Default)]
    struct CountingWaker(std::sync::atomic::AtomicUsize);

    impl std::task::Wake for CountingWaker {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn the_writer_waits_while_idle_and_an_offer_or_close_wakes_it() {
        use std::future::Future;
        use std::task::{Context, Poll};

        let counter = std::sync::Arc::new(CountingWaker::default());
        let waker = std::task::Waker::from(counter.clone());
        let mut context = Context::from_waker(&waker);
        let wakes = || counter.0.load(std::sync::atomic::Ordering::SeqCst);
        let outbox = SharedOutbox::new();

        let mut next = std::pin::pin!(outbox.next_step());
        assert!(next.as_mut().poll(&mut context).is_pending());
        assert_eq!(outbox.offer(text(1, "one")), Admission::Accepted);
        assert_eq!(wakes(), 1, "an accepted offer wakes the waiting writer");
        match next.as_mut().poll(&mut context) {
            Poll::Ready(Ok(Some((1, ClipboardWireMessage::Offer(_))))) => {}
            other => panic!("expected the offer of item 1, got {other:?}"),
        }
        let mut chunk = std::pin::pin!(outbox.next_step());
        assert!(matches!(
            chunk.as_mut().poll(&mut context),
            Poll::Ready(Ok(Some((1, ClipboardWireMessage::Chunk(_)))))
        ));

        let mut idle = std::pin::pin!(outbox.next_step());
        assert!(idle.as_mut().poll(&mut context).is_pending());
        outbox.close();
        assert_eq!(wakes(), 2, "a close wakes the waiting writer");
        assert!(matches!(
            idle.as_mut().poll(&mut context),
            Poll::Ready(Ok(None))
        ));
        assert_eq!(outbox.offer(text(2, "two")), Admission::Closed);
        assert_eq!(wakes(), 2, "a refused offer wakes nobody");
    }
}
