// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The fan-out of one display's already-encoded output to its shares
//! (ADR 0037 item 4).
//!
//! A share receives exactly what the operator's Deck receives for a monitor:
//! the same bytes, sent a second time. Nothing here decodes, converts or
//! encodes, and **nothing here may wait for a share**: [`ShareFanout::offer`]
//! takes only locks that producers share among themselves, tries the
//! receiver-visible lock of each share without waiting for it, and treats a
//! contended or full share as one that fell behind: it drops to the next key
//! frame. A Pier does not call this directly: it installs the lane tap
//! (`arcen_session::share_driver`), which offers each record after the
//! operator's lane accepted it.
//!
//! [`classify_record`] is the one classifier that turns a record of the
//! operator's lanes into the `kind`, `key_frame` and monitor of an `offer`.
//!
//! # The policy
//!
//! Each share has its own bounded queue ([`ShareQueueConfig`], records and
//! bytes; the default admits one maximum legal record, [`MAX_SHARE_RECORD_BYTES`]).
//! When a record does not fit, or the share's receiver held its lock at that
//! moment, the share **drops to the next key frame**: everything queued is
//! discarded, the share is marked skipping, and it takes nothing that depends
//! on a picture it no longer has (video, canvas, refinement) until a key frame
//! arrives. A key frame that itself overflows the queue clears the queue and
//! starts the share afresh at that key frame. A new share starts skipping, so
//! it joins at a key frame. Pointer and audio records are independent of any
//! picture and are queued whenever there is room.
//!
//! The latest cursor image is **sticky**: the fan-out keeps it whether or not a
//! share is attached, a joining share gets it first, a share that drops to a
//! key frame gets it again, and no cursor position is queued ahead of an image
//! the share still owes. Neither queue cap is ever exceeded.
//!
//! Key frames asked for on a share's account are paced **per live share**
//! (once every [`KEY_FRAME_INTERVAL`], kept across a reconnect until
//! [`ShareFanout::forget_share`]). A share asks for none until its writer has
//! shown it can take records ([`ShareReceiver::writer_ready`]): a stalled
//! broker cannot make the operator's encoder emit extra key frames.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use arcen_protocol::cursor::{
    CursorAppearance, CursorImageCache, CursorImageId, decode_cursor_update,
};
use arcen_protocol::share::{ShareId, ShareStatsMsg};

mod classify;
pub use classify::{ShareRecordClass, classify_record};

/// How long a producer waits for a slot's lock before it counts the record as
/// lost. A receiver holds it only to move a handle, so this is a scheduling
/// blip, not a stall; the bound keeps the producer from ever waiting on a
/// share that is stuck.
const SLOT_LOCK_BUDGET: Duration = Duration::from_millis(2);

fn lock_briefly<'a, T>(
    lock: &'a Mutex<T>,
    stuck: &AtomicBool,
    on_wait: &dyn Fn(),
) -> Option<MutexGuard<'a, T>> {
    let mut announced = false;
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(guard) => {
                stuck.store(false, Ordering::Relaxed);
                return Some(guard);
            }
            Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => {
                if stuck.load(Ordering::Relaxed) {
                    return None;
                }
                if !announced {
                    announced = true;
                    on_wait();
                }
                if started.elapsed() >= SLOT_LOCK_BUDGET {
                    stuck.store(true, Ordering::Relaxed);
                    return None;
                }
                std::thread::yield_now();
            }
        }
    }
}

/// A key-frame decision not yet committed to the 2 s pacing: see
/// [`ShareFanout::key_frame_ticket`].
#[derive(Debug, Clone)]
#[must_use = "commit the ticket once the request was accepted"]
pub struct KeyFrameTicket {
    due: bool,
    waiting: Vec<ShareId>,
}

impl KeyFrameTicket {
    /// Whether a key frame should be requested now.
    #[must_use]
    pub fn is_due(&self) -> bool {
        self.due
    }
}

/// The least time between key frames the fan-out asks for on one share's
/// account (ADR 0037 item 4).
pub const KEY_FRAME_INTERVAL: Duration = Duration::from_secs(2);
/// The largest record a share carries: the media lanes' frame limit (64 MiB,
/// `BoundedTransportPolicy::max_media_payload_bytes`). A larger record cannot
/// be a legal lane frame.
pub const MAX_SHARE_RECORD_BYTES: usize = 64 * 1024 * 1024;
/// Records a share's queue holds by default.
pub const DEFAULT_MAX_RECORDS: usize = 512;
/// Bytes a share's queue holds by default: one maximum legal record and
/// 8 MiB of room beside it, so a key frame of any legal size is admitted.
pub const DEFAULT_MAX_BYTES: usize = MAX_SHARE_RECORD_BYTES + 8 * 1024 * 1024;

/// What a record is. Video, canvas and refinement records depend on the
/// pictures before them; pointer and audio records do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShareRecordKind {
    /// A video access unit with its frame header.
    Video,
    /// A canvas operation (ADR 0028).
    Canvas,
    /// Still-image refinement (ADR 0016).
    Refinement,
    /// A cursor position update.
    Pointer,
    /// The cursor's image (`CursorUpdate`). The fan-out keeps the latest one
    /// and gives it to a share first, before any position.
    CursorImage,
    /// An audio frame.
    Audio,
}

impl ShareRecordKind {
    const fn depends_on_the_picture(self) -> bool {
        matches!(self, Self::Video | Self::Canvas | Self::Refinement)
    }
}

/// The bytes of one record, shared among the shares that took it and with the
/// lane that carried it: a reference-counted handle, never a copy of a frame.
/// [`ShareBytes::new`] wraps any owner of the bytes (a `bytes::Bytes` of the
/// lane writer, say) and [`ShareBytes::downcast_ref`] gives it back.
#[derive(Clone)]
pub struct ShareBytes(Arc<dyn ShareBuffer>);

trait ShareBuffer: Send + Sync + 'static {
    fn bytes(&self) -> &[u8];
    fn as_any(&self) -> &dyn std::any::Any;
}

impl<B: AsRef<[u8]> + Send + Sync + 'static> ShareBuffer for B {
    fn bytes(&self) -> &[u8] {
        self.as_ref()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ShareBytes {
    /// Wraps `owner`, which keeps the bytes alive.
    #[must_use]
    pub fn new(owner: impl AsRef<[u8]> + Send + Sync + 'static) -> Self {
        Self(Arc::new(owner))
    }

    /// A copy of `bytes`.
    #[must_use]
    pub fn from_slice(bytes: &[u8]) -> Self {
        Self::new(Box::<[u8]>::from(bytes))
    }

    /// The owner given to [`Self::new`], if it is a `B`.
    #[must_use]
    pub fn downcast_ref<B: 'static>(&self) -> Option<&B> {
        self.0.as_any().downcast_ref::<B>()
    }

    /// Whether both handles are the same allocation.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::ops::Deref for ShareBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.0.bytes()
    }
}

impl std::fmt::Debug for ShareBytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "ShareBytes({} bytes)", self.len())
    }
}

impl PartialEq for ShareBytes {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for ShareBytes {}

/// One record as the operator's Deck receives it, shared among the shares
/// that took it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareRecord {
    pub kind: ShareRecordKind,
    /// Whether a viewer can start here: a video key frame, a canvas full
    /// repaint. Only meaningful on a record that depends on the picture.
    pub key_frame: bool,
    /// The serialized record, byte for byte what the operator received.
    pub bytes: ShareBytes,
}

/// The bounds of one share's queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareQueueConfig {
    max_records: usize,
    max_bytes: usize,
}

impl ShareQueueConfig {
    /// A queue of at most `max_records` records and `max_bytes` bytes; both
    /// are raised to at least 1.
    #[must_use]
    pub const fn new(max_records: usize, max_bytes: usize) -> Self {
        Self {
            max_records: if max_records == 0 { 1 } else { max_records },
            max_bytes: if max_bytes == 0 { 1 } else { max_bytes },
        }
    }
}

impl Default for ShareQueueConfig {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_RECORDS, DEFAULT_MAX_BYTES)
    }
}

/// What one share's queue has done.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShareQueueStats {
    /// Records handed to the sender.
    pub sent_records: u64,
    /// Bytes handed to the sender.
    pub sent_bytes: u64,
    /// Times the share fell behind and dropped to the next key frame.
    pub dropped_to_key_frame: u64,
    /// Records discarded in those times (and while skipping).
    pub dropped_records: u64,
    /// Records waiting now.
    pub queue_depth: u32,
    /// Whether the share is dropping records until a key frame.
    pub skipping: bool,
}

impl ShareQueueStats {
    /// The `share_stats` record for the Deck on the session control lane:
    /// [`Self::message`] naming the share, once a second (ADR 0037 item 4.3).
    #[must_use]
    pub fn message_for(&self, share_id: &ShareId) -> ShareStatsMsg {
        self.message().for_share(share_id.clone())
    }

    /// The `share_stats` record to send on the share connection.
    #[must_use]
    pub fn message(&self) -> ShareStatsMsg {
        ShareStatsMsg::new(
            self.sent_records,
            self.sent_bytes,
            self.dropped_to_key_frame,
            self.dropped_records,
            self.queue_depth,
            self.skipping,
        )
    }
}

type Wake = Arc<dyn Fn() + Send + Sync>;

/// Four independent facts about one share, not a state machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(Default)]
struct SlotState {
    queue: VecDeque<ShareRecord>,
    queued_bytes: usize,
    skipping: bool,
    needs_key_frame: bool,
    /// The share owes the sticky cursor image and could not hold it beside
    /// the record that caused the reset: no position is queued until sent.
    owes_image: bool,
    /// Whether the writer has shown it takes records since the share fell
    /// behind: only a live share asks for a key frame.
    drained: bool,
    /// Times the share was reset to the next key frame: a change wakes its
    /// writer even when nothing was queued.
    resets: u64,
    /// The cursor images this receiver holds, mirrored with the operator
    /// lane's own cache rules: an update that only references one of them is
    /// passed through as the operator sent it.
    images: CursorImageCache<()>,
    stats: ShareQueueStats,
}

/// A cursor update that names an image: see [`ShareFanout::offer_cursor_update`].
#[derive(Debug, Clone)]
pub struct CursorOffer {
    /// The image the update shows.
    pub id: CursorImageId,
    /// Its size, for the receiver-cache weight.
    pub width: u16,
    pub height: u16,
    /// Whether the operator's own record carries the image inline.
    pub inline: bool,
    /// The same update with the image inline, for a receiver without it.
    pub resolved: ShareBytes,
}

struct Slot {
    state: Mutex<SlotState>,
    ready: Condvar,
    closed: AtomicBool,
    /// Set by a producer that could not take the lock without waiting: the
    /// share missed a record and must resynchronise.
    lost: AtomicBool,
    /// Records with a sequence at or below this were handed over before the
    /// share attached: a stale key frame never seeds it.
    since_seq: u64,
    /// The last wait for the state lock ran out: until it is taken once, the
    /// producer does not wait for this slot at all.
    stuck: AtomicBool,
    /// The fan-out's sticky cursor image, for a reseed on loss.
    sticky: Arc<Mutex<Option<ShareBytes>>>,
    open: Arc<AtomicUsize>,
    config: ShareQueueConfig,
    wake: Option<Wake>,
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sticky(&self) -> Option<ShareBytes> {
        self.sticky
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Applies a loss a producer could not apply itself (it found the lock
    /// held): the share resynchronises at the next key frame, with the cursor
    /// image restored first, exactly once.
    fn settle(&self, state: &mut SlotState, garbage: &mut Vec<ShareRecord>) {
        if self.lost.swap(false, Ordering::AcqRel) {
            state.reset(garbage);
            state.stats.dropped_records += 1;
            let sticky = self.sticky();
            state.reseed(sticky.as_ref(), self.config, 0, 0);
        }
    }
}

impl SlotState {
    fn fits(&self, config: ShareQueueConfig, len: usize) -> bool {
        self.queue.len() < config.max_records
            && self.queued_bytes.saturating_add(len) <= config.max_bytes
    }

    fn image_fits_beside(
        &self,
        image: &ShareBytes,
        config: ShareQueueConfig,
        extra_records: usize,
        extra_bytes: usize,
    ) -> bool {
        self.queue.len() + 1 + extra_records <= config.max_records
            && self
                .queued_bytes
                .saturating_add(image.len())
                .saturating_add(extra_bytes)
                <= config.max_bytes
    }

    fn push(&mut self, kind: ShareRecordKind, key_frame: bool, bytes: ShareBytes) {
        if kind == ShareRecordKind::CursorImage {
            // An inline image that is queued (a seed included) is held from
            // here: a reference after it needs no second copy, and a reset
            // forgets it together with the queue.
            if let Ok(update) = decode_cursor_update(&bytes) {
                if let CursorAppearance::Image(image) = &update.appearance {
                    if image.inline_png.is_some() {
                        let weight = CursorImageCache::<()>::weight(image.width, image.height);
                        self.images.insert(image.id, weight, ());
                    }
                }
            }
        }
        self.queued_bytes += bytes.len();
        self.queue.push_back(ShareRecord {
            kind,
            key_frame,
            bytes,
        });
    }

    /// Discards everything queued (into `garbage`, freed after the locks are
    /// released) and marks the share as skipping to the next key frame.
    fn reset(&mut self, garbage: &mut Vec<ShareRecord>) {
        self.stats.dropped_records += self.queue.len() as u64;
        garbage.extend(self.queue.drain(..));
        self.queued_bytes = 0;
        if !self.skipping {
            self.stats.dropped_to_key_frame += 1;
        }
        self.skipping = true;
        self.needs_key_frame = true;
        self.drained = false;
        self.resets += 1;
        self.images = CursorImageCache::default();
    }

    /// Puts the sticky image first in an empty queue when it fits beside the
    /// `extra` record the caller is about to add; otherwise the share owes it.
    fn reseed(
        &mut self,
        sticky: Option<&ShareBytes>,
        config: ShareQueueConfig,
        extra_records: usize,
        extra_bytes: usize,
    ) {
        let Some(image) = sticky else {
            self.owes_image = false;
            return;
        };
        if self.queue.is_empty()
            && self.image_fits_beside(image, config, extra_records, extra_bytes)
        {
            self.push(ShareRecordKind::CursorImage, false, image.clone());
            self.owes_image = false;
        } else {
            self.owes_image = true;
        }
    }

    fn offer(
        &mut self,
        config: ShareQueueConfig,
        record: &ShareRecord,
        sticky: Option<&ShareBytes>,
        garbage: &mut Vec<ShareRecord>,
    ) -> bool {
        let (kind, key_frame, bytes) = (record.kind, record.key_frame, &record.bytes);
        if kind == ShareRecordKind::CursorImage && self.owes_image {
            // A cursor update (possibly only a reference to an image the
            // receiver never got) is never queued ahead of the share's
            // self-contained image: the sticky one takes its place.
            self.reseed(sticky, config, 0, 0);
            return !self.owes_image;
        }
        let picture = kind.depends_on_the_picture();
        let starts_a_view = picture && key_frame;
        if picture && self.skipping && !key_frame {
            self.stats.dropped_records += 1;
            return false;
        }
        if kind == ShareRecordKind::Pointer && self.owes_image {
            // The image first, or no position at all.
            match sticky {
                Some(image) if self.image_fits_beside(image, config, 1, bytes.len()) => {
                    self.push(ShareRecordKind::CursorImage, false, image.clone());
                    self.owes_image = false;
                }
                _ => {
                    self.stats.dropped_records += 1;
                    return false;
                }
            }
        }
        let fits = self.queue.len() < config.max_records
            && self.queued_bytes.saturating_add(bytes.len()) <= config.max_bytes;
        if !fits {
            self.reset(garbage);
            if kind == ShareRecordKind::CursorImage {
                // The replacement image is the sticky one: it goes first.
                self.reseed(Some(bytes), config, 0, 0);
                return true;
            }
            if !(starts_a_view && bytes.len() <= config.max_bytes) {
                self.stats.dropped_records += 1;
                self.reseed(sticky, config, 0, 0);
                return false;
            }
            // A key frame starts the share afresh; the image only if both
            // caps still hold with the frame beside it.
            self.reseed(sticky, config, 1, bytes.len());
        }
        if starts_a_view {
            self.skipping = false;
            self.needs_key_frame = false;
        }
        self.push(kind, key_frame, bytes.clone());
        true
    }
}

struct ProducerSlot {
    slot: Arc<Slot>,
    share_id: ShareId,
}

/// State only producers touch: no receiver ever takes this lock.
struct ProducerSide {
    slots: Vec<ProducerSlot>,
    /// When a key frame was last granted on a live share's account.
    grants: HashMap<ShareId, Instant>,
}

/// One monitor's shares. See the module documentation.
pub struct ShareFanout {
    side: Mutex<ProducerSide>,
    sticky: Arc<Mutex<Option<ShareBytes>>>,
    /// Slots that take records; zero is the whole cost of no share.
    open: Arc<AtomicUsize>,
    config: ShareQueueConfig,
    /// Test hook: runs when a producer starts waiting for a slot's lock.
    #[cfg(test)]
    wait_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl std::fmt::Debug for ShareFanout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ShareFanout")
            .field("shares", &self.open.load(Ordering::Relaxed))
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Default for ShareFanout {
    fn default() -> Self {
        Self::new(ShareQueueConfig::default())
    }
}

impl ShareFanout {
    /// A fan-out whose every share's queue has `config`'s bounds.
    #[must_use]
    pub fn new(config: ShareQueueConfig) -> Self {
        Self {
            side: Mutex::new(ProducerSide {
                slots: Vec::new(),
                grants: HashMap::new(),
            }),
            sticky: Arc::new(Mutex::new(None)),
            open: Arc::new(AtomicUsize::new(0)),
            config,
            #[cfg(test)]
            wait_hook: Mutex::new(None),
        }
    }

    fn side(&self) -> MutexGuard<'_, ProducerSide> {
        self.side.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Shares attached now.
    #[must_use]
    pub fn share_count(&self) -> usize {
        self.open.load(Ordering::Acquire)
    }

    /// [`Self::offer_shared`] with a copy of `bytes`. For a cursor image the
    /// copy is also the sticky image (it must be self-contained).
    pub fn offer(&self, kind: ShareRecordKind, key_frame: bool, bytes: &[u8]) {
        if kind != ShareRecordKind::CursorImage && self.open.load(Ordering::Acquire) == 0 {
            return;
        }
        let bytes = ShareBytes::from_slice(bytes);
        if kind == ShareRecordKind::CursorImage {
            self.set_sticky(Some(bytes.clone()));
        }
        self.offer_shared(kind, key_frame, bytes);
    }

    /// Offers one record of the monitor to every share. **Never waits for a
    /// share**: the share's own lock is only tried, and a share that cannot
    /// take the record now drops to the next key frame (and is woken, so its
    /// writer notices even with nothing queued). Nothing is copied: `bytes`
    /// is a handle. Does nothing when no share is attached.
    pub fn offer_shared(&self, kind: ShareRecordKind, key_frame: bool, bytes: ShareBytes) {
        self.offer_sequenced(kind, key_frame, bytes, u64::MAX);
    }

    /// [`Self::offer_shared`] for a record with handoff sequence `seq`: a share
    /// attached with [`Self::add_share_since`] takes only records after its
    /// cutoff, so a stale record never seeds a replacement receiver.
    pub fn offer_sequenced(
        &self,
        kind: ShareRecordKind,
        key_frame: bool,
        bytes: ShareBytes,
        seq: u64,
    ) {
        self.offer_inner(kind, key_frame, bytes, None, seq);
    }

    /// Offers a cursor update that shows an image. A share that holds the
    /// image (by the operator lane's cache rules) gets `original`, the
    /// operator's record, byte for byte; one that does not (a new share, one
    /// that was reset) gets `offer.resolved`, the same update with the image
    /// inline. Not cut off by attach sequences.
    #[doc(hidden)]
    pub fn offer_cursor_update(&self, original: ShareBytes, offer: &CursorOffer) {
        self.offer_inner(
            ShareRecordKind::CursorImage,
            false,
            original,
            Some(offer),
            u64::MAX,
        );
    }

    fn offer_inner(
        &self,
        kind: ShareRecordKind,
        key_frame: bool,
        bytes: ShareBytes,
        cursor: Option<&CursorOffer>,
        seq: u64,
    ) {
        if self.open.load(Ordering::Acquire) == 0 {
            return;
        }
        let record = ShareRecord {
            kind,
            key_frame,
            bytes,
        };
        let resolved = cursor.map(|offer| ShareRecord {
            kind,
            key_frame,
            bytes: offer.resolved.clone(),
        });
        let mut garbage = Vec::new();
        let mut woken: Vec<Arc<Slot>> = Vec::new();
        // The producer lock is held only to copy the slot handles: no wait,
        // settle, wake or reclaim happens under it, so the relay's ticket and
        // commit calls never queue behind a slow share.
        let slots: Vec<Arc<Slot>> = {
            let mut side = self.side();
            if side
                .slots
                .iter()
                .any(|entry| entry.slot.closed.load(Ordering::Acquire))
            {
                side.slots
                    .retain(|entry| !entry.slot.closed.load(Ordering::Acquire));
            }
            side.slots
                .iter()
                .map(|entry| Arc::clone(&entry.slot))
                .collect()
        };
        let sticky = self.sticky();
        for slot in &slots {
            if seq <= slot.since_seq {
                continue;
            }
            let Some(mut state) = lock_briefly(&slot.state, &slot.stuck, &|| self.waiting()) else {
                // The record is missed: say so, and wake the writer
                // so it applies the loss even if nothing else comes.
                slot.lost.store(true, Ordering::Release);
                woken.push(Arc::clone(slot));
                continue;
            };
            slot.settle(&mut state, &mut garbage);
            let resets = state.resets;
            let chosen = match (cursor, &resolved) {
                (Some(offer), Some(inline)) if !offer.inline => {
                    // The bare reference only when the image is held and the
                    // record fits: a reset would discard the image with the
                    // queue, so then the update goes with the image inline.
                    if state.images.touch(offer.id).is_some()
                        && state.fits(slot.config, record.bytes.len())
                    {
                        &record
                    } else {
                        inline
                    }
                }
                _ => &record,
            };
            let queued = state.offer(slot.config, chosen, sticky.as_ref(), &mut garbage);
            if let (true, Some(offer)) = (queued, cursor) {
                let weight = CursorImageCache::<()>::weight(offer.width, offer.height);
                state.images.insert(offer.id, weight, ());
            }
            let reset = state.resets != resets;
            drop(state);
            if queued || reset {
                woken.push(Arc::clone(slot));
            }
        }
        for slot in &woken {
            slot.ready.notify_one();
            if let Some(wake) = &slot.wake {
                wake();
            }
        }
        drop(garbage);
    }

    #[cfg(test)]
    fn waiting(&self) {
        let hook = self
            .wait_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(not(test))]
    #[allow(clippy::unused_self)]
    fn waiting(&self) {}

    /// Replaces the sticky cursor image: a self-contained record (an inline
    /// image, never a reference to a cache the receiver may not hold). A
    /// joining share is seeded with it first.
    pub fn set_sticky(&self, image: Option<ShareBytes>) {
        *self.sticky.lock().unwrap_or_else(PoisonError::into_inner) = image;
    }

    fn sticky(&self) -> Option<ShareBytes> {
        self.sticky
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Records were lost before they reached this fan-out (a handoff that was
    /// full): every share resynchronises at the next key frame and is woken.
    pub fn mark_lost(&self) {
        let mut garbage = Vec::new();
        let slots: Vec<Arc<Slot>> = {
            let side = self.side();
            side.slots
                .iter()
                .map(|entry| Arc::clone(&entry.slot))
                .collect()
        };
        let sticky = self.sticky();
        for slot in &slots {
            if slot.closed.load(Ordering::Acquire) {
                continue;
            }
            {
                let mut state = slot.lock();
                state.reset(&mut garbage);
                state.stats.dropped_records += 1;
                state.reseed(sticky.as_ref(), slot.config, 0, 0);
            }
            slot.ready.notify_one();
            if let Some(wake) = &slot.wake {
                wake();
            }
        }
        drop(garbage);
    }

    /// Whether the encoder should force a key frame now: the operator's own
    /// wish (`operator_requested`), or a share's need (a new share, one that
    /// fell behind and whose writer is ready again, one the broker asked
    /// for), at most once every [`KEY_FRAME_INTERVAL`] per live share. A
    /// share's need is met by whichever key frame comes first, so the
    /// operator's own request satisfies it and costs nothing extra. Never
    /// waits for a share.
    #[must_use]
    pub fn key_frame_due(&self, operator_requested: bool, now: Instant) -> bool {
        let ticket = self.key_frame_ticket(operator_requested, now);
        let due = ticket.is_due();
        self.commit_key_frame(ticket, now);
        due
    }

    /// The first step of the two-step form of [`Self::key_frame_due`]: decides
    /// but commits no pacing. Make the request, and call
    /// [`Self::commit_key_frame`] once the encoder or agent accepted it; a
    /// request that was refused is then asked again at the next frame instead
    /// of waiting out [`KEY_FRAME_INTERVAL`].
    pub fn key_frame_ticket(&self, operator_requested: bool, now: Instant) -> KeyFrameTicket {
        if self.open.load(Ordering::Acquire) == 0 {
            return KeyFrameTicket {
                due: operator_requested,
                waiting: Vec::new(),
            };
        }
        let side = self.side();
        let mut due = operator_requested;
        let mut waiting = Vec::new();
        for entry in &side.slots {
            if entry.slot.closed.load(Ordering::Acquire) {
                continue;
            }
            let mut garbage = Vec::new();
            let (needs, ready) = match entry.slot.state.try_lock() {
                Ok(mut state) => {
                    entry.slot.settle(&mut state, &mut garbage);
                    (state.needs_key_frame, state.drained)
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    let state = poisoned.into_inner();
                    (state.needs_key_frame, state.drained)
                }
                Err(TryLockError::WouldBlock) => continue,
            };
            drop(garbage);
            if !needs {
                continue;
            }
            let paced = side
                .grants
                .get(&entry.share_id)
                .is_none_or(|last| now.saturating_duration_since(*last) >= KEY_FRAME_INTERVAL);
            if ready && paced {
                due = true;
            }
            waiting.push(entry.share_id.clone());
        }
        KeyFrameTicket { due, waiting }
    }

    /// The second step: the request of `ticket` was accepted at `now`, so the
    /// shares it served are paced from here. Does nothing for a ticket that
    /// was not due.
    pub fn commit_key_frame(&self, ticket: KeyFrameTicket, now: Instant) {
        if !ticket.due || ticket.waiting.is_empty() {
            return;
        }
        let mut side = self.side();
        for share_id in ticket.waiting {
            // A share that ended meanwhile is not re-added.
            if side.slots.iter().any(|entry| entry.share_id == share_id) {
                side.grants.insert(share_id, now);
            }
        }
    }

    /// The share ended for good: its key-frame pacing is forgotten. (A
    /// receiver replaced by a reconnect keeps it.)
    pub fn forget_share(&self, share_id: &ShareId) {
        self.side().grants.remove(share_id);
    }

    /// Attaches `share_id`'s receiver and returns it. The share starts
    /// skipping: it joins at the next key frame, which the next
    /// [`Self::key_frame_due`] asks for (paced since the share's last grant).
    #[must_use]
    pub fn add_share(&self, share_id: &ShareId) -> ShareReceiver {
        self.add(share_id, 0, None)
    }

    /// [`Self::add_share`], with `wake` called (outside every lock, and it
    /// must not block) whenever a record is queued: a Pier's async sender
    /// passes `Notify::notify_one`.
    #[must_use]
    pub fn add_share_with_wake(
        &self,
        share_id: &ShareId,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> ShareReceiver {
        self.add(share_id, 0, Some(Arc::new(wake)))
    }

    /// [`Self::add_share_with_wake`] for a share that takes only records with a
    /// handoff sequence above `since` (see [`Self::offer_sequenced`]).
    #[must_use]
    pub fn add_share_since(
        &self,
        share_id: &ShareId,
        since: u64,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> ShareReceiver {
        self.add(share_id, since, Some(Arc::new(wake)))
    }

    fn add(&self, share_id: &ShareId, since: u64, wake: Option<Wake>) -> ShareReceiver {
        let mut side = self.side();
        let mut initial = SlotState {
            skipping: true,
            needs_key_frame: true,
            drained: true,
            ..SlotState::default()
        };
        let sticky = self.sticky();
        initial.reseed(sticky.as_ref(), self.config, 0, 0);
        let slot = Arc::new(Slot {
            state: Mutex::new(initial),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
            lost: AtomicBool::new(false),
            since_seq: since,
            stuck: AtomicBool::new(false),
            sticky: Arc::clone(&self.sticky),
            open: Arc::clone(&self.open),
            config: self.config,
            wake,
        });
        side.slots
            .retain(|entry| !entry.slot.closed.load(Ordering::Acquire));
        side.slots.push(ProducerSlot {
            slot: Arc::clone(&slot),
            share_id: share_id.clone(),
        });
        self.open.fetch_add(1, Ordering::AcqRel);
        ShareReceiver { slot }
    }
}

/// The receiving end of one share: its sender task drains it. Dropping it
/// removes the share from the fan-out.
pub struct ShareReceiver {
    slot: Arc<Slot>,
}

impl std::fmt::Debug for ShareReceiver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ShareReceiver")
            .field("stats", &self.stats())
            .finish()
    }
}

impl ShareReceiver {
    fn take(state: &mut SlotState) -> Option<ShareRecord> {
        let record = state.queue.pop_front()?;
        state.queued_bytes -= record.bytes.len();
        state.drained = true;
        Some(record)
    }

    /// The next record, or `None` when the queue is empty. Never waits.
    #[must_use]
    pub fn try_next(&self) -> Option<ShareRecord> {
        let mut state = self.slot.lock();
        self.settle(&mut state);
        Self::take(&mut state)
    }

    /// Applies a loss a producer could not (the share's lock was held when a
    /// record came): the queue is dropped, the share skips to the next key
    /// frame and the cursor image is restored first. The writer's wake
    /// reaches here even when nothing else is ever offered.
    fn settle(&self, state: &mut SlotState) {
        let mut garbage = Vec::new();
        self.slot.settle(state, &mut garbage);
        drop(garbage);
    }

    /// The writer's lane accepted `record`: it counts as sent (a record taken
    /// but still pending, or refused, does not).
    pub fn note_sent(&self, record: &ShareRecord) {
        let mut state = self.slot.lock();
        state.stats.sent_records += 1;
        state.stats.sent_bytes += record.bytes.len() as u64;
    }

    /// The next record, waiting up to `timeout` for one (for a sender on its
    /// own thread; an async sender uses [`ShareFanout::add_share_with_wake`]
    /// and [`Self::try_next`]).
    #[must_use]
    pub fn next_blocking(&self, timeout: Duration) -> Option<ShareRecord> {
        let deadline = Instant::now() + timeout;
        let mut state = self.slot.lock();
        loop {
            self.settle(&mut state);
            if let Some(record) = Self::take(&mut state) {
                return Some(record);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            state = self
                .slot
                .ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// What the queue has done: the numbers of a `share_stats` record.
    #[must_use]
    pub fn stats(&self) -> ShareQueueStats {
        let state = self.slot.lock();
        ShareQueueStats {
            queue_depth: u32::try_from(state.queue.len()).unwrap_or(u32::MAX),
            skipping: state.skipping,
            ..state.stats
        }
    }

    /// The share's writer completed a write: it can take records, so the
    /// share may ask for a key frame again. Independent of popping a record,
    /// so a share whose queue the reset emptied still recovers.
    pub fn writer_ready(&self) {
        let mut state = self.slot.lock();
        self.settle(&mut state);
        state.drained = true;
    }

    /// The broker sent `share_keyframe_request`: this share needs a key
    /// frame. Coalesced with what it already needed, and paced by
    /// [`ShareFanout::key_frame_due`]. A broker that asks is alive, so the
    /// request also lifts the hold on a share that had not drained.
    pub fn request_keyframe(&self) {
        let mut state = self.slot.lock();
        state.needs_key_frame = true;
        state.drained = true;
    }

    /// Holds the share's lock until the guard drops: a test pins the
    /// consumer in its critical section and requires the producer to go on.
    #[cfg(test)]
    fn pin(&self) -> MutexGuard<'_, SlotState> {
        self.slot.lock()
    }
}

impl Drop for ShareReceiver {
    fn drop(&mut self) {
        if !self.slot.closed.swap(true, Ordering::AcqRel) {
            self.slot.open.fetch_sub(1, Ordering::AcqRel);
        }
        let queue = {
            let mut state = self.slot.lock();
            state.queued_bytes = 0;
            std::mem::take(&mut state.queue)
        };
        drop(queue);
    }
}

#[cfg(test)]
mod tests;
