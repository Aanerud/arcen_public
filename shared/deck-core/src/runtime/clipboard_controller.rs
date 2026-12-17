// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Deck's clipboard controller, behind [`PlatformClipboard`].
//!
//! Every Deck's clipboard controller (the macOS Deck's former own copy,
//! with the pasteboard calls replaced by the seam): one controller per
//! negotiated transport generation, a fresh echo token per generation, at
//! most one poll every 250 ms, the latest host item validated (policy size,
//! UTF-8, PNG limits) and written with Arcen's origin marker, and local
//! changes sent unless they carry this generation's marker. The controller
//! runs on the clipboard's own thread (macOS main thread, the Windows
//! clipboard window's thread); an image's PNG decode, either way, runs on a
//! shared clipboard checker instead (#716).

use std::time::{Duration, Instant};

use arcen_media::clipboard::check::{Admitted, ClipboardChecker};
use arcen_media::clipboard::{
    ClipboardFlow, ClipboardKind, ClipboardNegotiation, ClipboardPolicy, EchoMarker,
    EchoSuppressor, EchoToken,
};
use arcen_protocol::messages::ClipboardContentKind;

use crate::DeckServices;
use crate::clipboard::PlatformClipboard;
use crate::runtime::clipboard_session::{ClipboardItem, ClipboardSession};

/// How often the local clipboard is polled for changes.
pub const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// How many polls one change is looked at again while another process
/// holds the clipboard (about two seconds) before it is given up.
pub const BLOCKED_READ_RETRIES: u8 = 8;

/// How many polls in a row may drop a read the change token moved under
/// (about two seconds) before the controller looks less often. Such a read
/// is never sent, however long the clipboard keeps moving: it may mix two
/// copies (R3-05). An owner's delay-rendered or synthesized formats, which
/// move the Windows sequence as the Deck's own read renders them, are
/// already on the clipboard for the next read, which then holds still.
pub const RACED_READ_RETRIES: u8 = 8;

/// How many times the gap between looks doubles past
/// [`RACED_READ_RETRIES`] raced reads: at most one read every
/// `POLL_INTERVAL * 8` (two seconds) of a clipboard that keeps moving.
const RACED_READ_BACKOFF_DOUBLINGS: u8 = 3;

/// What a local clipboard change offers the Pier.
struct Observation {
    kind: ClipboardContentKind,
    bytes: Vec<u8>,
    truncated: bool,
}

/// Clipboard-thread controller that polls only for an enabled, negotiated
/// transport generation.
pub struct ClipboardController {
    generation: Option<u64>,
    session: Option<ClipboardSession>,
    next_sequence: u64,
    last_poll: Option<Instant>,
    suppressor: Option<EchoSuppressor>,
    clipboard: Option<Box<dyn PlatformClipboard>>,
    last_token: u64,
    blocked_retries: u8,
    raced_retries: u8,
    /// A local image's whole check (a PNG decode), off the clipboard's
    /// thread (#716); one per generation, started with its first image.
    outbound_images: Option<ClipboardChecker<ClipboardItem>>,
    /// The sequence and change token of the image on the checker whose
    /// refusal may still try the platform's alternative image; cleared once
    /// that is tried.
    image_alternative: Option<(u64, u64)>,
}

impl std::fmt::Debug for ClipboardController {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClipboardController")
            .field("generation", &self.generation)
            .field("next_sequence", &self.next_sequence)
            .field("open", &self.clipboard.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for ClipboardController {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardController {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            generation: None,
            session: None,
            next_sequence: 1,
            last_poll: None,
            suppressor: None,
            clipboard: None,
            last_token: 0,
            blocked_retries: 0,
            raced_retries: 0,
            outbound_images: None,
            image_alternative: None,
        }
    }

    /// Binds the controller to `session` for transport `generation`. A new
    /// generation starts with a fresh echo token and sequence numbers.
    pub fn attach(&mut self, generation: u64, session: ClipboardSession) {
        if self.generation == Some(generation) {
            self.session = Some(session);
            return;
        }
        self.detach();
        let mut token = [0u8; 16];
        if getrandom::getrandom(&mut token).is_err() {
            return;
        }
        self.generation = Some(generation);
        self.session = Some(session);
        self.suppressor = Some(EchoSuppressor::new(EchoToken(token)));
    }

    /// Unbinds the controller and drops the platform clipboard.
    pub fn detach(&mut self) {
        if let Some(session) = self.session.take() {
            session.clear();
        }
        self.generation = None;
        self.next_sequence = 1;
        self.last_poll = None;
        self.suppressor = None;
        self.clipboard = None;
        self.blocked_retries = 0;
        self.raced_retries = 0;
        // A local image still waiting for its check is not sent.
        self.outbound_images = None;
        self.image_alternative = None;
    }

    /// Applies the latest inbound item and polls at most once every
    /// [`POLL_INTERVAL`]. Call on the clipboard's thread; the platform
    /// clipboard is opened through `services` on first use.
    pub fn sync(&mut self, now: Instant, services: &dyn DeckServices) {
        self.sync_with(now, || services.open_clipboard());
    }

    /// [`Self::sync`] with an explicit opener (tests, tools).
    pub fn sync_with(
        &mut self,
        now: Instant,
        open: impl FnOnce() -> Option<Box<dyn PlatformClipboard>>,
    ) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let Some(negotiation) = session.negotiation() else {
            // No policy, or one that carries nothing: no clipboard is open.
            self.clipboard = None;
            return;
        };
        if self.clipboard.is_none() {
            let Some(mut clipboard) = open() else {
                return;
            };
            // What was on the clipboard before the session is not sent.
            self.last_token = clipboard.change_token();
            session.set_image_bitmaps(clipboard.wants_image_bitmap());
            self.clipboard = Some(clipboard);
        }
        self.apply_inbound(&session);
        self.send_checked_images(&session);
        if self
            .last_poll
            .is_some_and(|last| now.saturating_duration_since(last) < self.poll_interval())
        {
            return;
        }
        self.last_poll = Some(now);
        self.poll_outbound(&session, negotiation);
    }

    /// Writes the newest host item, which passed the shared whole check
    /// (`ReceivedHostItem::checked`: text when it arrived, an image on the
    /// session's image checker), with this generation's origin marker.
    fn apply_inbound(&mut self, session: &ClipboardSession) {
        session.collect_checked_inbound();
        let Some(prepared) = session.take_inbound_prepared() else {
            return;
        };
        let item = prepared.item();
        let Some(suppressor) = self.suppressor.as_mut() else {
            return;
        };
        let before = *suppressor;
        let Some(marker) = suppressor.mark_injected(item.sequence()) else {
            return;
        };
        let kind = ClipboardContentKind::from(item.kind());
        // The write moves the change token like any copy; the next poll
        // reads the marker back and drops it. The token is not sampled
        // here: a local copy landing just after the write would take that
        // sample and never be sent.
        let written = self.clipboard.as_mut().is_some_and(|clipboard| {
            clipboard.write_prepared(&marker.encode(), kind, item.bytes(), prepared.dib())
        });
        if !written {
            // The marker or the primary payload did not land (an auxiliary
            // format's failure still counts as written,
            // `PlatformClipboard::write`): the clipboard still holds the
            // previous host item, unpolled perhaps: keep suppressing that
            // one, or it would go back to the Pier as a local copy.
            self.suppressor = Some(before);
        }
    }

    /// [`POLL_INTERVAL`], or, once more than [`RACED_READ_RETRIES`] reads
    /// in a row raced a moving clipboard, a gap that doubles with each
    /// further raced read up to [`RACED_READ_BACKOFF_DOUBLINGS`] times. The
    /// frequency of the retries is bounded, never the consistency check: a
    /// clipboard that settles is sent at the next look, at most two seconds
    /// later.
    fn poll_interval(&self) -> Duration {
        let doublings = self
            .raced_retries
            .saturating_sub(RACED_READ_RETRIES)
            .min(RACED_READ_BACKOFF_DOUBLINGS);
        POLL_INTERVAL.saturating_mul(1_u32 << doublings)
    }

    fn poll_outbound(&mut self, session: &ClipboardSession, negotiation: ClipboardNegotiation) {
        if !negotiation.allows(ClipboardFlow::ClientToHost, ClipboardKind::TextUtf8)
            && !negotiation.allows(ClipboardFlow::ClientToHost, ClipboardKind::ImagePng)
        {
            return;
        }
        let Some(observation) = self.observe(negotiation) else {
            return;
        };
        let sequence = self.next_sequence;
        let Some(next) = sequence.checked_add(1) else {
            self.detach();
            return;
        };
        self.next_sequence = next;
        let kind: ClipboardKind = observation.kind.into();
        let queued = match kind {
            // Text is checked here: a UTF-8 scan.
            ClipboardKind::TextUtf8 => ClipboardItem::checked(
                negotiation,
                ClipboardFlow::ClientToHost,
                sequence,
                kind,
                observation.bytes,
                observation.truncated,
            )
            .map(|item| {
                let _ = session.queue_outbound(item);
            }),
            // An image only passes the cheap checks on this thread; its
            // one PNG decode runs on the generation's image checker, and
            // the next sync sends it (`send_checked_images`).
            ClipboardKind::ImagePng => Admitted::admit(
                negotiation,
                ClipboardFlow::ClientToHost,
                sequence,
                kind,
                observation.bytes,
                observation.truncated,
            )
            .map(|admitted| {
                if self.outbound_images.is_none() {
                    self.outbound_images = ClipboardChecker::start().ok();
                }
                if let Some(checker) = self.outbound_images.as_ref()
                    && checker.submit(admitted)
                {
                    self.image_alternative = Some((sequence, self.last_token));
                }
            }),
        };
        if let Err(error) = queued {
            Self::not_sent(sequence, error);
        }
    }

    /// Sends a local image its checker has passed; a newer copy already
    /// queued wins over it in the outbox.
    fn send_checked_images(&mut self, session: &ClipboardSession) {
        let Some(checked) = self
            .outbound_images
            .as_ref()
            .and_then(ClipboardChecker::try_next)
        else {
            return;
        };
        match checked {
            Ok(item) => {
                let _ = session.queue_outbound(item);
            }
            Err(refused) => {
                if !self.try_image_alternative(session, refused.sequence) {
                    Self::not_sent(refused.sequence, refused.error);
                }
            }
        }
    }

    /// After the checker refused image `sequence`, checks the platform's
    /// alternative image (the macOS TIFF) once, on the same checker, but only
    /// while the clipboard still has the change that image came from: a
    /// newer copy wins. Whether one was submitted.
    fn try_image_alternative(&mut self, session: &ClipboardSession, sequence: u64) -> bool {
        let Some((_, token)) = self
            .image_alternative
            .take_if(|(refused_sequence, _)| *refused_sequence == sequence)
        else {
            return false;
        };
        let (Some(negotiation), Some(clipboard), Some(checker)) = (
            session.negotiation(),
            self.clipboard.as_mut(),
            self.outbound_images.as_ref(),
        ) else {
            return false;
        };
        if clipboard.change_token() != token {
            return false;
        }
        let max_bytes = negotiation.policy().max_bytes;
        let Some(bytes) = clipboard
            .read_png_alternative(max_bytes)
            .filter(|bytes| !bytes.is_empty() && bytes.len() <= max_bytes)
        else {
            return false;
        };
        // A copy that landed during the read: these bytes may be its.
        if clipboard.change_token() != token {
            return false;
        }
        // The checker takes only a sequence above the last one it was given.
        let Some(next) = self.next_sequence.checked_add(1) else {
            return false;
        };
        let alternative = self.next_sequence;
        let Ok(admitted) = Admitted::admit(
            negotiation,
            ClipboardFlow::ClientToHost,
            alternative,
            ClipboardKind::ImagePng,
            bytes,
            false,
        ) else {
            return false;
        };
        self.next_sequence = next;
        checker.submit(admitted)
    }

    fn not_sent(sequence: u64, error: arcen_media::clipboard::relay::ItemError) {
        tracing::debug!(
            target: crate::log_target::SESSION,
            sequence,
            reason = error.token(),
            "local clipboard change not sent"
        );
    }

    /// The local clipboard's contents when they changed since the last
    /// look: text first, then an image (PNG, or the platform's native image
    /// converted), as the macOS Deck reads its pasteboard.
    fn observe(&mut self, negotiation: ClipboardNegotiation) -> Option<Observation> {
        let clipboard = self.clipboard.as_mut()?;
        let token = clipboard.change_token();
        if token == self.last_token {
            return None;
        }
        let previous = std::mem::replace(&mut self.last_token, token);
        let _ = clipboard.take_read_blocked();
        let observation = Self::read_change(clipboard.as_mut(), negotiation, self.suppressor);
        if clipboard.take_read_blocked() {
            // Never send a half-read change (a missing marker would echo):
            // look again at the next poll, for a while.
            if self.blocked_retries < BLOCKED_READ_RETRIES {
                self.blocked_retries += 1;
                self.last_token = previous;
            } else {
                // Given up on this change: a raced backoff must not outlive
                // it, or the next clean copy waits up to the 2 s cap.
                self.blocked_retries = 0;
                self.raced_retries = 0;
            }
            return None;
        }
        self.blocked_retries = 0;
        if clipboard.change_token() != token {
            // Another copy landed while this one was read (between the
            // marker and the text, say): the read may mix the two, so it is
            // never sent. The newer token differs from `last_token`, so a
            // later poll reads it whole; an owner's delay-rendered format,
            // rendered by this read, is already on the clipboard for it.
            // A clipboard that keeps moving is looked at less often
            // (`poll_interval`), never read as it is.
            self.raced_retries = self.raced_retries.saturating_add(1);
            return None;
        }
        self.raced_retries = 0;
        observation
    }

    fn read_change(
        clipboard: &mut dyn PlatformClipboard,
        negotiation: ClipboardNegotiation,
        suppressor: Option<EchoSuppressor>,
    ) -> Option<Observation> {
        let policy: ClipboardPolicy = negotiation.policy();
        let marker = clipboard
            .read_origin_marker()
            .and_then(|bytes| EchoMarker::decode(&bytes));
        if marker.is_some_and(|marker| {
            suppressor.is_some_and(|suppressor| suppressor.should_suppress(marker))
        }) {
            // The host item this controller wrote, read back: not sent, and
            // its payload is not read.
            return None;
        }
        if negotiation.allows(ClipboardFlow::ClientToHost, ClipboardKind::TextUtf8)
            && let Some(text) = clipboard.read_text()
        {
            let prepared = policy.prepare_text(ClipboardFlow::ClientToHost, &text);
            if !prepared.text.is_empty() {
                return Some(Observation {
                    kind: ClipboardContentKind::TextUtf8,
                    bytes: prepared.text.as_bytes().to_vec(),
                    truncated: prepared.truncated,
                });
            }
        }
        if !negotiation.allows(ClipboardFlow::ClientToHost, ClipboardKind::ImagePng) {
            return None;
        }
        // Not decoded here: the image checker proves it, once, off this
        // thread.
        let bytes = clipboard.read_png(policy.max_bytes)?;
        if bytes.is_empty() || bytes.len() > policy.max_bytes {
            return None;
        }
        Some(Observation {
            kind: ClipboardContentKind::ImagePng,
            bytes,
            truncated: false,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::cell::RefCell;
    use std::rc::Rc;

    use arcen_protocol::messages::{
        CLIPBOARD_PROTOCOL_VERSION, ClipboardContentMsg, ClipboardDirectionMsg, ClipboardPolicyMsg,
    };
    use zeroize::Zeroizing;

    use super::*;
    use crate::runtime::clipboard_session::ReceivedHostItem;
    use crate::runtime::clipboard_session::tests::take_outbound;

    #[expect(
        clippy::struct_excessive_bools,
        reason = "The fake models independent clipboard behaviors exercised by different tests"
    )]
    #[derive(Default)]
    struct FakeState {
        token: u64,
        marker: Option<Vec<u8>>,
        text: Option<String>,
        png: Option<Vec<u8>>,
        /// The image behind `png` (the macOS TIFF), as a PNG.
        alternative: Option<Vec<u8>>,
        alternative_reads: u32,
        writes: Vec<(ClipboardContentKind, Vec<u8>)>,
        blocked_reads: u32,
        read_blocked: bool,
        /// Writes an image as a bitmap (the Windows Deck).
        wants_bitmap: bool,
        /// The bitmap each write was handed.
        bitmaps: Vec<Option<Vec<u8>>>,
        /// Copied by another application during the next text or
        /// alternative read, after that read saw the older contents.
        copy_during_read: Option<String>,
        /// Copied by another application right after the next write.
        copy_after_write: Option<String>,
        /// Every text read moves the token (a clipboard that keeps moving).
        moves_on_every_read: bool,
        /// The next write fails and changes nothing (Windows: another
        /// process held the clipboard).
        fail_next_write: bool,
    }

    impl FakeState {
        fn copy_text(&mut self, text: &str) {
            self.token += 1;
            self.marker = None;
            self.text = Some(text.to_owned());
            self.png = None;
        }
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<FakeState>>);

    impl PlatformClipboard for Fake {
        fn change_token(&mut self) -> u64 {
            self.0.borrow().token
        }

        fn read_origin_marker(&mut self) -> Option<Vec<u8>> {
            self.0.borrow().marker.clone()
        }

        fn read_text(&mut self) -> Option<Zeroizing<String>> {
            let mut state = self.0.borrow_mut();
            if state.blocked_reads > 0 {
                state.blocked_reads -= 1;
                state.read_blocked = true;
                return None;
            }
            let read = state.text.clone().map(Zeroizing::new);
            if let Some(newer) = state.copy_during_read.take() {
                state.copy_text(&newer);
            }
            if state.moves_on_every_read {
                state.token += 1;
            }
            read
        }

        fn take_read_blocked(&mut self) -> bool {
            std::mem::take(&mut self.0.borrow_mut().read_blocked)
        }

        fn read_png(&mut self, max_encoded_bytes: usize) -> Option<Vec<u8>> {
            self.0
                .borrow()
                .png
                .clone()
                .filter(|png| png.len() <= max_encoded_bytes)
        }

        fn read_png_alternative(&mut self, max_encoded_bytes: usize) -> Option<Vec<u8>> {
            let mut state = self.0.borrow_mut();
            state.alternative_reads += 1;
            let read = state
                .alternative
                .clone()
                .filter(|png| png.len() <= max_encoded_bytes);
            if let Some(newer) = state.copy_during_read.take() {
                state.copy_text(&newer);
            }
            read
        }

        fn write(
            &mut self,
            origin_marker: &[u8],
            kind: ClipboardContentKind,
            bytes: &[u8],
        ) -> bool {
            let mut state = self.0.borrow_mut();
            state.token += 1;
            state.marker = Some(origin_marker.to_vec());
            state.text = (kind == ClipboardContentKind::TextUtf8)
                .then(|| String::from_utf8(bytes.to_vec()).expect("utf-8"));
            state.png = (kind == ClipboardContentKind::ImagePng).then(|| bytes.to_vec());
            state.writes.push((kind, bytes.to_vec()));
            if let Some(newer) = state.copy_after_write.take() {
                state.copy_text(&newer);
            }
            true
        }

        fn wants_image_bitmap(&self) -> bool {
            self.0.borrow().wants_bitmap
        }

        fn write_prepared(
            &mut self,
            origin_marker: &[u8],
            kind: ClipboardContentKind,
            bytes: &[u8],
            bitmap: Option<&[u8]>,
        ) -> bool {
            if std::mem::take(&mut self.0.borrow_mut().fail_next_write) {
                return false;
            }
            self.0.borrow_mut().bitmaps.push(bitmap.map(<[u8]>::to_vec));
            self.write(origin_marker, kind, bytes)
        }
    }

    fn policy(direction: ClipboardDirectionMsg, max_bytes: u32) -> ClipboardPolicyMsg {
        ClipboardPolicyMsg {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            direction,
            content: ClipboardContentMsg::All,
            max_bytes,
        }
    }

    fn attached(
        fake: &Fake,
        direction: ClipboardDirectionMsg,
    ) -> (ClipboardController, ClipboardSession, Instant) {
        let session = ClipboardSession::new();
        session.set_policy(Some(policy(direction, 1024)));
        let mut controller = ClipboardController::new();
        controller.attach(1, session.clone());
        let start = Instant::now();
        let opener = fake.clone();
        controller.sync_with(start, move || Some(Box::new(opener)));
        (controller, session, start)
    }

    fn sync(controller: &mut ClipboardController, fake: &Fake, at: Instant) {
        let opener = fake.clone();
        controller.sync_with(at, move || Some(Box::new(opener)));
    }

    #[test]
    fn contents_from_before_the_session_are_not_sent() {
        let fake = Fake::default();
        fake.0.borrow_mut().copy_text("before");
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert!(take_outbound(&session).is_none());
    }

    #[test]
    fn a_local_copy_is_sent_once_with_rising_sequences() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        fake.0.borrow_mut().copy_text("first");
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert_eq!(take_outbound(&session), Some((1, b"first".to_vec())));
        sync(&mut controller, &fake, start + POLL_INTERVAL * 2);
        assert!(take_outbound(&session).is_none(), "unchanged clipboard");
        fake.0.borrow_mut().copy_text("second");
        sync(&mut controller, &fake, start + POLL_INTERVAL * 3);
        assert_eq!(take_outbound(&session).expect("second").0, 2);
    }

    #[test]
    fn polls_are_rate_limited() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        fake.0.borrow_mut().copy_text("soon");
        sync(&mut controller, &fake, start + Duration::from_millis(100));
        assert!(take_outbound(&session).is_none());
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert!(take_outbound(&session).is_some());
    }

    #[test]
    fn host_items_are_written_with_the_marker_and_never_echoed() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        assert!(
            session.queue_inbound(
                ReceivedHostItem::checked(
                    session.negotiation().expect("negotiation"),
                    9,
                    ClipboardKind::TextUtf8,
                    b"from host".to_vec(),
                    false
                )
                .expect("item")
            )
        );
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert_eq!(
            fake.0.borrow().writes,
            vec![(ClipboardContentKind::TextUtf8, b"from host".to_vec())]
        );
        let marker = EchoMarker::decode(fake.0.borrow().marker.as_deref().expect("marker"))
            .expect("decodes");
        assert_eq!(marker.sequence, 9);
        // Even a clipboard that reports our write as a change does not echo.
        fake.0.borrow_mut().token += 1;
        sync(&mut controller, &fake, start + POLL_INTERVAL * 2);
        assert!(take_outbound(&session).is_none());
    }

    #[test]
    fn another_generations_marker_is_sent() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        let earlier = EchoMarker {
            token: EchoToken([1; 16]),
            sequence: 1,
        };
        {
            let mut clipboard = fake.0.borrow_mut();
            clipboard.copy_text("copied in an earlier session");
            clipboard.marker = Some(earlier.encode().to_vec());
        }
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert!(take_outbound(&session).is_some());
    }

    #[test]
    fn a_change_read_while_another_process_holds_the_clipboard_is_read_again() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        {
            let mut clipboard = fake.0.borrow_mut();
            clipboard.copy_text("busy");
            clipboard.blocked_reads = 2;
        }
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        sync(&mut controller, &fake, start + POLL_INTERVAL * 2);
        assert!(take_outbound(&session).is_none());
        sync(&mut controller, &fake, start + POLL_INTERVAL * 3);
        assert_eq!(take_outbound(&session).expect("read again").1, b"busy");
    }

    #[test]
    fn a_clipboard_that_stays_held_is_given_up() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        {
            let mut clipboard = fake.0.borrow_mut();
            clipboard.copy_text("held");
            clipboard.blocked_reads = u32::MAX;
        }
        let polls = u32::from(BLOCKED_READ_RETRIES) + 3;
        for poll in 1..=polls {
            sync(&mut controller, &fake, start + POLL_INTERVAL * poll);
        }
        assert!(take_outbound(&session).is_none());
        assert_eq!(controller.blocked_retries, 0, "the change was given up");
        fake.0.borrow_mut().blocked_reads = 0;
        sync(&mut controller, &fake, start + POLL_INTERVAL * (polls + 1));
        assert!(take_outbound(&session).is_none(), "no new change");
    }

    #[test]
    fn a_blocked_read_on_the_next_host_is_read_again() {
        let fake = Fake::default();
        let (mut controller, _, start) = attached(&fake, ClipboardDirectionMsg::Both);
        {
            let mut clipboard = fake.0.borrow_mut();
            clipboard.copy_text("held on the first host");
            clipboard.blocked_reads = u32::from(BLOCKED_READ_RETRIES);
        }
        let polls = u32::from(BLOCKED_READ_RETRIES);
        for poll in 1..=polls {
            sync(&mut controller, &fake, start + POLL_INTERVAL * poll);
        }
        controller.detach();
        let next = ClipboardSession::new();
        next.set_policy(Some(policy(ClipboardDirectionMsg::Both, 1024)));
        controller.attach(2, next.clone());
        let later = start + POLL_INTERVAL * (polls + 1);
        sync(&mut controller, &fake, later);
        {
            let mut clipboard = fake.0.borrow_mut();
            clipboard.copy_text("copied for the next host");
            clipboard.blocked_reads = 1;
        }
        sync(&mut controller, &fake, later + POLL_INTERVAL);
        assert!(take_outbound(&next).is_none());
        sync(&mut controller, &fake, later + POLL_INTERVAL * 2);
        assert_eq!(
            take_outbound(&next).expect("read again").1,
            b"copied for the next host"
        );
    }

    #[test]
    fn invalid_or_oversize_host_items_never_become_items() {
        // Validation moved to the one place an item is made: nothing that
        // is not UTF-8, not a PNG or above the cap can reach the slot.
        let (_, session, _) = attached(&Fake::default(), ClipboardDirectionMsg::Both);
        let negotiation = session.negotiation().expect("negotiation");
        for (kind, bytes) in [
            (ClipboardKind::TextUtf8, vec![0xff, 0xfe]),
            (ClipboardKind::ImagePng, b"not a png".to_vec()),
            (ClipboardKind::TextUtf8, vec![b'a'; 2048]),
        ] {
            assert!(
                ClipboardItem::checked(
                    negotiation,
                    ClipboardFlow::HostToClient,
                    1,
                    kind,
                    bytes,
                    false
                )
                .is_err()
            );
        }
    }

    /// #716: a local image passes only the cheap checks on the clipboard's
    /// thread; its one PNG decode runs on the image checker, and a later
    /// sync sends it. On main this thread decoded it twice and the sync that
    /// read it queued it at once. A malformed image is never sent.
    #[test]
    fn a_local_image_is_checked_off_the_clipboard_thread() {
        use crate::runtime::clipboard_session::tests::PNG_1X1;
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        let copy_png = |bytes: &[u8]| {
            let mut clipboard = fake.0.borrow_mut();
            clipboard.token += 1;
            clipboard.marker = None;
            clipboard.text = None;
            clipboard.png = Some(bytes.to_vec());
        };
        let sent_by_a_later_sync = |controller: &mut ClipboardController, mut at: Instant| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                at += Duration::from_millis(1);
                sync(controller, &fake, at);
                if let Some(sent) = take_outbound(&session) {
                    return Some(sent);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            None
        };
        copy_png(PNG_1X1);
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert!(
            take_outbound(&session).is_none(),
            "decoded on the clipboard's thread"
        );
        assert_eq!(
            sent_by_a_later_sync(&mut controller, start + POLL_INTERVAL),
            Some((1, PNG_1X1.to_vec()))
        );
        copy_png(b"not a png at all");
        sync(&mut controller, &fake, start + POLL_INTERVAL * 3);
        let checker = controller.outbound_images.as_ref().expect("checker");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while checker.checked() < 2 {
            assert!(std::time::Instant::now() < deadline, "never checked");
            std::thread::sleep(Duration::from_millis(2));
        }
        sync(
            &mut controller,
            &fake,
            start + POLL_INTERVAL * 3 + Duration::from_millis(1),
        );
        assert!(
            take_outbound(&session).is_none(),
            "a malformed image was sent"
        );
    }

    /// A PNG whose signature and header are right and whose data is not: it
    /// passes the cheap checks and fails the checker's decode.
    fn corrupt_png() -> Vec<u8> {
        use crate::runtime::clipboard_session::tests::PNG_1X1;
        let mut png = PNG_1X1.to_vec();
        png[41..45].copy_from_slice(&[0xff; 4]);
        png
    }

    /// Copies a corrupt PNG that has `alternative` behind it, syncs it to the
    /// checker and waits until the checker has refused it.
    fn copy_corrupt_png_with(
        fake: &Fake,
        controller: &mut ClipboardController,
        at: Instant,
        alternative: Vec<u8>,
    ) {
        {
            let mut clipboard = fake.0.borrow_mut();
            clipboard.token += 1;
            clipboard.marker = None;
            clipboard.text = None;
            clipboard.png = Some(corrupt_png());
            clipboard.alternative = Some(alternative);
        }
        sync(controller, fake, at);
        let checker = controller.outbound_images.as_ref().expect("checker");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while checker.checked() < 1 {
            assert!(std::time::Instant::now() < deadline, "never checked");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn outbound_after(
        controller: &mut ClipboardController,
        fake: &Fake,
        session: &ClipboardSession,
        mut at: Instant,
    ) -> Option<(u64, Vec<u8>)> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            at += Duration::from_millis(1);
            sync(controller, fake, at);
            if let Some(sent) = take_outbound(session) {
                return Some(sent);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    }

    /// The checker refuses a PNG that only looked right; the clipboard has
    /// not changed, so its other image (macOS: the TIFF) is sent instead.
    #[test]
    fn a_corrupt_png_falls_back_to_the_alternative_of_the_same_change() {
        use crate::runtime::clipboard_session::tests::PNG_1X1;
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        copy_corrupt_png_with(
            &fake,
            &mut controller,
            start + POLL_INTERVAL,
            PNG_1X1.to_vec(),
        );
        let (sequence, bytes) =
            outbound_after(&mut controller, &fake, &session, start + POLL_INTERVAL)
                .expect("the alternative is sent");
        assert!(sequence > 1, "a sequence above the refused image's");
        assert_eq!(bytes, PNG_1X1);
        assert!(
            outbound_after(&mut controller, &fake, &session, start + POLL_INTERVAL * 5).is_none(),
            "sent once"
        );
    }

    /// Another copy since the refused one: its alternative is stale and
    /// nothing is sent for the old change.
    #[test]
    fn a_newer_copy_is_not_replaced_by_the_refused_images_alternative() {
        use crate::runtime::clipboard_session::tests::PNG_1X1;
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        copy_corrupt_png_with(
            &fake,
            &mut controller,
            start + POLL_INTERVAL,
            PNG_1X1.to_vec(),
        );
        {
            // A newer copy of something the Deck does not send.
            let mut clipboard = fake.0.borrow_mut();
            clipboard.token += 1;
            clipboard.png = None;
        }
        assert!(
            outbound_after(&mut controller, &fake, &session, start + POLL_INTERVAL * 2).is_none()
        );
        assert_eq!(fake.0.borrow().alternative_reads, 0);
    }

    /// CLIP-1, R2-13: a copy that lands while a change is read is not sent
    /// mixed with the older one, on every Deck (the Windows Deck opens the
    /// clipboard separately for the marker, the text and the image); the
    /// next poll sends the newer copy.
    #[test]
    fn a_copy_during_the_read_is_sent_whole_at_the_next_poll() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        {
            let mut clipboard = fake.0.borrow_mut();
            clipboard.copy_text("older");
            clipboard.copy_during_read = Some("newer".to_owned());
        }
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert_eq!(
            take_outbound(&session),
            None,
            "a read the token moved under"
        );
        sync(&mut controller, &fake, start + POLL_INTERVAL * 2);
        assert_eq!(take_outbound(&session), Some((1, b"newer".to_vec())));
    }

    /// R2-13, R3-05: a clipboard whose token moves under every read (an
    /// owner rendering formats on demand, say) is never read as it is: a
    /// mixed read is never sent, however long it keeps moving. It is looked
    /// at less often, at most once every two seconds, and once it holds
    /// still its copy is sent and polling is back to every poll.
    #[test]
    fn a_clipboard_that_keeps_moving_is_never_read_mixed() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        {
            let mut clipboard = fake.0.borrow_mut();
            clipboard.copy_text("moving");
            clipboard.moves_on_every_read = true;
        }
        // Each read of the moving clipboard moves its token once.
        let polls = 40_u32;
        let mut reads_in_the_last_two_seconds = 0;
        for poll in 1..=polls {
            let before = fake.0.borrow().token;
            sync(&mut controller, &fake, start + POLL_INTERVAL * poll);
            assert!(take_outbound(&session).is_none(), "a mixed read was sent");
            if poll > polls - 8 && fake.0.borrow().token != before {
                reads_in_the_last_two_seconds += 1;
            }
        }
        assert_eq!(reads_in_the_last_two_seconds, 1, "retries are bounded");
        fake.0.borrow_mut().moves_on_every_read = false;
        let settled = (polls + 1..=polls + 8).find(|poll| {
            sync(&mut controller, &fake, start + POLL_INTERVAL * *poll);
            take_outbound(&session).is_some_and(|sent| sent == (1, b"moving".to_vec()))
        });
        let settled = settled.expect("sent once it held still");
        fake.0.borrow_mut().copy_text("next");
        sync(
            &mut controller,
            &fake,
            start + POLL_INTERVAL * (settled + 1),
        );
        assert_eq!(take_outbound(&session), Some((2, b"next".to_vec())));
    }

    /// #881 review: a host item whose write failed leaves the previous one,
    /// still on the clipboard and not yet polled, recognised as Arcen's: it
    /// is never sent back to the Pier as a local copy.
    #[test]
    fn a_failed_host_write_keeps_the_previous_one_suppressed() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        let host_item = |sequence: u64, text: &[u8]| {
            ReceivedHostItem::checked(
                session.negotiation().expect("negotiation"),
                sequence,
                ClipboardKind::TextUtf8,
                text.to_vec(),
                false,
            )
            .expect("item")
        };
        assert!(session.queue_inbound(host_item(9, b"written")));
        // Written, and not polled yet: within the poll interval.
        sync(&mut controller, &fake, start + Duration::from_millis(1));
        fake.0.borrow_mut().fail_next_write = true;
        assert!(session.queue_inbound(host_item(10, b"not written")));
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert_eq!(
            fake.0.borrow().writes,
            vec![(ClipboardContentKind::TextUtf8, b"written".to_vec())]
        );
        assert!(take_outbound(&session).is_none(), "host item 9 echoed");
    }

    /// R2-14: a local copy that lands right after a host item is written is
    /// sent. The marker, not a token sampled after the write, says what was
    /// Arcen's; on main the sample took the local copy for the write.
    #[test]
    fn a_local_copy_right_after_a_host_write_is_sent() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        fake.0.borrow_mut().copy_after_write = Some("local".to_owned());
        assert!(
            session.queue_inbound(
                ReceivedHostItem::checked(
                    session.negotiation().expect("negotiation"),
                    9,
                    ClipboardKind::TextUtf8,
                    b"from host".to_vec(),
                    false
                )
                .expect("item")
            )
        );
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert_eq!(
            fake.0.borrow().writes,
            vec![(ClipboardContentKind::TextUtf8, b"from host".to_vec())]
        );
        assert_eq!(take_outbound(&session), Some((1, b"local".to_vec())));
    }

    /// CLIP-1: a copy that lands while the alternative is read: the
    /// alternative may be the newer copy's, so it is not sent for the
    /// refused image; the newer copy is sent by the next poll instead.
    #[test]
    fn an_alternative_read_under_a_newer_copy_is_not_sent() {
        use crate::runtime::clipboard_session::tests::PNG_1X1;
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        copy_corrupt_png_with(
            &fake,
            &mut controller,
            start + POLL_INTERVAL,
            PNG_1X1.to_vec(),
        );
        fake.0.borrow_mut().copy_during_read = Some("newer".to_owned());
        let (_, bytes) = outbound_after(&mut controller, &fake, &session, start + POLL_INTERVAL)
            .expect("the newer copy is sent");
        assert_eq!(bytes, b"newer");
        assert_eq!(fake.0.borrow().alternative_reads, 1);
        assert!(
            outbound_after(&mut controller, &fake, &session, start + POLL_INTERVAL * 20).is_none(),
            "the alternative never follows"
        );
    }

    /// An image that passes is sent as before, and the alternative is never
    /// read.
    #[test]
    fn a_valid_png_never_reads_the_alternative() {
        use crate::runtime::clipboard_session::tests::PNG_1X1;
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        {
            let mut clipboard = fake.0.borrow_mut();
            clipboard.token += 1;
            clipboard.png = Some(PNG_1X1.to_vec());
            clipboard.alternative = Some(b"unused".to_vec());
        }
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert_eq!(
            outbound_after(&mut controller, &fake, &session, start + POLL_INTERVAL),
            Some((1, PNG_1X1.to_vec()))
        );
        assert_eq!(fake.0.borrow().alternative_reads, 0);
    }

    /// An alternative that is also corrupt is refused too: one try only.
    #[test]
    fn a_corrupt_alternative_is_not_sent_or_retried() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        copy_corrupt_png_with(&fake, &mut controller, start + POLL_INTERVAL, corrupt_png());
        assert!(outbound_after(&mut controller, &fake, &session, start + POLL_INTERVAL).is_none());
        assert_eq!(fake.0.borrow().alternative_reads, 1);
    }

    /// #716 follow-up: a Deck whose clipboard writes an image as a bitmap
    /// (the Windows Deck's `CF_DIBV5`) is handed a host image's bitmap made
    /// by the session's image checker, from the decode that proved the PNG,
    /// so its clipboard thread decodes nothing. On main that thread made the
    /// bitmap itself (`png_to_dibv5` in its `write`). A Deck that writes no
    /// bitmap is handed none.
    #[test]
    fn a_host_image_reaches_a_bitmap_clipboard_with_its_bitmap_made() {
        use crate::runtime::clipboard_session::tests::PNG_1X1;
        use arcen_media::clipboard::check::Admitted;
        for wants_bitmap in [true, false] {
            let fake = Fake::default();
            fake.0.borrow_mut().wants_bitmap = wants_bitmap;
            let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
            let admitted = Admitted::admit_received(
                session.negotiation().expect("negotiation"),
                5,
                ClipboardKind::ImagePng,
                PNG_1X1.to_vec(),
                false,
            )
            .expect("admitted");
            assert!(session.queue_inbound_image(admitted));
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut at = start;
            while fake.0.borrow().writes.is_empty() {
                assert!(std::time::Instant::now() < deadline, "never written");
                at += Duration::from_millis(1);
                sync(&mut controller, &fake, at);
                std::thread::sleep(Duration::from_millis(2));
            }
            let expected = wants_bitmap.then(|| {
                arcen_media::clipboard::png_to_dibv5(
                    PNG_1X1,
                    arcen_media::clipboard::ImageLimits::default(),
                )
                .expect("bitmap")
            });
            let state = fake.0.borrow();
            assert_eq!(state.bitmaps, vec![expected], "wants_bitmap={wants_bitmap}");
            assert_eq!(
                state.writes,
                vec![(ClipboardContentKind::ImagePng, PNG_1X1.to_vec())]
            );
        }
    }

    #[test]
    fn a_host_to_client_policy_never_reads_the_local_clipboard() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::HostToClient);
        fake.0.borrow_mut().copy_text("secret");
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert!(take_outbound(&session).is_none());
    }

    #[test]
    fn no_policy_closes_the_platform_clipboard_and_detach_clears() {
        let fake = Fake::default();
        let (mut controller, session, start) = attached(&fake, ClipboardDirectionMsg::Both);
        assert!(controller.clipboard.is_some());
        session.set_policy(None);
        sync(&mut controller, &fake, start + POLL_INTERVAL);
        assert!(controller.clipboard.is_none());
        controller.detach();
        assert_eq!(controller.next_sequence, 1);
        assert!(controller.generation.is_none());
    }
}
