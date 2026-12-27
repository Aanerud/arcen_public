// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#![allow(unsafe_code)]

//! The macOS adapter for the shared attached-desk rule
//! (`arcen_session::console_session::attached_desk`, #843): while a Deck's
//! displays are attached, the Deck's primary is the main display and every
//! desk display mirrors it.
//!
//! The handshake only plans the arrangement; once the lock guard is armed
//! and the attachment recorded (shared `ATTACH_STEPS`, A1-03), one
//! CoreGraphics display-configuration transaction places the Pier's
//! displays (the Deck's primary at the origin) and makes each desk display
//! a mirror of the primary (`CGConfigureDisplayMirrorOfDisplay(desk,
//! primary)`): the Pier's display is the mirror set's master, so it keeps
//! its picture and stays capturable. It is completed with
//! `kCGConfigureForSession`, never `kCGConfigurePermanently`, so macOS saves
//! no mirror set or main display against the Pier's display identity, and
//! read back (the primary is main, each desk display mirrors it). A private
//! desk is never mirrored (F-01): the handshake moves it beside the Deck's
//! displays before `desk_privacy` darkens it ([`lead_private_desk`]).
//!
//! Given back on every ending: dropping [`DeskArrangement`] (the clean
//! hand-back, before the Pier's displays go) gives each desk display the
//! mirror set it had; after an agent that died, the lock guard and the
//! restarted agent take a desk display out of a mirror set whose master was
//! the Pier's or is gone ([`release_left_behind`]), back into the mirror
//! set it had, which the arrangement keeps beside the attachment record
//! until it is given back (F-03). `display_truth`'s
//! `RestoreCheck` then puts the desk displays' places, and so the main
//! display, back.

use std::time::{Duration, Instant};

use arcen_session::console_session::attached_desk::{
    DeskDisplay, DeskDisplays, DeskMirror, MirrorMaster, give_back, left_behind, mirrors_text,
    parse_mirrors, plan_desk, plan_private_desk, restored_master,
};
use arcen_session::console_session::owner_death::OwnerDeathCover;

const MEDIA: &str = arcen_telemetry::names::target::MEDIA;

/// Whether the Deck being served does not have the desktop's main display
/// (the health statistics' `HostNotice::HostDisplayMain`).
static HOST_DISPLAY_MAIN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Notes, once the desk is arranged or left as it was, whether `primary`,
/// the Deck's primary, is the main display; `None` when no display of the
/// Pier's own serves the Deck.
pub fn note_main_display(primary: Option<u32>) {
    HOST_DISPLAY_MAIN.store(
        primary.is_some_and(|primary| !is_main(primary)),
        std::sync::atomic::Ordering::Release,
    );
}

/// Whether the Deck is to be told that the host kept its own main display.
#[must_use]
pub fn host_display_is_main() -> bool {
    HOST_DISPLAY_MAIN.load(std::sync::atomic::Ordering::Acquire)
}

/// Makes `primary`, a display just made for the Deck, the main display of a
/// private desk (shared `plan_private_desk`, #1106). Called before the desk
/// is darkened: a transaction resets the transfer tables that keep it dark,
/// so one made later lights it until it is darkened again. Nothing is kept to give back: macOS puts the
/// desk's displays back when the Deck's are gone, after a dead agent too, and
/// `display_truth` proves it. A desk that could not be arranged keeps its
/// main display, which the Deck is told ([`note_main_display`]).
pub fn lead_private_desk(desk: DeskDisplays, primary: u32) {
    match lead(desk, primary) {
        Ok(None) => {}
        Ok(Some(places)) => tracing::info!(
            target: MEDIA,
            main = primary,
            ?places,
            "the Deck's primary display is the main display beside the private desk"
        ),
        Err(reason) => tracing::warn!(
            target: MEDIA,
            %reason,
            "the Deck's primary display could not be made the main display"
        ),
    }
}

fn lead(desk: DeskDisplays, primary: u32) -> Result<Option<Vec<(u32, i32, i32)>>, String> {
    let displays = online()?
        .into_iter()
        .map(|id| {
            let display = DeskDisplay {
                id,
                pier_virtual: crate::display_mirror::is_pier_display(id),
                mirrors: master_of(id),
            };
            place(id).map(|(x, y)| (display, x, y))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| "a display has no place to read".to_owned())?;
    let Some(plan) = plan_private_desk(desk, &primary, &displays) else {
        return Ok(None);
    };
    // macOS remembers the arrangement of a Deck it has seen.
    if is_main(primary) && plan.released.is_empty() {
        return Ok(Some(plan.origins));
    }
    // An earlier attachment's desk, unlocked behind its lock screen: moving
    // it would light it.
    if crate::desk_privacy::desk_is_dark() {
        return Err("the desk is dark already, and moving it would light it".to_owned());
    }
    let released = plan.released.iter().map(|&display| (display, NO_DISPLAY));
    configure(&plan.origins, released)?;
    let deadline = Instant::now() + READ_BACK;
    while !is_main(primary) || plan.released.iter().any(|&id| master_of(id).is_some()) {
        if Instant::now() >= deadline {
            return Err("the arrangement did not read back".to_owned());
        }
        std::thread::sleep(READ_BACK_POLL);
    }
    Ok(Some(plan.origins))
}

/// How long the arrangement may take to read back.
const READ_BACK: Duration = Duration::from_secs(3);
const READ_BACK_POLL: Duration = Duration::from_millis(100);
/// How many times a give-back is made while it fails, and how long apart.
const GIVE_BACK_ATTEMPTS: u32 = 3;
const GIVE_BACK_RETRY: Duration = Duration::from_secs(1);

/// The desk arranged around one attachment's displays: planned by the
/// handshake, which changes nothing at the desk, and applied
/// ([`Self::arrange`]) only once the attachment is recorded (shared
/// `ATTACH_STEPS`, A1-03). Dropping an applied one gives each desk display
/// back the mirror set it had and the Pier's displays the places they had,
/// in one transaction, so an arrangement that did not read back leaves
/// nothing of itself behind.
#[derive(Debug)]
pub struct DeskArrangement {
    main: u32,
    /// The Pier's displays' places, the Deck's primary at the origin.
    origins: Vec<(u32, i32, i32)>,
    mirrored: Vec<DeskMirror<u32>>,
    /// The session's displays' places before the arrangement.
    places_before: Vec<(u32, i32, i32)>,
    /// Whether the desk was changed, and so is given back.
    applied: bool,
}

impl DeskArrangement {
    /// Plans the desk as `desk` says around `session`, the attachment's own
    /// displays, with `primary`, the Deck's primary among them, as the main
    /// display; nothing at the desk changes before [`Self::arrange`].
    /// `Ok(None)` when nothing at the desk would be changed.
    ///
    /// # Errors
    ///
    /// Why the desk could not be read.
    pub fn apply(
        desk: DeskDisplays,
        primary: u32,
        session: &[u32],
    ) -> Result<Option<Self>, String> {
        if !desk.arranges() {
            return Ok(None);
        }
        let places = session
            .iter()
            .map(|&display_id| place(display_id).map(|(x, y)| (display_id, x, y)))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| "a display of the session has no place to read".to_owned())?;
        // An unread display list is an error, never an empty desk: an empty
        // one would plan no mirror and read back as proved.
        let displays = online()?
            .into_iter()
            .map(|display_id| DeskDisplay {
                id: display_id,
                pier_virtual: crate::display_mirror::is_pier_display(display_id),
                mirrors: master_of(display_id),
            })
            .collect::<Vec<_>>();
        let Some(plan) = plan_desk(desk, &primary, &places, &displays) else {
            return Ok(None);
        };
        Ok(Some(Self {
            main: primary,
            origins: plan.origins,
            mirrored: plan.mirrors,
            places_before: places,
            applied: false,
        }))
    }

    /// Arranges the planned desk once `cover` holds the attachment record
    /// that a recovery after this agent dies is keyed on (shared
    /// `mirrors_desk`); without one the desk is left as it is.
    ///
    /// # Errors
    ///
    /// Why the arrangement was not made or not read back; whatever was
    /// applied is given back, or still owed ([`Self::owes_desk`]).
    pub fn arrange(&mut self, cover: OwnerDeathCover) -> Result<(), String> {
        let arranged = self.arrange_desk(cover);
        if arranged.is_err() {
            let _ = self.give_back();
        }
        arranged
    }

    /// [`Self::arrange`], then `place` takes the places from the window
    /// server, all or none: a miss gives the desk back. After any failure
    /// `place` reads again, where the displays are now. `Some` while the desk
    /// is owed a give-back. `true`: it is owed and that reading failed too, so
    /// nobody knows where the displays are and no input may start.
    #[must_use]
    pub fn arrange_and_place(
        mut self,
        cover: OwnerDeathCover,
        mut place: impl FnMut() -> bool,
    ) -> (Option<Self>, bool) {
        let mut unread = false;
        let arranged = self.arrange(cover).and_then(|()| {
            if place() {
                return Ok(());
            }
            let _ = self.give_back();
            Err("a display's new place did not read back".to_owned())
        });
        if let Err(reason) = arranged {
            tracing::warn!(
                target: MEDIA,
                %reason,
                still_owed = self.owes_desk(),
                "the desk could not be arranged"
            );
            if !place() {
                // A desk given back is where the handshake read it.
                unread = self.owes_desk();
                tracing::warn!(
                    target: MEDIA,
                    still_owed = unread,
                    "a display's place did not read back"
                );
            }
        }
        (self.owes_desk().then_some(self), unread)
    }

    /// Whether the desk is still arranged, or still owed its own mirror
    /// sets after a give-back that failed: the owner keeps it for the
    /// hand-back, which gives it to the lock guard's recovery.
    #[must_use]
    pub const fn owes_desk(&self) -> bool {
        self.applied
    }

    fn arrange_desk(&mut self, cover: OwnerDeathCover) -> Result<(), String> {
        if !arcen_session::console_session::attached_desk::mirrors_desk(cover) {
            return Err(format!("no attachment record ({})", cover.token()));
        }
        // Read again now, under the record: what is given back is the desk
        // as it is when it changes, not as the handshake read it before a
        // person changed it (A3-08).
        let session = self.places_before.iter().map(|&(id, _, _)| id);
        *self = Self::apply(
            DeskDisplays::MirrorShown,
            self.main,
            &session.collect::<Vec<_>>(),
        )?
        .ok_or_else(|| format!("display {} is not the session's", self.main))?;
        // Kept whole before the desk changes, so an agent that dies at any
        // point after leaves its recovery the mirror sets to give back
        // (F-03); a desk whose mirror sets could not be kept is left as it
        // is (A3-06).
        keep_mirrors(Some(&self.mirrored))?;
        configure(
            &self.origins,
            self.mirrored.iter().map(|m| (m.display, self.main)),
        )
        .inspect_err(|_| {
            let _ = keep_mirrors(None);
        })?;
        // Owned from here: dropping it gives the desk back.
        self.applied = true;
        let deadline = Instant::now() + READ_BACK;
        loop {
            match self.unproved() {
                None => {
                    tracing::info!(
                        target: MEDIA,
                        main = self.main,
                        mirrored = ?self.mirrored.iter().map(|mirror| mirror.display).collect::<Vec<_>>(),
                        "the Deck's primary display is the main display and the desk's displays mirror it"
                    );
                    return Ok(());
                }
                Some(reason) if Instant::now() >= deadline => return Err(reason),
                Some(_) => std::thread::sleep(READ_BACK_POLL),
            }
        }
    }

    /// What does not read back as arranged, if anything.
    fn unproved(&self) -> Option<String> {
        if !is_main(self.main) {
            return Some(format!("display {} is not the main display", self.main));
        }
        self.mirrored
            .iter()
            .find(|mirror| master_of(mirror.display) != Some(self.main))
            .map(|mirror| {
                format!(
                    "desk display {} does not mirror display {}",
                    mirror.display, self.main
                )
            })
    }
}

impl Drop for DeskArrangement {
    fn drop(&mut self) {
        let _ = self.give_back();
    }
}

impl DeskArrangement {
    /// Gives each desk display back the mirror set it had and the session's
    /// displays their places, in one transaction, read back and tried again
    /// while it fails (A3-07); the mirror sets kept beside the record go
    /// only once it is given back.
    ///
    /// # Errors
    ///
    /// Why it was not given back: the mirror sets stay kept for the
    /// recovery that gives them back after this agent (`lock_guard`).
    pub fn give_back(&mut self) -> Result<(), String> {
        if !std::mem::take(&mut self.applied) {
            return Ok(());
        }
        let online = online().unwrap_or_else(|error| {
            tracing::warn!(
                target: MEDIA,
                %error,
                "the online displays could not be read; every display the arrangement changed is given back"
            );
            self.mirrored
                .iter()
                .flat_map(|mirror| std::iter::once(mirror.display).chain(mirror.before))
                .chain(self.places_before.iter().map(|&(display, _, _)| display))
                .collect()
        });
        let pairs = give_back(&self.mirrored, &online);
        let places = self
            .places_before
            .iter()
            .copied()
            .filter(|(display, _, _)| online.contains(display))
            .collect::<Vec<_>>();
        if pairs.is_empty() && places.is_empty() {
            let _ = keep_mirrors(None);
            return Ok(());
        }
        let mut given_back = Err(String::new());
        for _ in 0..GIVE_BACK_ATTEMPTS {
            given_back = configure(
                &places,
                pairs
                    .iter()
                    .map(|(display, before)| (*display, before.unwrap_or(NO_DISPLAY))),
            )
            .and_then(|()| {
                std::thread::sleep(READ_BACK_POLL);
                pairs
                    .iter()
                    .find(|(display, before)| master_of(*display) != *before)
                    .map_or(Ok(()), |(display, _)| {
                        Err(format!("display {display} did not read back"))
                    })
            });
            if given_back.is_ok() {
                break;
            }
            std::thread::sleep(GIVE_BACK_RETRY);
        }
        match &given_back {
            Ok(()) => tracing::info!(
                target: MEDIA,
                given_back = ?pairs,
                places = ?places,
                "the desk's displays have their own mirror sets back, and the session's displays their places"
            ),
            Err(error) => tracing::error!(
                target: MEDIA,
                %error,
                "the desk's displays could not be taken out of the session's mirror set; their mirror sets stay kept for the lock guard"
            ),
        }
        if given_back.is_ok() {
            let _ = keep_mirrors(None);
        } else {
            self.applied = true;
        }
        given_back
    }
}

/// Where the desk's mirror sets before the attachment are kept: beside the
/// attachment record (`lock_guard::record_path`), with `.mirrors` appended.
fn mirrors_path() -> Option<std::path::PathBuf> {
    crate::lock_guard::record_path().map(|record| record.with_extension("mirrors"))
}

/// Keeps `mirrored` for a recovery after this agent dies, staged and
/// renamed into place whole, or (`None`) removes what was kept.
///
/// # Errors
///
/// Why it could not; nothing kept means no arrangement (A3-06).
fn keep_mirrors(mirrored: Option<&[DeskMirror<u32>]>) -> Result<(), String> {
    #[cfg(test)]
    if let Some(kept) = fake::keep(mirrored) {
        return kept;
    }
    let Some(path) = mirrors_path() else {
        return mirrored.map_or(Ok(()), |_| Err("no record directory".to_owned()));
    };
    let kept = match mirrored {
        Some(mirrored) => crate::lock_guard::write_private(path, &mirrors_text(mirrored)).map(drop),
        None => std::fs::remove_file(&path).or_else(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(error.to_string()),
        }),
    };
    kept.inspect_err(|error| {
        tracing::warn!(
            target: MEDIA,
            %error,
            "the desk's mirror sets could not be kept for a recovery"
        );
    })
}

/// After an agent that arranged the desk died: takes every desk display
/// out of a mirror set whose master was one of the Pier's displays, or is
/// gone (shared `left_behind`), back into the mirror set the arrangement
/// kept for it (shared `restored_master`, F-03); a person's own mirror set
/// is left alone. Returns how many it released.
pub fn release_left_behind() -> usize {
    let recorded = mirrors_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|text| parse_mirrors(&text))
        .unwrap_or_default();
    #[cfg(test)]
    let recorded = fake::kept().unwrap_or(recorded);
    let online = match online() {
        Ok(online) => online,
        Err(error) => {
            eprintln!(
                "the desk's displays could not be read, so none is taken out of the Pier's \
                 mirror set: {error}"
            );
            return 0;
        }
    };
    let pairs = online
        .iter()
        .filter_map(|&display_id| {
            let master = match master_of(display_id) {
                // One the kept mirror sets name, which the Pier's display it
                // mirrored left mirroring nothing as it went (A3-07).
                None if recorded
                    .iter()
                    .any(|kept| kept.display == display_id && kept.before.is_some()) =>
                {
                    MirrorMaster::Gone
                }
                None => MirrorMaster::None,
                Some(master) if !online.contains(&master) => MirrorMaster::Gone,
                Some(master) if crate::display_mirror::is_pier_display(master) => {
                    MirrorMaster::PierDisplay
                }
                Some(_) => MirrorMaster::DeskDisplay,
            };
            left_behind(crate::display_mirror::is_pier_display(display_id), master).then(|| {
                let before = restored_master(&recorded, &display_id, &online, |&display| {
                    crate::display_mirror::is_pier_display(display)
                });
                (display_id, before.unwrap_or(NO_DISPLAY))
            })
        })
        .collect::<Vec<_>>();
    if pairs.is_empty() {
        let _ = keep_mirrors(None);
        return 0;
    }
    if let Err(error) = configure(&[], pairs.iter().copied()) {
        eprintln!("the desk's displays could not be taken out of the Pier's mirror set: {error}");
        return 0;
    }
    let _ = keep_mirrors(None);
    pairs.len()
}

/// Whether `display_id` is the main display now.
#[must_use]
pub fn is_main(display_id: u32) -> bool {
    #[cfg(test)]
    if let Some(main) = fake::is_main(display_id) {
        return main;
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: takes a display id by value and returns a boolean.
        unsafe { native::CGDisplayIsMain(display_id) != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        false
    }
}

/// `kCGNullDirectDisplay`.
const NO_DISPLAY: u32 = 0;

fn master_of(display_id: u32) -> Option<u32> {
    #[cfg(test)]
    if fake::installed() {
        return fake::master_of(display_id);
    }
    match crate::display_mirror::role(display_id) {
        arcen_outputs::display_mirror::MirrorRole::Own => None,
        arcen_outputs::display_mirror::MirrorRole::Mirrors { master } => Some(master),
    }
}

#[allow(clippy::cast_possible_truncation)] // desktop points
fn place(display_id: u32) -> Option<(i32, i32)> {
    #[cfg(test)]
    if fake::installed() {
        return fake::place(display_id);
    }
    let (x, y, _, _) = crate::displays::point_bounds(display_id)?;
    Some((x.round() as i32, y.round() as i32))
}

fn online() -> Result<Vec<u32>, String> {
    #[cfg(test)]
    if let Some(online) = fake::online() {
        return online;
    }
    #[cfg(target_os = "macos")]
    {
        native::online()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(Vec::new())
    }
}

fn configure(
    origins: &[(u32, i32, i32)],
    mirrors: impl Iterator<Item = (u32, u32)>,
) -> Result<(), String> {
    #[cfg(test)]
    let mirrors = match fake::configure(origins, mirrors) {
        Ok(done) => return done,
        Err(mirrors) => mirrors,
    };
    #[cfg(target_os = "macos")]
    {
        native::configure_for_session(origins, mirrors)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (origins, mirrors.count());
        Err("the desk is arranged on macOS only".to_owned())
    }
}

#[cfg(target_os = "macos")]
mod native {
    type CGDisplayConfigRef = *mut std::ffi::c_void;

    /// `kCGConfigureForSession`: for this login session only, never saved.
    const K_CG_CONFIGURE_FOR_SESSION: u32 = 1;
    const MAX_DISPLAYS: u32 = 32;

    pub(super) fn online() -> Result<Vec<u32>, String> {
        let mut ids = [0_u32; MAX_DISPLAYS as usize];
        let mut count = 0_u32;
        // SAFETY: the buffer holds `MAX_DISPLAYS` ids and CoreGraphics
        // writes at most that many, and the count into `count`.
        let status =
            unsafe { CGGetOnlineDisplayList(MAX_DISPLAYS, ids.as_mut_ptr(), &raw mut count) };
        if status != 0 {
            return Err(format!("CGGetOnlineDisplayList failed: {status}"));
        }
        let count = usize::try_from(count).unwrap_or(0).min(ids.len());
        Ok(ids[..count].to_vec())
    }

    /// One transaction: every origin, then every `(display, master)`
    /// mirror, completed for this login session only.
    pub(super) fn configure_for_session(
        origins: &[(u32, i32, i32)],
        mirrors: impl Iterator<Item = (u32, u32)>,
    ) -> Result<(), String> {
        let mut config: CGDisplayConfigRef = std::ptr::null_mut();
        // SAFETY: CoreGraphics writes one opaque configuration handle to
        // `config`, which outlives the call.
        let begin = unsafe { CGBeginDisplayConfiguration(&raw mut config) };
        if begin != 0 {
            return Err(format!("CGBeginDisplayConfiguration failed: {begin}"));
        }
        for &(display, x, y) in origins {
            // SAFETY: `config` is the live handle begun above, neither
            // completed nor cancelled; the arguments are plain values.
            let error = unsafe { CGConfigureDisplayOrigin(config, display, x, y) };
            if error != 0 {
                // SAFETY: cancels the live handle once; it is not used again.
                unsafe { CGCancelDisplayConfiguration(config) };
                return Err(format!(
                    "CGConfigureDisplayOrigin failed for display {display} at {x},{y}: {error}"
                ));
            }
        }
        for (display, master) in mirrors {
            // SAFETY: as above.
            let error = unsafe { CGConfigureDisplayMirrorOfDisplay(config, display, master) };
            if error != 0 {
                // SAFETY: cancels the live handle once; it is not used again.
                unsafe { CGCancelDisplayConfiguration(config) };
                return Err(format!(
                    "CGConfigureDisplayMirrorOfDisplay failed for display {display} of \
                     {master}: {error}"
                ));
            }
        }
        // SAFETY: completes the live handle once, which releases it; it is
        // not used again.
        let complete =
            unsafe { CGCompleteDisplayConfiguration(config, K_CG_CONFIGURE_FOR_SESSION) };
        if complete == 0 {
            Ok(())
        } else {
            Err(format!("CGCompleteDisplayConfiguration failed: {complete}"))
        }
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub(super) fn CGDisplayIsMain(display: u32) -> u32;
        fn CGGetOnlineDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
        fn CGBeginDisplayConfiguration(config: *mut CGDisplayConfigRef) -> i32;
        fn CGConfigureDisplayOrigin(
            config: CGDisplayConfigRef,
            display: u32,
            x: i32,
            y: i32,
        ) -> i32;
        fn CGConfigureDisplayMirrorOfDisplay(
            config: CGDisplayConfigRef,
            display: u32,
            master: u32,
        ) -> i32;
        fn CGCompleteDisplayConfiguration(config: CGDisplayConfigRef, option: u32) -> i32;
        fn CGCancelDisplayConfiguration(config: CGDisplayConfigRef) -> i32;
    }
}

/// A desk for tests, on the test's own thread: what the native calls read
/// and do while one is installed.
#[cfg(test)]
pub(crate) mod fake {
    use std::cell::RefCell;

    use arcen_session::console_session::attached_desk::DeskMirror;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Display {
        pub(crate) id: u32,
        pub(crate) pier: bool,
        pub(crate) master: Option<u32>,
        pub(crate) place: (i32, i32),
    }

    #[derive(Debug, Default)]
    pub(crate) struct Desk {
        pub(crate) displays: Vec<Display>,
        /// How many of the next transactions fail.
        pub(crate) failing: usize,
        /// Whether keeping the mirror sets fails.
        pub(crate) keep_fails: bool,
        /// The mirror sets kept beside the record.
        pub(crate) kept: Option<Vec<DeskMirror<u32>>>,
        /// Transactions that changed the desk.
        pub(crate) changes: usize,
    }

    impl Desk {
        /// Each display's master, by id.
        pub(crate) fn masters(&self) -> Vec<(u32, Option<u32>)> {
            self.displays.iter().map(|d| (d.id, d.master)).collect()
        }
    }

    thread_local! {
        static DESK: RefCell<Option<Desk>> = const { RefCell::new(None) };
    }

    pub(crate) fn install(desk: Option<Desk>) -> Option<Desk> {
        DESK.with(|installed| installed.replace(desk))
    }

    pub(crate) fn with<T>(f: impl FnOnce(&mut Desk) -> T) -> Option<T> {
        DESK.with(|installed| installed.borrow_mut().as_mut().map(f))
    }

    pub(super) fn installed() -> bool {
        with(|_| ()).is_some()
    }

    /// `f` of display `id`, `None` when it is not on the installed desk.
    fn read<T>(id: u32, f: impl FnOnce(&Display) -> T) -> Option<T> {
        with(|desk| desk.displays.iter().find(|d| d.id == id).map(f)).flatten()
    }

    pub(super) fn online() -> Option<Result<Vec<u32>, String>> {
        with(|desk| Ok(desk.displays.iter().map(|d| d.id).collect()))
    }

    pub(super) fn master_of(id: u32) -> Option<u32> {
        read(id, |d| d.master).flatten()
    }

    pub(super) fn place(id: u32) -> Option<(i32, i32)> {
        read(id, |d| d.place)
    }

    pub(super) fn is_main(id: u32) -> Option<bool> {
        installed().then(|| read(id, |d| d.place == (0, 0) && d.master.is_none()) == Some(true))
    }

    pub(crate) fn is_pier(id: u32) -> Option<bool> {
        installed().then(|| read(id, |d| d.pier) == Some(true))
    }

    /// The transaction, made on the installed desk; `Err` gives the
    /// mirrors back when none is installed.
    pub(super) fn configure<I: Iterator<Item = (u32, u32)>>(
        origins: &[(u32, i32, i32)],
        mirrors: I,
    ) -> Result<Result<(), String>, I> {
        if !installed() {
            return Err(mirrors);
        }
        let done = with(move |desk| {
            if desk.failing > 0 {
                desk.failing -= 1;
                return Err("CGCompleteDisplayConfiguration failed: 1014".to_owned());
            }
            for display in &mut desk.displays {
                if let Some(&(_, x, y)) = origins.iter().find(|o| o.0 == display.id) {
                    display.place = (x, y);
                }
            }
            for (id, master) in mirrors {
                if let Some(display) = desk.displays.iter_mut().find(|d| d.id == id) {
                    display.master = (master != 0).then_some(master);
                }
            }
            desk.changes += 1;
            Ok(())
        });
        Ok(done.unwrap_or(Ok(())))
    }

    pub(super) fn keep(mirrored: Option<&[DeskMirror<u32>]>) -> Option<Result<(), String>> {
        with(|desk| {
            if desk.keep_fails {
                return Err("No space left on device".to_owned());
            }
            desk.kept = mirrored.map(<[_]>::to_vec);
            Ok(())
        })
    }

    pub(super) fn kept() -> Option<Vec<DeskMirror<u32>>> {
        with(|desk| desk.kept.clone().unwrap_or_default())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use fake::{Desk, Display};

    const RECORDED: OwnerDeathCover = OwnerDeathCover::Guard { record: true };
    const A: u32 = 3;
    const B: u32 = 4;
    const PRIMARY: u32 = 20;

    /// B mirrors A, the main display; the Deck's primary is beside them.
    fn b_mirrors_a() -> Desk {
        let display = |id, pier, master, place| Display {
            id,
            pier,
            master,
            place,
        };
        Desk {
            displays: vec![
                display(A, false, None, (0, 0)),
                display(B, false, Some(A), (0, 0)),
                display(PRIMARY, true, None, (2560, 0)),
            ],
            ..Desk::default()
        }
    }

    /// What the handshake plans (`session.rs`, `multi_monitor.rs`).
    fn planned() -> DeskArrangement {
        DeskArrangement::apply(DeskDisplays::MirrorShown, PRIMARY, &[PRIMARY])
            .expect("read")
            .expect("planned")
    }

    fn primary_place() -> Option<(i32, i32)> {
        fake::with(|desk| desk.displays[2].place)
    }

    #[test]
    fn a_private_desk_gives_the_deck_the_main_display() {
        let mut desk = b_mirrors_a();
        desk.displays.push(Display {
            id: 5,
            pier: false,
            master: Some(PRIMARY),
            place: (2560, 0),
        });
        fake::install(Some(desk));
        lead_private_desk(DeskDisplays::MirrorShown, PRIMARY);
        assert_eq!(fake::with(|desk| desk.changes), Some(0));
        lead_private_desk(DeskDisplays::MirrorDark, PRIMARY);
        assert!(is_main(PRIMARY));
        let after = fake::install(None).expect("desk");
        assert_eq!(
            after.masters(),
            [(A, None), (B, Some(A)), (PRIMARY, None), (5, None)],
            "a person's own mirror set stays, and nothing shows the Deck's display"
        );
        assert_eq!((after.changes, after.kept), (1, None));
    }

    // A failed arrangement whose give-back fails too is still owed, and
    // input takes the places the displays really have.
    #[test]
    fn an_owed_desk_takes_the_places_it_really_has() {
        fake::install(Some(b_mirrors_a()));
        let mut places = Vec::new();
        let (owed, unread) = planned().arrange_and_place(RECORDED, || {
            places.push(primary_place());
            fake::with(|desk| desk.failing = usize::MAX);
            places.len() > 1
        });
        assert!(!unread);
        let mut desk = owed.expect("still owed");
        assert_eq!(places, [Some((0, 0)); 2], "read again after the failure");
        assert!(desk.give_back().is_err(), "the hand-back sees it");
        fake::with(|desk| desk.failing = 0);
        drop(desk);
        let after = fake::install(None).expect("desk");
        assert_eq!(after.masters(), [(A, None), (B, Some(A)), (PRIMARY, None)]);
    }

    #[test]
    fn a_desk_given_back_takes_its_old_places() {
        fake::install(Some(b_mirrors_a()));
        let mut places = Vec::new();
        let (owed, unread) = planned().arrange_and_place(RECORDED, || {
            places.push(primary_place());
            places.len() > 1
        });
        assert!(owed.is_none() && !unread);
        assert_eq!(places.last(), Some(&Some((2560, 0))));
        let after = fake::install(None).expect("desk");
        assert_eq!(after.masters(), [(A, None), (B, Some(A)), (PRIMARY, None)]);
    }

    // #1107: the handshake's places are stale on an owed desk, and right
    // again on one given back.
    #[test]
    fn places_nobody_read_are_reported_only_while_the_desk_is_owed() {
        for give_back_fails in [true, false] {
            fake::install(Some(b_mirrors_a()));
            let (owed, unread) = planned().arrange_and_place(RECORDED, || {
                if give_back_fails {
                    fake::with(|desk| desk.failing = usize::MAX);
                }
                false
            });
            assert_eq!((owed.is_some(), unread), (give_back_fails, give_back_fails));
            fake::with(|desk| desk.failing = 0);
            drop(owed);
            fake::install(None);
        }
    }

    // A3-06: no mirror set kept beside the record, no arrangement: a
    // recovery after this agent dies would have nothing to give back.
    #[test]
    fn mirror_sets_that_cannot_be_kept_leave_the_desk_as_it_is() {
        fake::install(Some(Desk {
            keep_fails: true,
            ..b_mirrors_a()
        }));
        let mut desk = planned();
        assert!(desk.arrange(RECORDED).is_err());
        assert!(!desk.applied);
        drop(desk);
        let after = fake::install(None).expect("desk");
        assert_eq!(after.changes, 0, "a transaction without a kept preimage");
        assert_eq!(after.masters(), [(A, None), (B, Some(A)), (PRIMARY, None)]);
    }

    // A3-08: B is made a desktop of its own while the Deck's hello is
    // outstanding; the hand-back must not mirror it to A again.
    #[test]
    fn a_mirror_set_changed_before_the_arrangement_is_the_one_given_back() {
        fake::install(Some(b_mirrors_a()));
        let mut desk = planned();
        fake::with(|desk| desk.displays[1].master = None);
        desk.arrange(RECORDED).expect("arranged");
        let arranged = fake::with(|desk| desk.masters()).expect("desk");
        assert_eq!(
            arranged,
            [(A, Some(PRIMARY)), (B, Some(PRIMARY)), (PRIMARY, None)]
        );
        let kept = fake::kept().expect("desk");
        assert!(kept.iter().all(|mirror| mirror.before.is_none()));
        drop(desk);
        let after = fake::install(None).expect("desk");
        assert_eq!(after.masters(), [(A, None), (B, None), (PRIMARY, None)]);
        assert_eq!(after.displays[2].place, (2560, 0));
    }

    // A3-07: the give-back fails once (`CGCompleteDisplayConfiguration`
    // 1014, as seen in the lab) and is made again under the same owner.
    #[test]
    fn a_give_back_that_fails_once_is_made_again() {
        fake::install(Some(b_mirrors_a()));
        let mut desk = planned();
        desk.arrange(RECORDED).expect("arranged");
        fake::with(|desk| desk.failing = 1);
        assert_eq!(desk.give_back(), Ok(()));
        drop(desk);
        let after = fake::install(None).expect("desk");
        assert_eq!(after.masters(), [(A, None), (B, Some(A)), (PRIMARY, None)]);
        assert_eq!(after.kept, None);
    }

    // A3-07: a give-back that keeps failing says so and keeps the mirror
    // sets; once the Deck's display is gone (B mirroring nothing), the
    // guard's recovery still gives B back to A from them.
    #[test]
    fn a_give_back_that_keeps_failing_leaves_its_mirror_sets_to_the_guard() {
        fake::install(Some(b_mirrors_a()));
        let mut desk = planned();
        desk.arrange(RECORDED).expect("arranged");
        fake::with(|desk| desk.failing = usize::MAX);
        assert!(desk.give_back().is_err());
        drop(desk);
        assert!(fake::kept().is_some_and(|kept| kept.contains(&DeskMirror {
            display: B,
            before: Some(A)
        })));
        fake::with(|desk| {
            desk.failing = 0;
            desk.displays.retain(|d| d.id != PRIMARY);
            desk.displays.iter_mut().for_each(|d| d.master = None);
        });
        assert_eq!(release_left_behind(), 1);
        let after = fake::install(None).expect("desk");
        assert_eq!(after.masters(), [(A, None), (B, Some(A))]);
        assert_eq!(after.kept, None);
    }

    // F-03 through A3-06's store: the agent dies arranged, and the recovery
    // gives B back to A from what was kept.
    #[test]
    fn a_kept_mirror_set_comes_back_after_the_agent_dies() {
        fake::install(Some(b_mirrors_a()));
        let mut desk = planned();
        desk.arrange(RECORDED).expect("arranged");
        std::mem::forget(desk);
        assert_eq!(release_left_behind(), 2);
        let after = fake::install(None).expect("desk");
        assert_eq!(after.masters(), [(A, None), (B, Some(A)), (PRIMARY, None)]);
        assert_eq!(after.kept, None);
    }

    // B mirrors A. A handshake that ends, or arming that wrote no
    // attachment record, leaves that mirror set as it was: nothing at the
    // desk is changed or given back (A1-03). The ids are no display's.
    #[test]
    fn a_desk_without_an_attachment_record_is_left_as_it_is() {
        let (primary, a, b) = (0x7fff_ff20, 0x7fff_ff03, 0x7fff_ff04);
        let mut planned = DeskArrangement {
            main: primary,
            origins: vec![(primary, 0, 0)],
            mirrored: vec![DeskMirror {
                display: b,
                before: Some(a),
            }],
            places_before: vec![(primary, 2560, 0)],
            applied: false,
        };
        for cover in [
            OwnerDeathCover::Uncovered,
            OwnerDeathCover::Guard { record: false },
        ] {
            let refused = planned.arrange(cover);
            assert!(refused.is_err_and(|reason| reason.starts_with("no attachment record")));
            assert!(!planned.applied);
        }
    }
}
