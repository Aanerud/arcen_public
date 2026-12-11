// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The clipboard's whole check, off the loop that carries a session.
//!
//! [`ClipboardItem::checked`] decodes a PNG whole (up to 20 MiB encoded,
//! 64 MiB decoded) to prove it. Run inline on a session's dispatcher, a large
//! screenshot held up its control traffic, input and the other direction of
//! the clipboard for as long as the decode took (#716). The macOS Pier moved
//! that decode to its pasteboard thread; this is the same split for every
//! product:
//!
//! * [`Admitted`] is a completed payload that passed the cheap checks on the
//!   session loop: sequence, the truncation rules, and the negotiated
//!   direction, kind and size ([`admit_size`]). Nothing is decoded. Its bytes
//!   are scrubbed when it is dropped.
//! * [`ClipboardChecker`] runs the whole check on one thread of its own and
//!   hands back the checked item, or why it was refused.
//!
//! The checker is bounded and newest-wins, as a clipboard is: one item
//! waiting, one being checked, one result ready. A newer submission
//! replaces a waiting one; a result replaces an unread older one; nothing
//! older than what was already handed back is ever handed back. Dropping the
//! checker discards whatever is waiting and the result of a check still
//! running, so nothing reaches a later attachment.
//!
//! It needs no async runtime: [`ClipboardChecker::next`] is a plain future
//! and [`ClipboardChecker::try_next`] a poll for a caller with a frame loop.

use std::fmt::{Debug, Formatter};
use std::marker::PhantomData;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use zeroize::Zeroizing;

use super::formats::ClipboardPayloadError;
use super::latest::LatestClipboard;
use super::relay::{ClipboardItem, ItemError, ReceivedHostItem, admit_size};
use super::{ClipboardFlow, ClipboardKind, ClipboardNegotiation};

/// A completed payload that passed the cheap checks and waits for its whole
/// check; it becomes a `T` ([`ClipboardItem`] or, on a Deck, a
/// [`ReceivedHostItem`]) only through it. `Debug` prints metadata only.
pub struct Admitted<T> {
    negotiation: ClipboardNegotiation,
    flow: ClipboardFlow,
    sequence: u64,
    kind: ClipboardKind,
    bytes: Zeroizing<Vec<u8>>,
    truncated: bool,
    /// Whether the whole check also makes the image's `CF_DIBV5`.
    dib: bool,
    output: PhantomData<fn() -> T>,
}

impl Admitted<ClipboardItem> {
    /// The cheap half of [`ClipboardItem::checked`]: everything except the
    /// payload's own validation (UTF-8, PNG).
    ///
    /// # Errors
    ///
    /// The [`ItemError`] [`ClipboardItem::checked`] would return for the
    /// sequence, the truncation rules or the size.
    pub fn admit(
        negotiation: ClipboardNegotiation,
        flow: ClipboardFlow,
        sequence: u64,
        kind: ClipboardKind,
        bytes: Vec<u8>,
        truncated: bool,
    ) -> Result<Self, ItemError> {
        Self::cheap(negotiation, flow, sequence, kind, bytes, truncated, false)
    }
}

impl Admitted<ReceivedHostItem> {
    /// The cheap half of [`ReceivedHostItem::checked`].
    ///
    /// # Errors
    ///
    /// As [`Admitted::admit`] for [`ClipboardFlow::HostToClient`], without
    /// [`ItemError::TruncatedHostCopy`].
    pub fn admit_received(
        negotiation: ClipboardNegotiation,
        sequence: u64,
        kind: ClipboardKind,
        bytes: Vec<u8>,
        truncated: bool,
    ) -> Result<Self, ItemError> {
        Self::cheap(
            negotiation,
            ClipboardFlow::HostToClient,
            sequence,
            kind,
            bytes,
            truncated,
            true,
        )
    }
}

impl<T> Admitted<T> {
    fn cheap(
        negotiation: ClipboardNegotiation,
        flow: ClipboardFlow,
        sequence: u64,
        kind: ClipboardKind,
        bytes: Vec<u8>,
        truncated: bool,
        truncated_host_text_received: bool,
    ) -> Result<Self, ItemError> {
        let bytes = Zeroizing::new(bytes);
        if sequence == 0 {
            return Err(ItemError::ZeroSequence);
        }
        if truncated && kind != ClipboardKind::TextUtf8 {
            return Err(ItemError::InvalidTruncation);
        }
        if truncated && flow == ClipboardFlow::HostToClient && !truncated_host_text_received {
            return Err(ItemError::TruncatedHostCopy);
        }
        admit_size(negotiation, flow, kind, bytes.len()).map_err(ItemError::Payload)?;
        Ok(Self {
            negotiation,
            flow,
            sequence,
            kind,
            bytes,
            truncated,
            dib: false,
            output: PhantomData,
        })
    }

    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    #[must_use]
    pub const fn kind(&self) -> ClipboardKind {
        self.kind
    }

    /// The payload, borrowed: for a repeat filter before the whole check.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn refused(&self, error: ItemError) -> Refused {
        Refused {
            sequence: self.sequence,
            kind: self.kind,
            error,
        }
    }
}

impl<T> Debug for Admitted<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Admitted")
            .field("flow", &self.flow)
            .field("sequence", &self.sequence)
            .field("kind", &self.kind)
            .field("bytes", &self.bytes.len())
            .field("truncated", &self.truncated)
            .finish_non_exhaustive()
    }
}

/// What an [`Admitted`] becomes once its whole check has run.
pub trait WholeCheck: Sized + Send + 'static {
    /// Runs the whole check.
    ///
    /// # Errors
    ///
    /// The [`ItemError`] that refused it.
    fn whole_check(admitted: Admitted<Self>) -> Result<Self, ItemError>;
}

impl WholeCheck for ClipboardItem {
    fn whole_check(mut admitted: Admitted<Self>) -> Result<Self, ItemError> {
        Self::checked(
            admitted.negotiation,
            admitted.flow,
            admitted.sequence,
            admitted.kind,
            std::mem::take(&mut *admitted.bytes),
            admitted.truncated,
        )
    }
}

impl WholeCheck for ReceivedHostItem {
    fn whole_check(mut admitted: Admitted<Self>) -> Result<Self, ItemError> {
        Self::checked(
            admitted.negotiation,
            admitted.sequence,
            admitted.kind,
            std::mem::take(&mut *admitted.bytes),
            admitted.truncated,
        )
    }
}

/// A checked item with the Windows `CF_DIBV5` bitmap of its image, from the
/// one decode that proved it: a Windows clipboard writes the bitmap without
/// decoding the PNG a second time, and never while it holds the clipboard
/// open. Text has no bitmap. The bitmap's bytes are scrubbed on drop.
pub struct WithDib<T> {
    item: T,
    dib: Option<Zeroizing<Vec<u8>>>,
}

impl<T> WithDib<T> {
    /// An item with no bitmap (text, or a clipboard that writes none).
    #[must_use]
    pub const fn plain(item: T) -> Self {
        Self { item, dib: None }
    }

    #[must_use]
    pub const fn item(&self) -> &T {
        &self.item
    }

    /// The item and its bitmap, taken apart.
    #[must_use]
    pub fn into_parts(self) -> (T, Option<Zeroizing<Vec<u8>>>) {
        (self.item, self.dib)
    }

    /// The image's `CF_DIBV5` bytes; `None` for text.
    #[must_use]
    pub fn dib(&self) -> Option<&[u8]> {
        self.dib.as_deref().map(Vec::as_slice)
    }
}

impl<T: Debug> Debug for WithDib<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WithDib")
            .field("item", &self.item)
            .field("dib", &self.dib.as_ref().map(|dib| dib.len()))
            .finish()
    }
}

impl Admitted<ClipboardItem> {
    /// The same payload, to be checked into a [`WithDib`].
    #[must_use]
    pub fn with_dib(self) -> Admitted<WithDib<ClipboardItem>> {
        Admitted {
            negotiation: self.negotiation,
            flow: self.flow,
            sequence: self.sequence,
            kind: self.kind,
            bytes: self.bytes,
            truncated: self.truncated,
            dib: true,
            output: PhantomData,
        }
    }
}

impl Admitted<ReceivedHostItem> {
    /// The same host copy, to be checked into a [`WithDib`]: with its
    /// image's `CF_DIBV5` when `bitmap` (a Deck whose clipboard writes
    /// one), without it otherwise.
    #[must_use]
    pub fn with_dib(self, bitmap: bool) -> Admitted<WithDib<ReceivedHostItem>> {
        Admitted {
            negotiation: self.negotiation,
            flow: self.flow,
            sequence: self.sequence,
            kind: self.kind,
            bytes: self.bytes,
            truncated: self.truncated,
            dib: bitmap,
            output: PhantomData,
        }
    }
}

impl WholeCheck for WithDib<ReceivedHostItem> {
    fn whole_check(mut admitted: Admitted<Self>) -> Result<Self, ItemError> {
        if admitted.kind == ClipboardKind::ImagePng && admitted.dib {
            if admitted.truncated {
                return Err(ItemError::InvalidTruncation);
            }
            return ClipboardItem::checked_png_with_dibv5(
                admitted.negotiation,
                ClipboardFlow::HostToClient,
                admitted.sequence,
                std::mem::take(&mut *admitted.bytes),
            )
            .map(|(item, dib)| Self {
                item: ReceivedHostItem::from_checked(item),
                dib: Some(dib),
            });
        }
        ReceivedHostItem::checked(
            admitted.negotiation,
            admitted.sequence,
            admitted.kind,
            std::mem::take(&mut *admitted.bytes),
            admitted.truncated,
        )
        .map(Self::plain)
    }
}

impl WholeCheck for WithDib<ClipboardItem> {
    fn whole_check(mut admitted: Admitted<Self>) -> Result<Self, ItemError> {
        match admitted.kind {
            ClipboardKind::TextUtf8 => ClipboardItem::checked(
                admitted.negotiation,
                admitted.flow,
                admitted.sequence,
                admitted.kind,
                std::mem::take(&mut *admitted.bytes),
                admitted.truncated,
            )
            .map(|item| Self { item, dib: None }),
            ClipboardKind::ImagePng => {
                if admitted.truncated {
                    return Err(ItemError::InvalidTruncation);
                }
                ClipboardItem::checked_png_with_dibv5(
                    admitted.negotiation,
                    admitted.flow,
                    admitted.sequence,
                    std::mem::take(&mut *admitted.bytes),
                )
                .map(|(item, dib)| Self {
                    item,
                    dib: Some(dib),
                })
            }
        }
    }
}

/// A payload the whole check refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused {
    pub sequence: u64,
    pub kind: ClipboardKind,
    pub error: ItemError,
}

/// The outcome of one whole check.
pub type Checked<T> = Result<T, Refused>;

/// Runs the whole check of admitted payloads on a thread of its own, newest
/// first, and hands each result back once. Dropping it discards what is
/// waiting. `Debug` prints counters only.
pub struct ClipboardChecker<T: WholeCheck> {
    shared: Arc<Shared<T>>,
}

struct Shared<T: WholeCheck> {
    state: Mutex<State<T>>,
    work: Condvar,
}

struct State<T: WholeCheck> {
    waiting: LatestClipboard<Admitted<T>>,
    ready: LatestClipboard<Checked<T>>,
    reader: Option<Waker>,
    closed: bool,
    checked: u64,
}

impl<T: WholeCheck> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        // Every critical section leaves the state whole before it returns.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<T: WholeCheck> ClipboardChecker<T> {
    /// Starts the checker's thread.
    ///
    /// # Errors
    ///
    /// When the thread cannot be started.
    pub fn start() -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                waiting: LatestClipboard::new(),
                ready: LatestClipboard::new(),
                reader: None,
                closed: false,
                checked: 0,
            }),
            work: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("arcen-clipboard-check".into())
            .spawn(move || run(&worker))?;
        Ok(Self { shared })
    }

    /// Hands an admitted payload to the thread. Never blocks on a check.
    ///
    /// Returns whether it was taken: one at or below a sequence already
    /// submitted is not, as it is older than something already handed on.
    #[must_use]
    pub fn submit(&self, admitted: Admitted<T>) -> bool {
        let taken = {
            let mut state = self.shared.lock();
            let sequence = admitted.sequence;
            state.waiting.offer(sequence, admitted)
        };
        if taken {
            self.shared.work.notify_one();
        }
        taken
    }

    /// The next result, if one is ready.
    #[must_use]
    pub fn try_next(&self) -> Option<Checked<T>> {
        self.shared.lock().ready.take().map(|ready| ready.payload)
    }

    /// The next result, waiting until one is ready. One task awaits it at a
    /// time; a second would replace the first's wake-up. Dropping the future
    /// loses nothing.
    pub fn next(&self) -> NextChecked<'_, T> {
        NextChecked { checker: self }
    }

    /// Results replaced before they were read, and payloads replaced before
    /// they were checked.
    #[must_use]
    pub fn superseded(&self) -> u64 {
        let state = self.shared.lock();
        state.ready.replaced() + state.waiting.replaced()
    }

    /// Whole checks run so far.
    #[must_use]
    pub fn checked(&self) -> u64 {
        self.shared.lock().checked
    }
}

impl<T: WholeCheck> Drop for ClipboardChecker<T> {
    fn drop(&mut self) {
        {
            let mut state = self.shared.lock();
            state.closed = true;
            state.waiting.clear();
            state.ready.clear();
            state.reader = None;
        }
        self.shared.work.notify_one();
    }
}

impl<T: WholeCheck> Debug for ClipboardChecker<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let state = self.shared.lock();
        formatter
            .debug_struct("ClipboardChecker")
            .field("waiting", &state.waiting.pending_sequence())
            .field("ready", &state.ready.pending_sequence())
            .field("checked", &state.checked)
            .finish_non_exhaustive()
    }
}

fn run<T: WholeCheck>(shared: &Shared<T>) {
    loop {
        let admitted = {
            let mut state = shared.lock();
            loop {
                if state.closed {
                    return;
                }
                if let Some(waiting) = state.waiting.take() {
                    break waiting.payload;
                }
                state = shared
                    .work
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        let sequence = admitted.sequence;
        let refused_whole = admitted.refused(ItemError::Payload(ClipboardPayloadError::Malformed));
        // A decoder that panics refuses its payload; it never takes the
        // checker down with it.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let refused = |error| Refused {
                error,
                ..refused_whole
            };
            T::whole_check(admitted).map_err(refused)
        }))
        .unwrap_or(Err(refused_whole));
        let reader = {
            let mut state = shared.lock();
            if state.closed {
                return;
            }
            state.checked += 1;
            state.ready.offer(sequence, outcome);
            state.reader.take()
        };
        if let Some(reader) = reader {
            reader.wake();
        }
    }
}

/// The future of [`ClipboardChecker::next`].
#[must_use = "a future does nothing unless awaited"]
pub struct NextChecked<'a, T: WholeCheck> {
    checker: &'a ClipboardChecker<T>,
}

impl<T: WholeCheck> std::future::Future for NextChecked<'_, T> {
    type Output = Checked<T>;

    fn poll(self: std::pin::Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.checker.shared.lock();
        if let Some(ready) = state.ready.take() {
            return Poll::Ready(ready.payload);
        }
        // Registered under the lock a result is published under, so a
        // result between this check and the wait cannot be missed.
        state.reader = Some(context.waker().clone());
        Poll::Pending
    }
}

impl<T: WholeCheck> Debug for NextChecked<'_, T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NextChecked")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::{
        ClipboardContent, ClipboardDirection, ClipboardDirections, ClipboardPolicy,
        ClipboardRequest,
    };

    fn both(max_bytes: usize) -> ClipboardNegotiation {
        ClipboardNegotiation::resolve(
            ClipboardPolicy::new(ClipboardDirection::Both, ClipboardContent::All, max_bytes)
                .unwrap(),
            true,
            ClipboardRequest {
                protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
                text: ClipboardDirections::both(),
                image: ClipboardDirections::both(),
            },
        )
        .unwrap()
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![0x7f; (width * height * 4) as usize])
            .unwrap();
        drop(writer);
        out
    }

    fn admit(sequence: u64, kind: ClipboardKind, bytes: &[u8]) -> Admitted<ClipboardItem> {
        Admitted::admit(
            both(8 * 1024 * 1024),
            ClipboardFlow::ClientToHost,
            sequence,
            kind,
            bytes.to_vec(),
            false,
        )
        .unwrap()
    }

    fn wait(checker: &ClipboardChecker<ClipboardItem>) -> Checked<ClipboardItem> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(outcome) = checker.try_next() {
                return outcome;
            }
            assert!(std::time::Instant::now() < deadline, "no result");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// The cheap half refuses what the whole check would refuse before any
    /// decode, and decodes nothing: a malformed PNG is admitted and refused
    /// only by the checker.
    #[test]
    fn admission_is_the_whole_check_without_the_decode() {
        let negotiation = both(16);
        let admit = |sequence, kind, bytes: &[u8], truncated| {
            Admitted::admit(
                negotiation,
                ClipboardFlow::HostToClient,
                sequence,
                kind,
                bytes.to_vec(),
                truncated,
            )
            .map(|admitted| admitted.sequence())
        };
        assert_eq!(
            admit(0, ClipboardKind::TextUtf8, b"a", false),
            Err(ItemError::ZeroSequence)
        );
        assert_eq!(
            admit(1, ClipboardKind::ImagePng, b"a", true),
            Err(ItemError::InvalidTruncation)
        );
        assert_eq!(
            admit(1, ClipboardKind::TextUtf8, b"a", true),
            Err(ItemError::TruncatedHostCopy)
        );
        assert!(matches!(
            admit(1, ClipboardKind::TextUtf8, &[b'a'; 17], false),
            Err(ItemError::Payload(ClipboardPayloadError::Refused(_)))
        ));
        assert_eq!(admit(2, ClipboardKind::ImagePng, b"not png", false), Ok(2));
        // A Deck takes a truncated host text, as ReceivedHostItem does.
        assert!(
            Admitted::admit_received(negotiation, 3, ClipboardKind::TextUtf8, b"a".to_vec(), true)
                .is_ok()
        );
        let printed = format!(
            "{:?}",
            Admitted::admit(
                negotiation,
                ClipboardFlow::ClientToHost,
                4,
                ClipboardKind::TextUtf8,
                b"hunter2".to_vec(),
                false,
            )
            .unwrap()
        );
        assert!(!printed.contains("hunter2"), "{printed}");
    }

    /// The whole check runs on the checker's thread and gives the item the
    /// inline check would; a malformed PNG comes back refused, with its
    /// sequence.
    #[test]
    fn the_checker_gives_what_the_inline_check_gives() {
        let checker = ClipboardChecker::start().unwrap();
        let image = png(64, 32);
        assert!(checker.submit(admit(1, ClipboardKind::ImagePng, &image)));
        let item = wait(&checker).expect("checked");
        assert_eq!(
            (item.sequence(), item.kind(), item.bytes()),
            (1, ClipboardKind::ImagePng, image.as_slice())
        );
        assert!(checker.submit(admit(2, ClipboardKind::ImagePng, b"not png")));
        assert_eq!(
            wait(&checker).map(|item| item.sequence()),
            Err(Refused {
                sequence: 2,
                kind: ClipboardKind::ImagePng,
                error: ItemError::Payload(ClipboardPayloadError::Malformed),
            })
        );
        assert!(checker.submit(admit(3, ClipboardKind::TextUtf8, b"hello")));
        assert_eq!(wait(&checker).map(|item| item.sequence()), Ok(3));
        assert_eq!(checker.checked(), 3);
    }

    /// Bounded and newest-wins: a burst of copies while one is being
    /// checked ends with the newest handed back, an older sequence is never
    /// taken after a newer one, and at most one result is ever held.
    #[test]
    fn a_burst_is_checked_newest_first_and_never_handed_back_out_of_order() {
        let checker = ClipboardChecker::start().unwrap();
        let image = png(1024, 1024);
        for sequence in 1..=20 {
            assert!(checker.submit(admit(sequence, ClipboardKind::ImagePng, &image)));
        }
        assert!(!checker.submit(admit(7, ClipboardKind::TextUtf8, b"old")));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut seen = Vec::new();
        while seen.last() != Some(&20) {
            assert!(std::time::Instant::now() < deadline, "{seen:?}");
            if let Some(outcome) = checker.try_next() {
                seen.push(outcome.expect("checked").sequence());
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(seen.windows(2).all(|pair| pair[0] < pair[1]), "{seen:?}");
        // At most the first one, perhaps one more, and the newest were
        // checked: never all twenty.
        assert!(checker.checked() < 5, "{}", checker.checked());
        assert!(checker.superseded() >= 15, "{}", checker.superseded());
    }

    /// The future wakes its task once a result is published.
    #[test]
    fn next_wakes_the_task_waiting_on_it() {
        struct Flag(std::sync::atomic::AtomicBool);
        impl std::task::Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let checker = ClipboardChecker::start().unwrap();
        let flag = Arc::new(Flag(std::sync::atomic::AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&flag));
        let mut context = Context::from_waker(&waker);
        let mut next = std::pin::pin!(checker.next());
        assert!(next.as_mut().poll(&mut context).is_pending());
        assert!(checker.submit(admit(1, ClipboardKind::TextUtf8, b"hello")));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !flag.0.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "never woken");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(matches!(
            next.as_mut().poll(&mut context),
            Poll::Ready(Ok(item)) if item.sequence() == 1
        ));
    }

    /// A Windows clipboard's image: the whole check and its `CF_DIBV5` from
    /// one decode, where checking the item and then converting it (the
    /// Windows Pier's inbound path on main) decoded the PNG twice. The item
    /// and the bitmap are exactly what the two calls give; text has no
    /// bitmap, and a malformed PNG is refused as the item's check refuses it.
    #[test]
    fn a_windows_image_is_checked_and_converted_in_one_decode() {
        use crate::clipboard::image::PNG_DECODES;
        let decodes = || PNG_DECODES.with(std::cell::Cell::get);
        let negotiation = both(8 * 1024 * 1024);
        let image = png(320, 200);
        let limits = crate::clipboard::ImageLimits {
            max_encoded_bytes: negotiation.policy().max_bytes,
            ..crate::clipboard::ImageLimits::default()
        };

        let before = decodes();
        let item = ClipboardItem::checked(
            negotiation,
            ClipboardFlow::ClientToHost,
            1,
            ClipboardKind::ImagePng,
            image.clone(),
            false,
        )
        .unwrap();
        let dib = crate::clipboard::png_to_dibv5(item.bytes(), limits).unwrap();
        assert_eq!(decodes() - before, 2, "main's path: check, then convert");

        let before = decodes();
        let prepared = WithDib::<ClipboardItem>::whole_check(
            admit(1, ClipboardKind::ImagePng, &image).with_dib(),
        )
        .unwrap();
        assert_eq!(decodes() - before, 1);
        assert_eq!(prepared.item().bytes(), item.bytes());
        assert_eq!(prepared.item().sequence(), 1);
        assert_eq!(prepared.dib(), Some(dib.as_slice()));

        let text = WithDib::<ClipboardItem>::whole_check(
            admit(2, ClipboardKind::TextUtf8, b"hello").with_dib(),
        )
        .unwrap();
        assert_eq!((text.item().bytes(), text.dib()), (&b"hello"[..], None));
        assert_eq!(
            WithDib::<ClipboardItem>::whole_check(
                admit(3, ClipboardKind::ImagePng, b"not png").with_dib()
            )
            .map(|prepared| prepared.item().sequence()),
            Err(ItemError::Payload(ClipboardPayloadError::Malformed))
        );
        let printed = format!("{prepared:?}");
        assert!(printed.contains("dib: Some("), "{printed}");
    }

    /// A host image on a Deck whose clipboard writes a bitmap (the Windows
    /// Deck): the whole check and its `CF_DIBV5` from one decode, where on
    /// main the session checked it and the window thread converted it (two
    /// decodes, the second on the Deck's window thread). A Deck that writes
    /// no bitmap gets none, from the same single decode; text never has one;
    /// a truncated host text is still taken as its prefix.
    #[test]
    fn a_host_image_for_a_bitmap_clipboard_is_checked_and_converted_in_one_decode() {
        use crate::clipboard::image::PNG_DECODES;
        let decodes = || PNG_DECODES.with(std::cell::Cell::get);
        let negotiation = both(8 * 1024 * 1024);
        let image = png(320, 200);
        let limits = crate::clipboard::ImageLimits {
            max_encoded_bytes: negotiation.policy().max_bytes,
            ..crate::clipboard::ImageLimits::default()
        };
        let received = |sequence, kind, bytes: &[u8], truncated| {
            Admitted::admit_received(negotiation, sequence, kind, bytes.to_vec(), truncated)
                .unwrap()
        };

        let before = decodes();
        let item = ReceivedHostItem::checked(
            negotiation,
            1,
            ClipboardKind::ImagePng,
            image.clone(),
            false,
        )
        .unwrap();
        let dib = crate::clipboard::png_to_dibv5(item.bytes(), limits).unwrap();
        assert_eq!(decodes() - before, 2, "main's path: check, then convert");

        let before = decodes();
        let prepared = WithDib::<ReceivedHostItem>::whole_check(
            received(1, ClipboardKind::ImagePng, &image, false).with_dib(true),
        )
        .unwrap();
        assert_eq!(decodes() - before, 1);
        assert_eq!(prepared.item().bytes(), item.bytes());
        assert_eq!(prepared.dib(), Some(dib.as_slice()));

        let before = decodes();
        let plain = WithDib::<ReceivedHostItem>::whole_check(
            received(2, ClipboardKind::ImagePng, &image, false).with_dib(false),
        )
        .unwrap();
        assert_eq!(decodes() - before, 1);
        assert_eq!((plain.item().sequence(), plain.dib()), (2, None));

        let text = WithDib::<ReceivedHostItem>::whole_check(
            received(3, ClipboardKind::TextUtf8, b"pref", true).with_dib(true),
        )
        .unwrap();
        assert!(text.item().truncated() && text.dib().is_none());
        assert_eq!(
            WithDib::<ReceivedHostItem>::whole_check(
                received(4, ClipboardKind::ImagePng, b"not png", false).with_dib(true)
            )
            .map(|prepared| prepared.item().sequence()),
            Err(ItemError::Payload(ClipboardPayloadError::Malformed))
        );
        let (item, dib) = prepared.into_parts();
        assert_eq!(
            (item.sequence(), dib.map(|dib| dib.len())),
            (1, Some(124 + 320 * 200 * 4))
        );
    }

    /// The thread ends once the checker is dropped, and nothing it held is
    /// handed on.
    #[test]
    fn dropping_the_checker_discards_what_waits() {
        let checker = ClipboardChecker::start().unwrap();
        let shared = Arc::downgrade(&checker.shared);
        assert!(checker.submit(admit(1, ClipboardKind::ImagePng, &png(256, 256))));
        drop(checker);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while shared.strong_count() > 0 {
            assert!(std::time::Instant::now() < deadline, "the thread lingers");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}
