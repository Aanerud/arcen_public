// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Carrying the clipboard between a client and this desktop.
//!
//! The pasteboard adapter and the shared policy already existed; this joins
//! them to a session. Text copied on either side becomes available on the
//! other, within the limits the host is willing to allow.
//!
//! Two things make this harder than it looks, and both are handled here rather
//! than left to chance. A host that echoes back what a client just sent
//! produces an endless loop between the two pasteboards, so an injected
//! clipboard is recorded as ours and never re-sent. And a payload larger than
//! the policy permits is refused rather than truncated, because half a
//! clipboard silently replacing a whole one loses someone's work.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arcen_media::clipboard::formats::ClipboardPayloadError;
use arcen_media::clipboard::latest::LatestClipboard;
use arcen_media::clipboard::relay::{ClipboardItem, ItemError, SharedOutbox};
use arcen_media::clipboard::{ClipboardFlow, ClipboardKind, ClipboardNegotiation};
use arcen_protocol::messages::ClipboardContentKind;
use serde::Serialize;

use crate::clipboard::{ClipboardError, ClipboardPayload, LocalRead, Pasteboard};

/// What the clipboard did while a session ran.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ClipboardStats {
    /// Local copies offered to the client.
    pub sent: u64,
    /// Client clipboards written to this desktop.
    pub received: u64,
    /// Payloads the host policy refused.
    pub refused: u64,
    /// Offers ignored because they repeated what was already seen.
    pub duplicates: u64,
    /// Payloads that were not what they claimed to be.
    ///
    /// Separate from `refused`, which is a policy decision about something
    /// well-formed. A client sending bytes that are not the content type they
    /// are labelled as is a different report, and folding the two together
    /// made a malformed image indistinguishable from one the operator had
    /// chosen not to accept.
    pub malformed: u64,
}

impl ClipboardStats {
    /// Counts one item the shared check refused, as malformed or refused.
    fn count_refusal(&mut self, error: ItemError) {
        if error == ItemError::Payload(ClipboardPayloadError::Malformed) {
            self.malformed += 1;
        } else {
            self.refused += 1;
        }
    }
}

/// A client clipboard on its way to the pasteboard thread.
///
/// Text is checked whole on the session loop (UTF-8 is a linear scan). An
/// image passed only the cheap admission there: its full PNG decode (up to
/// 20 MiB encoded, 64 MiB decoded) runs on the pasteboard thread, never on
/// the loop that carries video and input. Its bytes are scrubbed on drop.
pub enum IncomingClipboard {
    /// Checked whole.
    Checked(ClipboardItem),
    /// Admitted by size and policy; the PNG check is still to run.
    Image {
        sequence: u64,
        bytes: zeroize::Zeroizing<Vec<u8>>,
    },
}

impl IncomingClipboard {
    const fn sequence(&self) -> u64 {
        match self {
            Self::Checked(item) => item.sequence(),
            Self::Image { sequence, .. } => *sequence,
        }
    }

    /// The checked item, running the image's full check here (on the
    /// pasteboard thread).
    ///
    /// # Errors
    ///
    /// The [`ItemError`] that refused it.
    pub fn into_item(self, negotiation: ClipboardNegotiation) -> Result<ClipboardItem, ItemError> {
        match self {
            Self::Checked(item) => Ok(item),
            Self::Image {
                sequence,
                mut bytes,
            } => ClipboardItem::checked(
                negotiation,
                ClipboardFlow::ClientToHost,
                sequence,
                ClipboardKind::ImagePng,
                std::mem::take(&mut *bytes),
                false,
            ),
        }
    }
}

impl std::fmt::Debug for IncomingClipboard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Checked(item) => formatter.debug_tuple("Checked").field(item).finish(),
            Self::Image { sequence, bytes } => formatter
                .debug_struct("Image")
                .field("sequence", sequence)
                .field("bytes", &bytes.len())
                .finish(),
        }
    }
}

type IncomingClipboardSlot = Arc<std::sync::Mutex<LatestClipboard<IncomingClipboard>>>;

/// Carries the clipboard for one session.
pub struct ClipboardSession {
    pasteboard: Pasteboard,
    negotiation: ClipboardNegotiation,
    sequence: u64,
    last_seen: u64,
    stats: ClipboardStats,
}

impl std::fmt::Debug for ClipboardSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClipboardSession")
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl ClipboardSession {
    /// Opens the general pasteboard for a session governed by `policy`.
    ///
    /// # Errors
    ///
    /// Returns [`ClipboardError`] when no pasteboard is available.
    pub fn new(negotiation: ClipboardNegotiation) -> Result<Self, ClipboardError> {
        Ok(Self {
            pasteboard: Pasteboard::general()?,
            negotiation,
            sequence: 0,
            last_seen: 0,
            stats: ClipboardStats::default(),
        })
    }

    /// Returns what has happened so far.
    #[must_use]
    pub const fn stats(&self) -> ClipboardStats {
        self.stats
    }

    /// Returns a checked item when the local pasteboard has changed.
    ///
    /// Only the kinds this session may send are read, each capped before it
    /// is copied: an image-only session exports a mixed pasteboard's image
    /// without reading its text, and a receive-only one reads nothing. A
    /// payload above the cap is refused, never truncated: half a clipboard
    /// silently replacing a whole one loses work.
    pub fn poll_local(&mut self) -> Option<ClipboardItem> {
        if !self.pasteboard.take_changed() {
            return None;
        }
        let text = self
            .negotiation
            .allows(ClipboardFlow::HostToClient, ClipboardKind::TextUtf8);
        let image = self
            .negotiation
            .allows(ClipboardFlow::HostToClient, ClipboardKind::ImagePng);
        if !text && !image {
            return None;
        }
        let payload =
            match self
                .pasteboard
                .read_permitted(text, image, self.negotiation.policy().max_bytes)
            {
                LocalRead::Nothing => return None,
                LocalRead::TooLarge { .. } => {
                    self.stats.refused += 1;
                    return None;
                }
                LocalRead::Payload(payload) => payload,
            };
        let (kind, bytes) = match payload {
            ClipboardPayload::Text(text) => (ClipboardKind::TextUtf8, text.into_bytes()),
            ClipboardPayload::ImagePng(bytes) => (ClipboardKind::ImagePng, bytes),
        };
        let sequence = self.sequence.checked_add(1)?;
        // The same whole check as every Pier: an outgoing PNG is validated
        // too, not only an incoming one.
        match ClipboardItem::checked(
            self.negotiation,
            ClipboardFlow::HostToClient,
            sequence,
            kind,
            bytes,
            false,
        ) {
            Ok(item) => {
                self.sequence = sequence;
                self.stats.sent += 1;
                Some(item)
            }
            Err(error) => {
                self.stats.count_refusal(error);
                None
            }
        }
    }

    /// Writes a client's checked clipboard to this desktop.
    ///
    /// # Errors
    ///
    /// Returns [`ClipboardError`] when the pasteboard refuses the write.
    /// Checks a client clipboard that still needs it (an image's PNG
    /// decode), on this thread, then writes it.
    ///
    /// # Errors
    ///
    /// Returns [`ClipboardError`] when the pasteboard refuses the write.
    pub fn accept_remote(&mut self, incoming: IncomingClipboard) -> Result<(), ClipboardError> {
        match incoming.into_item(self.negotiation) {
            Ok(item) => self.apply_remote(&item),
            Err(error) => {
                self.stats.count_refusal(error);
                Ok(())
            }
        }
    }

    /// Writes a client's checked clipboard to this desktop.
    ///
    /// # Errors
    ///
    /// Returns [`ClipboardError`] when the pasteboard refuses the write.
    pub fn apply_remote(&mut self, item: &ClipboardItem) -> Result<(), ClipboardError> {
        // An item that does not advance is a repeat, and writing it again
        // would fight with whatever the person has copied since.
        if item.sequence() <= self.last_seen {
            self.stats.duplicates += 1;
            return Ok(());
        }
        // `write_owned_bytes` records the change as ours, so the next poll
        // does not send it straight back and start a loop between the two
        // pasteboards.
        self.pasteboard
            .write_owned_bytes(item.kind(), item.bytes())?;
        self.last_seen = item.sequence();
        self.stats.received += 1;
        Ok(())
    }
}

/// A clipboard running on its own thread.
///
/// `NSPasteboard` objects are not `Send`, so the session cannot be held across
/// an await point. It lives on a thread instead and is reached through the
/// shared outbox and a newest-wins slot, exactly as capture is, which also
/// keeps pasteboard calls off the async runtime.
pub struct ClipboardWorker {
    /// Local copies for the client: the shared outbox, one active transfer
    /// and one replaceable pending item.
    pub outgoing: Arc<SharedOutbox>,
    negotiation: ClipboardNegotiation,
    incoming: IncomingClipboardSlot,
    stats: Arc<std::sync::Mutex<ClipboardStats>>,
    /// Client items the shared check refused before they reached the thread.
    refused: Arc<AtomicU64>,
    malformed: Arc<AtomicU64>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<ClipboardWorkerHandle>,
}

impl std::fmt::Debug for ClipboardWorker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClipboardWorker")
            .finish_non_exhaustive()
    }
}

impl ClipboardWorker {
    /// Starts a clipboard thread polling every `poll` interval.
    #[must_use]
    pub fn start(negotiation: ClipboardNegotiation, poll: std::time::Duration) -> Self {
        // Newest wins both ways. A bounded FIFO channel rejects the *newest*
        // item when full, so under pressure the peer got the oldest copies
        // and lost the one the user wanted; and `poll_local` consumes the
        // pasteboard's change counter, so a dropped offer is never re-read.
        let outgoing = Arc::new(SharedOutbox::new());
        let offer_slot = Arc::clone(&outgoing);
        let incoming: IncomingClipboardSlot = Arc::default();
        let apply_slot = Arc::clone(&incoming);
        let stats = Arc::new(std::sync::Mutex::new(ClipboardStats::default()));
        let shared = Arc::clone(&stats);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&stop);

        let handle = ClipboardWorkerHandle::new(std::thread::spawn(move || {
            let Ok(mut session) = ClipboardSession::new(negotiation) else {
                // No pasteboard in this session; the desktop still streams.
                return;
            };
            while !flag.load(Ordering::Relaxed) {
                // Drained every pass: pasteboard reads and writes autorelease
                // their objects, and a plain thread's implicit pool keeps every
                // copied payload alive until the session ends.
                objc2::rc::autoreleasepool(|_| {
                    let pending = apply_slot.lock().map(|mut slot| slot.take());
                    if let Ok(Some(slot)) = pending {
                        let _ = session.accept_remote(slot.payload);
                    }
                    if let Some(item) = session.poll_local() {
                        // Displacing an unsent copy is the design working:
                        // the next paste should be the last thing copied.
                        let _ = offer_slot.offer(item);
                    }
                    if let Ok(mut current) = shared.lock() {
                        *current = session.stats();
                    }
                });
                std::thread::sleep(poll);
            }
        }));

        Self {
            outgoing,
            negotiation,
            incoming,
            stats,
            refused: Arc::default(),
            malformed: Arc::default(),
            stop,
            handle: Some(handle),
        }
    }

    /// The negotiation this clipboard carries, for the cheap admission of a
    /// client's offer before its reassembly starts.
    #[must_use]
    pub const fn negotiation(&self) -> ClipboardNegotiation {
        self.negotiation
    }

    /// Hands a client's completed clipboard to the thread. Runs on the
    /// session loop, so only cheap checks happen here: the negotiated
    /// direction, kind and size, the truncation rule, the sequence, and a
    /// text's UTF-8. An image's PNG decode runs on the pasteboard thread
    /// ([`IncomingClipboard::into_item`]). A refused one is counted and
    /// dropped here.
    pub fn apply_remote(
        &self,
        sequence: u64,
        kind: ClipboardContentKind,
        bytes: Vec<u8>,
        truncated: bool,
    ) {
        let incoming = match self.admit_remote(sequence, kind.into(), bytes, truncated) {
            Ok(incoming) => incoming,
            Err(error) => {
                let counter = if error == ItemError::Payload(ClipboardPayloadError::Malformed) {
                    &self.malformed
                } else {
                    &self.refused
                };
                counter.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        // Never blocks. A stalled pasteboard must not hold up the session loop
        // that is also carrying video and input: a missed paste is an
        // annoyance, a blocked loop is a frozen desktop.
        if let Ok(mut slot) = self.incoming.lock() {
            slot.offer(incoming.sequence(), incoming);
        }
    }

    /// The session-loop half of the whole check: never a PNG decode.
    fn admit_remote(
        &self,
        sequence: u64,
        kind: ClipboardKind,
        bytes: Vec<u8>,
        truncated: bool,
    ) -> Result<IncomingClipboard, ItemError> {
        let mut bytes = zeroize::Zeroizing::new(bytes);
        match kind {
            ClipboardKind::TextUtf8 => ClipboardItem::checked(
                self.negotiation,
                ClipboardFlow::ClientToHost,
                sequence,
                kind,
                std::mem::take(&mut *bytes),
                truncated,
            )
            .map(IncomingClipboard::Checked),
            ClipboardKind::ImagePng => {
                if sequence == 0 {
                    return Err(ItemError::ZeroSequence);
                }
                if truncated {
                    return Err(ItemError::InvalidTruncation);
                }
                arcen_media::clipboard::relay::admit_size(
                    self.negotiation,
                    ClipboardFlow::ClientToHost,
                    kind,
                    bytes.len(),
                )
                .map_err(ItemError::Payload)?;
                Ok(IncomingClipboard::Image { sequence, bytes })
            }
        }
    }

    /// Returns the counters as last published by the thread, with the
    /// refusals counted before the thread saw them.
    #[must_use]
    pub fn stats(&self) -> ClipboardStats {
        let mut stats = self.stats.lock().map(|stats| *stats).unwrap_or_default();
        stats.refused += self.refused.load(Ordering::Relaxed);
        stats.malformed += self.malformed.load(Ordering::Relaxed);
        stats
    }
}

struct ClipboardWorkerHandle {
    handle: std::thread::JoinHandle<()>,
}

impl ClipboardWorkerHandle {
    fn new(handle: std::thread::JoinHandle<()>) -> Self {
        Self { handle }
    }

    fn shutdown(self) {
        let _ = crate::blocking::reap_thread_after_grace(
            "arcen-macos-clipboard-worker-reaper",
            self.handle,
            std::time::Duration::from_millis(500),
            std::time::Duration::from_millis(25),
        );
    }
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Close the outbox and drop a waiting client item now, scrubbed,
        // rather than when the reaper finishes.
        self.outgoing.close();
        if let Ok(mut slot) = self.incoming.lock() {
            slot.clear();
        }
        if let Some(handle) = self.handle.take() {
            handle.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_media::clipboard::{ClipboardDirections, ClipboardPolicy, ClipboardRequest};
    use arcen_protocol::clipboard::ClipboardWireMessage;

    #[test]
    fn bytes_that_are_not_a_png_never_reach_the_pasteboard() {
        // Anything inside the size cap used to be written through untouched,
        // so a client could label arbitrary bytes `image/png` and every
        // application reading the desktop pasteboard would be decoding
        // attacker-chosen input. The structural check is the defence.
        let limits = arcen_media::clipboard::ImageLimits::default();
        assert!(arcen_media::clipboard::validate_png(b"not a png at all", limits).is_err());
        assert!(arcen_media::clipboard::validate_png(&[], limits).is_err());
        // A PNG signature with nothing behind it is still not a PNG.
        assert!(
            arcen_media::clipboard::validate_png(
                &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
                limits,
            )
            .is_err()
        );
    }

    fn negotiation(text: ClipboardDirections, image: ClipboardDirections) -> ClipboardNegotiation {
        ClipboardNegotiation::resolve(
            ClipboardPolicy::default(),
            true,
            ClipboardRequest {
                protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
                text,
                image,
            },
        )
        .expect("a negotiation that carries something")
    }

    /// A negotiation where both ends allow everything, for tests that are
    /// exercising the pasteboard rather than the policy intersection.
    fn everything_allowed() -> ClipboardNegotiation {
        negotiation(ClipboardDirections::both(), ClipboardDirections::both())
    }

    fn item(sequence: u64, text: &str) -> ClipboardItem {
        ClipboardItem::checked(
            everything_allowed(),
            ClipboardFlow::ClientToHost,
            sequence,
            ClipboardKind::TextUtf8,
            text.as_bytes().to_vec(),
            false,
        )
        .expect("a valid item")
    }

    /// A worker whose thread never touches a pasteboard, for the checks
    /// that happen before an item reaches the thread.
    fn idle_worker(stop: Arc<std::sync::atomic::AtomicBool>) -> ClipboardWorker {
        ClipboardWorker {
            outgoing: Arc::new(SharedOutbox::new()),
            negotiation: everything_allowed(),
            incoming: Arc::default(),
            stats: Arc::new(std::sync::Mutex::new(ClipboardStats::default())),
            refused: Arc::default(),
            malformed: Arc::default(),
            stop,
            handle: Some(ClipboardWorkerHandle::new(std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }))),
        }
    }

    /// There is one system pasteboard, and these tests write to it. Running
    /// them in parallel lets one test read another's clipboard, which looks
    /// like a product bug and is not one.
    static PASTEBOARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn exclusive() -> std::sync::MutexGuard<'static, ()> {
        PASTEBOARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn session(negotiation: ClipboardNegotiation) -> Option<ClipboardSession> {
        if !crate::desktop_tests_allowed() {
            return None;
        }
        ClipboardSession::new(negotiation).ok()
    }

    #[test]
    fn dropping_worker_signals_stop_without_waiting_for_native_exit() {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = idle_worker(Arc::clone(&stop));
        let started = std::time::Instant::now();
        drop(worker);

        assert!(stop.load(Ordering::Relaxed));
        assert!(
            started.elapsed() < std::time::Duration::from_millis(100),
            "Drop must not wait for a pasteboard call that ignores cancellation"
        );
    }

    #[test]
    fn a_client_item_is_checked_before_it_reaches_the_pasteboard_thread() {
        let worker = idle_worker(Arc::new(std::sync::atomic::AtomicBool::new(false)));
        // Not UTF-8: malformed. The operator decided nothing here; the
        // client sent bytes that are not what they were labelled as.
        worker.apply_remote(1, ClipboardContentKind::TextUtf8, vec![0xff, 0xfe], false);
        // Above the cap: refused, never truncated.
        let huge = vec![b'x'; ClipboardPolicy::default().max_bytes + 1];
        worker.apply_remote(2, ClipboardContentKind::ImagePng, huge, false);
        // An image may not be marked cut short.
        worker.apply_remote(3, ClipboardContentKind::ImagePng, b"x".to_vec(), true);
        let stats = worker.stats();
        assert_eq!((stats.malformed, stats.refused, stats.received), (1, 2, 0));
        assert!(!worker.incoming.lock().unwrap().is_pending());

        worker.apply_remote(4, ClipboardContentKind::TextUtf8, b"ok".to_vec(), true);
        let pending = worker.incoming.lock().unwrap().take().unwrap().payload;
        let IncomingClipboard::Checked(item) = pending else {
            panic!("text is checked whole on the loop");
        };
        assert_eq!(item.bytes(), b"ok");
        assert!(item.truncated());
        // An older sequence after a newer one is refused by the slot.
        worker.apply_remote(4, ClipboardContentKind::TextUtf8, b"again".to_vec(), false);
        assert!(!worker.incoming.lock().unwrap().is_pending());
    }

    #[test]
    fn an_image_is_decoded_on_the_pasteboard_thread_not_the_session_loop() {
        // The session loop carries video and input: a PNG decode (up to
        // 64 MiB) must not run there. Bytes that are no PNG pass the loop's
        // cheap admission and are refused only by the thread's whole check.
        let worker = idle_worker(Arc::new(std::sync::atomic::AtomicBool::new(false)));
        worker.apply_remote(5, ClipboardContentKind::ImagePng, b"no png".to_vec(), false);
        assert_eq!(worker.stats(), ClipboardStats::default(), "nothing decoded");
        let pending = worker.incoming.lock().unwrap().take().unwrap().payload;
        assert!(matches!(
            pending,
            IncomingClipboard::Image { sequence: 5, .. }
        ));
        assert!(
            !format!("{pending:?}").contains("110, 111"),
            "no payload in Debug"
        );
        assert_eq!(
            pending
                .into_item(everything_allowed())
                .map(|item| item.sequence()),
            Err(ItemError::Payload(ClipboardPayloadError::Malformed))
        );
    }

    #[test]
    fn an_injected_clipboard_is_not_sent_straight_back() {
        let _exclusive = exclusive();
        // Otherwise the two pasteboards trade the same text forever.
        let Some(mut session) = session(everything_allowed()) else {
            return;
        };
        session
            .apply_remote(&item(1, "from the client"))
            .expect("apply");
        assert_eq!(session.stats().received, 1);
        assert!(
            session.poll_local().is_none(),
            "the host must not echo a clipboard it just received"
        );
    }

    #[test]
    fn a_repeated_offer_is_ignored() {
        let _exclusive = exclusive();
        let Some(mut session) = session(everything_allowed()) else {
            return;
        };
        session.apply_remote(&item(5, "first")).expect("apply");
        session.apply_remote(&item(5, "again")).expect("repeat");
        session.apply_remote(&item(4, "stale")).expect("stale");
        assert_eq!(session.stats().received, 1);
        assert_eq!(session.stats().duplicates, 2);
    }

    #[test]
    fn only_the_permitted_kind_is_read_from_the_pasteboard() {
        let _exclusive = exclusive();
        // Images only: the text on the pasteboard is never read, so nothing
        // is offered and nothing is counted as refused.
        let Some(mut session) = session(negotiation(
            ClipboardDirections::default(),
            ClipboardDirections::both(),
        )) else {
            return;
        };
        Pasteboard::general()
            .expect("pasteboard")
            .write(&ClipboardPayload::Text("secret text".to_owned()))
            .expect("write");
        assert!(session.poll_local().is_none());
        assert_eq!(session.stats(), ClipboardStats::default());
    }

    #[test]
    fn a_local_copy_becomes_an_offer_the_client_can_read() {
        let _exclusive = exclusive();
        let Some(mut session) = session(everything_allowed()) else {
            return;
        };
        // Write through the adapter directly so it registers as a local copy
        // rather than one of ours.
        let pasteboard = Pasteboard::general().expect("pasteboard");
        pasteboard
            .write(&ClipboardPayload::Text("copied locally".to_owned()))
            .expect("write");

        let Some(item) = session.poll_local() else {
            panic!("a local copy must produce an offer");
        };
        assert_eq!(item.bytes(), b"copied locally");
        assert_eq!(session.stats().sent, 1);
        let sequence = item.sequence();
        let mut cursor = item.into_cursor();
        let Some(Ok(ClipboardWireMessage::Offer(offer))) = cursor.next_message() else {
            panic!("offer first");
        };
        assert_eq!(offer.size_bytes, 14);

        // The bytes must leave as framed chunks, not bare. A Deck checks the
        // first byte against `FrameType::Clipboard` and ignores anything else,
        // so an unframed payload is silently dropped on arrival.
        let Some(Ok(ClipboardWireMessage::Chunk(chunk))) = cursor.next_message() else {
            panic!("then one chunk");
        };
        assert_eq!(
            chunk.first().copied(),
            Some(arcen_protocol::FrameType::Clipboard as u8),
        );
        let (header, payload) =
            arcen_protocol::decode_clipboard_chunk(&chunk).expect("decodable by the client");
        assert_eq!(header.sequence, sequence);
        assert_eq!(header.offset, 0);
        assert_eq!(payload, b"copied locally");
        assert!(cursor.next_message().is_none());
    }
}
