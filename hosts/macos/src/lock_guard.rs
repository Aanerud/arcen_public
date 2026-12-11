// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The session locked when the agent serving a Deck dies (ADR 0025 §4,
//! GAP-048 closed). The decisions are shared
//! ([`arcen_session::console_session::owner_death`]); this is the adapter.
//!
//! When a process exits, the window server gives the desk its displays and
//! input back: the agent's zero transfer tables and its event tap go with
//! it, and the session is left unlocked. launchd restarts the agent within
//! a fraction of a second, but the restarted agent knew nothing of the Deck.
//! Two mechanisms now cover this:
//!
//! - **The lock guard.** For each Deck attached to a signed-in user's
//!   session the agent starts `lock-guard`: the same binary, in its own
//!   process group. When the agent dies, launchd sends `SIGTERM` to the
//!   agent's process group, and a process outside that group is not
//!   signalled (measured on macOS 26 with a `KeepAlive` agent killed by
//!   `SIGKILL`: the child in the agent's group got `SIGTERM`; the child in
//!   its own group got nothing and saw its pipe close at once). The guard
//!   reads a pipe from the agent. A pipe that closes without
//!   [`GUARD_RELEASE`](arcen_session::console_session::owner_death::GUARD_RELEASE)
//!   means the agent died, however it died. The guard then darkens the
//!   desk's displays again (when the desk was private), locks the session,
//!   proves the lock from the window server, and gives the displays back
//!   (shared `lock_after_owner`). It notes which file the record is when
//!   it is armed and reads nothing after the agent dies before its first
//!   lock attempt (R6-02). Before every give-back, and before it removes
//!   the record, it reads the record again: one a newer attachment wrote
//!   since (another file, shared `record_standing`) has the desk now, so
//!   the guard gives nothing more back and leaves that attachment's mirror
//!   set and record alone (R5-07); a reading that cannot tell gives nothing
//!   back, removes nothing and is retried (R6-05); one still unknown after
//!   the retries leaves the desk dark rather than guess whose desk it is
//!   (R8-02). Under
//!   `privacy.desk = "required"` a desk
//!   whose session refuses to lock stays dark until it locks or the console
//!   leaves the account; it is never given back unlocked after the grace.
//! - **The attachment record**
//!   (`~/Library/Application Support/Arcen/Pier/deck-attachment`): it names
//!   the security session (`SessionGetInfo`, the audit session every
//!   process of the login session shares), the boot
//!   (`kern.bootsessionuuid`) and the account; whether the desk was
//!   required private is kept beside it (`deck-attachment.desk`, shared
//!   `desk_sidecar_path`), so an agent restarted after the death holds it
//!   so whatever its configuration reads by then while the record stays in
//!   the format every earlier agent reads. The agent removes both after
//!   its own hand-back; while guards overlap (a streamed sign-in's
//!   hand-over beside an attachment still being set up) only the last of
//!   them removes it (shared
//!   `RecordHolders`). An agent that starts
//!   and finds its own session's record locks the session before it serves
//!   anything. This covers a guard that was killed together with the agent
//!   (an installer stopping every Arcen process) or never started. It fails
//!   closed (shared `StoredRecord`, `startup_recovery_in`): only a record
//!   that is not there is no record, one that cannot be read locks, the
//!   record goes only once the session is locked, and one naming another
//!   login session of this boot and account (an agent started over SSH)
//!   is left alone; only a new boot or account makes it stale.
//!
//! Not covered, between the agent's death and the lock screen (the time it
//! takes to start the lock, well under a second): the desk's input reaches
//! the session, because the input filter's Accessibility grant belongs to
//! the agent, and with desk privacy on the displays show the session until
//! the guard darkens them again.

use std::io::{Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use arcen_session::console_session::desk_privacy::DeskPrivacyPlan;
use arcen_session::console_session::lock_wait::WaitingDesk;
use arcen_session::console_session::owner_death::{
    AttachmentRecord, DESK_REQUIRED, GUARD_ARMED, GUARD_READ_LIMIT, GUARD_RELEASE, GuardEnd,
    OwnerGoneHost, OwnerGoneOutcome, RecordHolders, RecordSeen, RecordStanding, StartupRecovery,
    StoredRecord, desk_sidecar_path, guard_end, lock_after_owner, record_standing, recover_record,
    remove_record,
};

/// The agent's subcommand that runs a lock guard.
pub const SUBCOMMAND: &str = "lock-guard";
/// How long a lock guard is given to report itself armed.
const ARMED_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a guard being armed reads the record again while its file
/// cannot be identified.
const ARMED_READ_RETRY: Duration = Duration::from_millis(100);
/// How many times a claim reads a held record that cannot be read.
const HELD_READ_ATTEMPTS: u32 = 3;
/// The pause between those readings.
const HELD_READ_RETRY: Duration = Duration::from_millis(50);
/// How long a released guard is given to exit before it is stopped.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Where this account's attachment record lives.
#[must_use]
pub fn record_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/Arcen/Pier/deck-attachment"))
}

/// This process's login session as an attachment record, or `None` when
/// the session or the boot cannot be read.
#[must_use]
pub fn this_session(uid: u32) -> Option<AttachmentRecord> {
    let session = crate::screen_lock::login_session_id()?;
    AttachmentRecord::new(&session.to_string(), &boot_session()?, uid)
}

/// This boot's identifier (`kern.bootsessionuuid`). Not the boot time:
/// `kern.boottime` moves when the clock is stepped (a time sync after
/// waking), and a record must not read as another boot's for that.
pub(crate) fn boot_session() -> Option<String> {
    // A handful of C entry points, each with its SAFETY note below.
    #[allow(unsafe_code)]
    {
        let mut buffer = [0_u8; 64];
        let mut size = buffer.len();
        // SAFETY: a NUL-terminated name, a buffer and its size, which the
        // kernel writes at most `size` bytes into (and updates); no new
        // value.
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buffer.as_mut_ptr().cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return None;
        }
        let text = buffer.get(..size.min(buffer.len()))?;
        let text = text.split(|byte| *byte == 0).next()?;
        let text = std::str::from_utf8(text).ok()?;
        (!text.is_empty()).then(|| text.to_owned())
    }
}

/// The guards of this process standing on each attachment record (shared
/// `RecordHolders`): a record is removed only by its last holder, so a
/// streamed sign-in's hand-over and an attachment still being set up never
/// remove each other's record (#595).
static RECORD_HOLDERS: std::sync::Mutex<std::collections::BTreeMap<PathBuf, RecordHolders>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn record_holders()
-> std::sync::MutexGuard<'static, std::collections::BTreeMap<PathBuf, RecordHolders>> {
    RECORD_HOLDERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Writes the record at `path` and counts one more holder of it. Its desk
/// sidecar is written first when the desk is `required` (R4-02), so a
/// record is never on disk without the sidecar it needs: a sidecar that
/// cannot be written fails the claim (R5-01), so a restarted agent never
/// recovers a required desk as merely private. A desk that is not required
/// removes a sidecar only when no other holder stands on the record, so a
/// required holder's sidecar stays. A record another holder of this
/// process already stands on, identical to this one, is kept as it is: that
/// holder's guard was armed with that file (R6-02), and another file would
/// read to it as a newer attachment's. Not once a guard armed with it has
/// fired (a session that panicked): that guard acts on its file, so this
/// claim writes a new one, which reads to it as a newer attachment's. A
/// held record that cannot be read is never replaced for that (R7-02).
fn claim_record(
    path: PathBuf,
    record: &AttachmentRecord,
    required: bool,
) -> Result<PathBuf, String> {
    let mut holders = record_holders();
    let sidecar = desk_sidecar_path(&path);
    let held = holders.get(&path).is_some_and(RecordHolders::held);
    let keeps_file = holders.get(&path).is_some_and(RecordHolders::keeps_file);
    if required {
        write_private(sidecar, DESK_REQUIRED)
            .map_err(|error| format!("the required desk could not be recorded: {error}"))?;
    } else if !held {
        let _ = std::fs::remove_file(sidecar);
    }
    let kept = keeps_file && held_record_matches(&path, &record.to_text());
    let path = if kept {
        path
    } else {
        write_record(path, record)?
    };
    let holder = holders.entry(path.clone()).or_default();
    if !kept {
        holder.rewritten();
    }
    holder.claim();
    Ok(path)
}

/// Whether the record another holder stands on reads as `text`, read
/// again briefly while it cannot be read. One that still cannot be read is
/// kept: replacing it would read to that holder's guard as a newer
/// attachment's, and it would leave the desk dark (R7-02).
fn held_record_matches(path: &std::path::Path, text: &str) -> bool {
    let mut attempts = 1;
    loop {
        match StoredRecord::read(path) {
            StoredRecord::Text(stored) => return stored == text,
            StoredRecord::Absent => return false,
            StoredRecord::Unreadable if attempts >= HELD_READ_ATTEMPTS => return true,
            StoredRecord::Unreadable => {
                attempts += 1;
                std::thread::sleep(HELD_READ_RETRY);
            }
        }
    }
}

/// How a holder lets go of its record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LetGo {
    /// It handed the session back itself.
    Release,
    /// A successor wrote its own record.
    StandDown,
    /// Its session panicked: its guard fired while this agent goes on.
    Fired,
}

/// A holder of the record at `path` lets go: removed only when it was the
/// last to release it (never by one standing down or fired).
fn let_go_of_record(path: &std::path::Path, how: LetGo) {
    let mut holders = record_holders();
    let holder = holders.entry(path.to_path_buf()).or_default();
    let remove = match how {
        LetGo::Release => holder.release(),
        LetGo::StandDown => {
            holder.stand_down();
            false
        }
        LetGo::Fired => {
            holder.fire();
            false
        }
    };
    if !holder.held() {
        holders.remove(path);
    }
    if remove {
        let _ = remove_record(path);
    }
}

/// Writes the record at `path`, readable only by the account, replacing
/// any.
fn write_record(path: PathBuf, record: &AttachmentRecord) -> Result<PathBuf, String> {
    write_private(path, &record.to_text())
}

/// Writes `text` at `path`, readable only by the account, replacing any:
/// staged beside it (its name with `.new` appended) and renamed over it.
pub(crate) fn write_private(path: PathBuf, text: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let directory = path.parent().ok_or("no record directory")?;
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let mut staging = path.as_os_str().to_owned();
    staging.push(".new");
    let staging = PathBuf::from(staging);
    let _ = std::fs::remove_file(&staging);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staging)
        .map_err(|error| error.to_string())?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| error.to_string())?;
    std::fs::rename(&staging, &path).map_err(|error| error.to_string())?;
    Ok(path)
}

/// What is at the record path `path` now, and which file it was read from
/// (shared `RecordSeen`): the file's identity is taken from the handle the
/// record was read through, and only a regular file has one (R7-04).
fn seen_record(path: &std::path::Path) -> RecordSeen {
    use std::os::unix::fs::MetadataExt as _;
    let mut file = None;
    let read = std::fs::File::open(path).and_then(|opened| {
        file = opened
            .metadata()
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|metadata| (metadata.dev(), metadata.ino()));
        let mut text = String::new();
        opened
            .take(StoredRecord::READ_LIMIT)
            .read_to_string(&mut text)
            .map(|_| text)
    });
    RecordSeen {
        stored: StoredRecord::from_read(read),
        file,
    }
}

/// The record at `path` as a guard is armed, read again until its file is
/// identified, or nothing is there, for at most half of [`ARMED_TIMEOUT`];
/// `None` when it never is. A guard that could never confirm the record as
/// its own would keep the desk dark for good, so it does not report armed.
fn read_armed_record(path: &std::path::Path) -> Option<RecordSeen> {
    let deadline = Instant::now() + ARMED_TIMEOUT / 2;
    loop {
        let seen = seen_record(path);
        if seen.file.is_some() || seen.stored == StoredRecord::Absent {
            return Some(seen);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(ARMED_READ_RETRY);
    }
}

/// The guard over one Deck's attachment, held by the agent from the
/// admission to the end of its own hand-back. Dropped by a panic, it closes
/// the pipe without a release, so the guard locks; dropped otherwise (a
/// session refused before anything was shown) it is released.
#[derive(Debug)]
pub struct LockGuard {
    child: Option<Child>,
    pipe: Option<ChildStdin>,
    record: Option<PathBuf>,
}

impl LockGuard {
    /// Records the attachment and starts the guard for `desk` (private, and
    /// whether the administrator requires it). The record's desk sidecar
    /// keeps whether the desk is required, so a restarted agent holds it so
    /// whatever the configuration reads by then (R4-02); a required desk
    /// whose sidecar cannot be written is not recorded at all (R5-01), so
    /// only the guard, which holds it required, can cover it. Failures are
    /// logged and leave whichever half did start: the record alone still
    /// has the next agent lock the session.
    #[must_use]
    pub fn arm(uid: u32, desk: WaitingDesk) -> Self {
        let required = desk == WaitingDesk::Required;
        let record = if let Some(session) = this_session(uid) {
            match record_path()
                .ok_or_else(|| "no home directory".to_owned())
                .and_then(|path| claim_record(path, &session, required))
            {
                Ok(path) => Some(path),
                Err(error) => {
                    tracing::error!(
                        target: arcen_telemetry::names::target::SESSION,
                        %error,
                        "the Deck's attachment could not be recorded for a restarted agent"
                    );
                    None
                }
            }
        } else {
            tracing::error!(
                target: arcen_telemetry::names::target::SESSION,
                "this agent's login session could not be read; the attachment is not recorded"
            );
            None
        };
        let (child, pipe) = match start_guard(uid, desk, record.is_some()) {
            Ok((child, pipe)) => {
                tracing::info!(
                    target: arcen_telemetry::names::target::SESSION,
                    guard_pid = child.id(),
                    "the session locks if this agent dies while the Deck is attached"
                );
                (Some(child), Some(pipe))
            }
            Err(error) => {
                tracing::error!(
                    target: arcen_telemetry::names::target::SESSION,
                    %error,
                    "the lock guard did not start; a restarted agent locks the session instead"
                );
                (None, None)
            }
        };
        Self {
            child,
            pipe,
            record,
        }
    }

    /// Whether a guard process watches this attachment.
    #[must_use]
    pub fn is_watching(&self) -> bool {
        self.pipe.is_some()
    }

    /// What covers this attachment if the agent dies (shared
    /// `owner_death::OwnerDeathCover`): the guard, the record, both or
    /// neither. A session with neither must not be served (#712 R5-10).
    #[must_use]
    pub fn cover(&self) -> arcen_session::console_session::owner_death::OwnerDeathCover {
        arcen_session::console_session::owner_death::OwnerDeathCover::new(
            self.pipe.is_some(),
            self.record.is_some(),
        )
    }

    /// This guard, when it covers the attachment: a guard process, a record
    /// or both. Dropped otherwise, which releases nothing it did not arm.
    ///
    /// # Errors
    ///
    /// [`UncoveredAttachment`](arcen_session::console_session::owner_death::UncoveredAttachment)
    /// when neither half was armed.
    pub fn admit(
        self,
    ) -> Result<Self, arcen_session::console_session::owner_death::UncoveredAttachment> {
        let cover = self.cover().admit()?;
        tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            cover = cover.token(),
            "the attachment is covered if this agent dies"
        );
        Ok(self)
    }

    /// A guard that armed nothing: what [`Self::arm`] returns when both
    /// halves failed.
    #[cfg(test)]
    #[must_use]
    pub const fn unarmed() -> Self {
        Self {
            child: None,
            pipe: None,
            record: None,
        }
    }

    /// The agent handed the session back itself: the guard exits without
    /// acting and the record goes.
    pub fn release(mut self) {
        self.release_now();
    }

    /// A successor attachment armed its own guard and wrote its own record
    /// at the same path: this guard exits without acting and leaves that
    /// record in place.
    pub fn stand_down(mut self) {
        if let Some(path) = self.record.take() {
            let_go_of_record(&path, LetGo::StandDown);
        }
        self.release_now();
    }

    /// The hand-back could not give the desk its mirror sets back (A3-07):
    /// the guard gives them back as after an agent that died, from the
    /// record and the mirror sets kept beside it, and this waits until it
    /// has, so no next Deck is arranged first (F-02). Without a guard
    /// process the record stays for a restarted agent.
    pub fn hand_to_recovery(mut self) {
        if let Some(path) = self.record.take() {
            let_go_of_record(&path, LetGo::Fired);
        }
        self.pipe.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }

    /// A guard that only holds the record at `path` (no guard process), for
    /// tests of how guards that overlap share it.
    ///
    /// # Errors
    ///
    /// Returns why the record could not be written.
    #[doc(hidden)]
    pub fn record_only(path: PathBuf, record: &AttachmentRecord) -> Result<Self, String> {
        Ok(Self {
            child: None,
            pipe: None,
            record: Some(claim_record(path, record, false)?),
        })
    }

    fn release_now(&mut self) {
        if let Some(mut pipe) = self.pipe.take() {
            let _ = pipe.write_all(GUARD_RELEASE).and_then(|()| pipe.flush());
        }
        // Removed only when no other guard of this process stands on it.
        if let Some(path) = self.record.take() {
            let_go_of_record(&path, LetGo::Release);
        }
        if let Some(child) = self.child.take() {
            reap(child);
        }
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // The pipe closes without a release and the guard locks; the
            // record stays for a restarted agent. The agent outlives a
            // panicking session, so this holder still lets go of it, or the
            // record would never be removed by a later hand-back; the next
            // claim writes a new file, which its guard reads as a newer
            // attachment's. Marked fired before the pipe closes, so no claim
            // after the guard fires keeps its file (R7-03).
            if let Some(path) = self.record.take() {
                let_go_of_record(&path, LetGo::Fired);
            }
            self.pipe.take();
            return;
        }
        self.release_now();
    }
}

/// Waits, off the caller's thread, for a released guard to exit, and stops
/// one that does not.
fn reap(mut child: Child) {
    let _ = std::thread::Builder::new()
        .name("arcen-lock-guard-reap".to_owned())
        .spawn(move || {
            let deadline = Instant::now() + RELEASE_TIMEOUT;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => return,
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        });
}

/// Starts `lock-guard` in its own process group and waits until it reports
/// itself armed.
/// `recorded` false (the claim failed) starts it with `--no-record`.
fn start_guard(uid: u32, desk: WaitingDesk, recorded: bool) -> Result<(Child, ChildStdin), String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = Command::new(program);
    command
        .arg(SUBCOMMAND)
        .arg("--uid")
        .arg(uid.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        // Outside the agent's process group, which launchd signals when
        // the agent exits.
        .process_group(0);
    if desk.private() {
        command.arg("--private");
    }
    if desk == WaitingDesk::Required {
        command.arg("--required");
    }
    if !recorded {
        command.arg("--no-record");
    }
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let (Some(pipe), Some(mut armed)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("the guard's pipes were not created".to_owned());
    };
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::Builder::new()
        .name("arcen-lock-guard-armed".to_owned())
        .spawn(move || {
            let mut line = vec![0_u8; GUARD_ARMED.len()];
            let _ = sender.send(armed.read_exact(&mut line).map(|()| line));
        })
        .map_err(|error| error.to_string());
    let armed = reader.and_then(|_| {
        receiver
            .recv_timeout(ARMED_TIMEOUT)
            .map_err(|_| "the guard did not report itself armed in time".to_owned())
            .and_then(|read| read.map_err(|error| error.to_string()))
    });
    match armed {
        Ok(line) if line == GUARD_ARMED => Ok((child, pipe)),
        Ok(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err("the guard answered something other than armed".to_owned())
        }
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

/// What the lock guard and a restarted agent do to this Mac's session.
struct MacOwnerGoneHost {
    uid: u32,
    dark: Option<crate::desk_privacy::DarkDesk>,
    kept_private: bool,
    started: Instant,
    /// What went wrong on the way to the lock, told only once the lock is
    /// decided: the guard's stderr is the dead agent's, and a write to a
    /// reader that stalled must never hold a lock attempt back.
    notes: GuardNotes,
    /// A lock guard's record path and the record it found there when it was
    /// armed (R5-07, R6-02: nothing is read after the agent dies before the
    /// first lock attempt); `None` for a restarted agent's recovery, which
    /// serves nothing before it ends.
    watch: Option<(PathBuf, RecordSeen)>,
    /// A newer attachment claimed the record since: the desk and the
    /// record are its own, and this process touches neither again.
    superseded: bool,
}

impl MacOwnerGoneHost {
    fn new(uid: u32, private: bool) -> Self {
        Self {
            uid,
            dark: private.then(crate::desk_privacy::DarkDesk::default),
            kept_private: false,
            started: Instant::now(),
            notes: GuardNotes::default(),
            watch: None,
            superseded: false,
        }
    }

    /// Where the record stands now, read again (shared `record_standing`);
    /// `None` with no record to watch. A newer attachment's claim, once
    /// read, stays so: the system-wide give-back would light that
    /// attachment's darkened desk. A reading that cannot tell
    /// (`Inconclusive`, R6-05) is not latched: the next one reads again.
    fn standing(&mut self) -> Option<RecordStanding> {
        if self.superseded {
            return Some(RecordStanding::Superseded);
        }
        let (path, armed) = self.watch.as_ref()?;
        let standing = record_standing(armed, &seen_record(path));
        self.superseded = standing == RecordStanding::Superseded;
        Some(standing)
    }

    /// The desk displays still dark (or unread) after the last give-back,
    /// its retries included.
    fn unresolved_displays(&self) -> Vec<u32> {
        self.dark
            .as_ref()
            .map(crate::desk_privacy::DarkDesk::unresolved)
            .unwrap_or_default()
    }
}

/// The lock path's diagnostics, bounded however long it retries.
#[derive(Debug, Default)]
struct GuardNotes {
    darken_failed: bool,
    lock_failures: u32,
    last_lock_error: Option<String>,
}

impl GuardNotes {
    fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.darken_failed {
            lines.push("a desk display could not be darkened".to_owned());
        }
        if let Some(error) = &self.last_lock_error {
            lines.push(format!(
                "the session did not lock on {} attempt(s); last: {error}",
                self.lock_failures
            ));
        }
        lines
    }
}

impl OwnerGoneHost for MacOwnerGoneHost {
    fn console_is_ours(&mut self) -> bool {
        crate::console::console_is_ours(self.uid)
    }

    fn keep_private(&mut self) {
        if let Some(dark) = &self.dark {
            self.kept_private = true;
            if !dark.darken() {
                self.notes.darken_failed = true;
            }
        }
    }

    fn lock(&mut self) -> bool {
        match crate::screen_lock::lock_and_confirm(crate::screen_lock::LOCK_CONFIRM_TIMEOUT) {
            Ok(()) => true,
            Err(error) => {
                self.notes.lock_failures = self.notes.lock_failures.saturating_add(1);
                self.notes.last_lock_error = Some(error.to_string());
                false
            }
        }
    }

    // Every give-back, its retries included, first confirms that no newer
    // attachment claimed the record (R5-07). A reading that cannot tell
    // gives nothing back and keeps the tables: the displays stay
    // unresolved, so the give-back is retried (R4-08, R6-05).
    fn give_back(&mut self) {
        self.kept_private = false;
        if matches!(
            self.standing(),
            Some(RecordStanding::Superseded | RecordStanding::Inconclusive)
        ) {
            return;
        }
        if let Some(dark) = &mut self.dark {
            dark.give_back();
        }
    }

    // A display whose picture could not be proved back keeps its tables in
    // this process, which retries before it ends (R4-08), unless a newer
    // attachment has the desk now. One withheld because the record could
    // not be read stays unresolved.
    fn all_given_back(&self) -> bool {
        self.superseded
            || self
                .dark
                .as_ref()
                .is_none_or(|dark| dark.unresolved().is_empty())
    }

    fn wait(&mut self, duration: Duration) {
        let step = arcen_session::console_session::desk_privacy::DISPLAY_CHECK;
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            std::thread::sleep(step.min(deadline.saturating_duration_since(Instant::now())));
            if self.kept_private {
                if let Some(dark) = &self.dark {
                    let _ = dark.darken();
                }
            }
        }
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    // In the guard process no subscriber is installed, so nothing reaches the
    // dead agent's stderr before the lock is decided; a restarted agent logs
    // it before it serves anything.
    fn held(&mut self) {
        tracing::error!(
            target: arcen_telemetry::names::target::SESSION,
            departure = "agent_failed",
            unlocked_secs = self.started.elapsed().as_secs(),
            lock_failures = self.notes.lock_failures,
            last_lock_error = self.notes.last_lock_error.as_deref().unwrap_or("none"),
            "the session would not lock after its agent ended; privacy.desk is \
             \"required\", so this Mac's desk stays dark until it locks and this agent \
             serves no Deck meanwhile. The lock is asked for again every {} s. Lock it at \
             the desk (Control-Command-Q) and check that its lock screen is not turned off \
             by policy",
            arcen_session::console_session::lock_wait::HELD_LOCK_RETRY.as_secs()
        );
    }
}

fn outcome_token(outcome: OwnerGoneOutcome) -> &'static str {
    match outcome {
        OwnerGoneOutcome::Locked => "locked",
        OwnerGoneOutcome::NotOurs => "not_ours",
        OwnerGoneOutcome::GaveBackUnlocked => "gave_back_unlocked",
    }
}

/// What an operator reads beside an outcome that did not lock: whether the
/// desk is safe, and what to do when it is not.
const fn outcome_explanation(outcome: OwnerGoneOutcome) -> Option<&'static str> {
    match outcome {
        OwnerGoneOutcome::Locked => None,
        // The console left this account for consecutive readings while
        // this session itself said it was no longer on screen: it signed
        // out or was switched away, and either way nobody at the desk sees
        // it without signing in.
        OwnerGoneOutcome::NotOurs => Some(
            "the session left the console (signed out, or another account switched in); \
             nothing of it is on screen to lock",
        ),
        OwnerGoneOutcome::GaveBackUnlocked => Some(
            "ERROR: the session would not lock after its agent ended: this Mac's desk is \
             unlocked and signed in. Lock it at the desk (Control-Command-Q) and check that \
             its lock screen is not turned off by policy",
        ),
    }
}

/// Runs `lock-guard --uid UID [--private [--required]] [--no-record]`:
/// reports itself armed, waits for the agent's pipe to close, and locks the
/// session unless the agent released it first. `--required`
/// (`privacy.desk = "required"`) keeps a private desk dark until the session
/// locks, never giving it back unlocked (shared `lock_after_owner`).
/// `--no-record` (the agent's claim failed): whatever is at the record path
/// is not this attachment's, so it locks and gives the desk back but
/// removes no record and releases no mirror set (F-06). A shown desk's
/// guard does not read that path at all, so it arms without it.
#[must_use]
pub fn run(arguments: &[String]) -> ExitCode {
    let mut uid = None;
    let mut private = false;
    let mut required = false;
    let mut recorded = true;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--uid" => uid = arguments.next().and_then(|value| value.parse::<u32>().ok()),
            "--private" => private = true,
            "--required" => required = true,
            "--no-record" => recorded = false,
            other => {
                eprintln!("lock-guard: unknown argument: {other}");
                return ExitCode::FAILURE;
            }
        }
    }
    // A guard only ever guards its own account's session.
    let Some(uid) = uid.filter(|uid| *uid == crate::service::current_uid() && *uid != 0) else {
        eprintln!("lock-guard: --uid must name this process's own account");
        return ExitCode::FAILURE;
    };
    // Before it reports armed, so before the agent darkens the desk: this
    // process gives the desk back while it is locked, when only the tables
    // kept now bring it back (`desk_privacy::give_back_displays`, #456).
    if private {
        crate::desk_privacy::keep_desk_tables();
    }
    // The record the agent wrote before it started this guard, and the file
    // it is (R5-07), read now and not after the agent dies: nothing on a
    // volume that stalls may stand before the first lock attempt (R6-02).
    // A later claim of this agent keeps that file (`claim_record`).
    let armed_record = match record_path() {
        None => None,
        // Gives nothing back and removes nothing (F-06): it only locks, and
        // arms without the record, as v0.23.2 did after a failed claim.
        Some(_) if !identifies_record(private, recorded) => None,
        Some(path) => {
            let Some(armed) = read_armed_record(&path) else {
                eprintln!(
                    "lock-guard: the attachment record's file could not be identified; not armed"
                );
                return ExitCode::FAILURE;
            };
            Some((path, armed))
        }
    };
    let mut stdout = std::io::stdout().lock();
    if stdout
        .write_all(GUARD_ARMED)
        .and_then(|()| stdout.flush())
        .is_err()
    {
        return ExitCode::FAILURE;
    }
    drop(stdout);
    let mut received = Vec::with_capacity(GUARD_READ_LIMIT);
    let _ = std::io::stdin()
        .lock()
        .take(u64::try_from(GUARD_READ_LIMIT).unwrap_or(u64::MAX))
        .read_to_end(&mut received);
    if guard_end(&received) == GuardEnd::Released {
        return ExitCode::SUCCESS;
    }
    // Nothing is written before the lock is decided: stderr is the dead
    // agent's, and a write to a reader that stalled would hold the lock
    // back. The desk's mirror sets and the record are dealt with before
    // this guard tells anything, for the same reason.
    let desk = WaitingDesk::new(private, required.then_some(DeskPrivacyPlan::Required));
    let mut host = MacOwnerGoneHost::new(uid, desk.private());
    // The record is read again only after the first lock attempt, when the
    // desk is given back (R6-02).
    host.watch = armed_record;
    // Gives the desk back, retried while a display stays dark or the
    // record cannot be read: this process alone holds the tables that
    // light it.
    let outcome = lock_after_owner(&mut host, desk);
    let standing = host.standing();
    let superseded = standing == Some(RecordStanding::Superseded);
    // Whose the record is could not be read: nothing is removed on a guess
    // (R6-05).
    let unknown = standing == Some(RecordStanding::Inconclusive);
    // Still unknown after the retries: nothing is given back on a guess. A
    // session that reads locked may be one Fast User Switching moved to the
    // background, so lighting the desk could show another account's (R8-02).
    let unresolved = host.unresolved_displays();
    // A newer attachment's mirror set is its own. A guard whose agent
    // claimed no record watches the file there only to stand aside for a
    // newer claim: that file is not its own, so it releases and removes
    // nothing (F-06).
    let released = if superseded || unknown || !recorded {
        0
    } else {
        release_desk_left_behind()
    };
    // Read again right before the record goes: a newer attachment may have
    // claimed it while the mirror set was released (R7-01).
    if recorded
        && outcome.clears_record()
        && standing == Some(RecordStanding::Ours)
        && host.standing() == Some(RecordStanding::Ours)
    {
        if let Some((path, _)) = &host.watch {
            let _ = remove_record(path);
        }
    }
    eprintln!("lock-guard: the agent serving a Deck ended without handing the session back");
    for line in host.notes.lines() {
        eprintln!("lock-guard: {line}");
    }
    if superseded {
        eprintln!(
            "lock-guard: a newer attachment claimed the session's record; its desk and record \
             are left to it"
        );
    } else if unknown {
        eprintln!(
            "lock-guard: ERROR: the session's record could not be read to confirm it is still \
             this attachment's; the record and the Pier's mirror set are left as they are"
        );
        if !unresolved.is_empty() {
            eprintln!("lock-guard: ERROR: desk display(s) {unresolved:?} are left dark");
        }
    } else if !unresolved.is_empty() {
        eprintln!(
            "lock-guard: ERROR: desk display(s) {unresolved:?} did not read back lit after {} give-back(s)",
            arcen_session::console_session::owner_death::GIVE_BACK_ATTEMPTS
        );
    }
    if released > 0 {
        eprintln!("lock-guard: {released} desk display(s) taken out of the Pier's mirror set");
    }
    eprintln!(
        "lock-guard: departure=agent_failed outcome={}",
        outcome_token(outcome)
    );
    if let Some(explanation) = outcome_explanation(outcome) {
        eprintln!("lock-guard: {explanation}");
    }
    ExitCode::SUCCESS
}

/// Whether a guard identifies the record's file before it reports armed: a
/// private desk's, whose give-back stands aside for a newer claim, and one
/// whose agent claimed the record, which may remove it. A shown desk's guard
/// whose agent claimed none restores and removes nothing.
const fn identifies_record(private: bool, recorded: bool) -> bool {
    private || recorded
}

/// Takes the desk's displays out of the mirror set a dead agent made them
/// part of (#843), whatever the desk's privacy was and however the lock
/// ended: a shown desk (`private` false) and a console that left the
/// account (`NotOurs`) never reach `give_back`. Returns how many it
/// released, for the caller to tell once nothing waits on the telling.
fn release_desk_left_behind() -> usize {
    crate::attached_desk::release_left_behind()
}

/// What an agent starting in a user's session does about a Deck the agent
/// before it was serving (shared `recover_record`, fail-closed): locks the
/// session first when this session's record says one was attached, or the
/// record cannot be read (the desk darkened meanwhile when `desk` is
/// private, and never given back unlocked when it is required); the record
/// goes once the session is locked, or when it is of another boot or
/// account. Returns what it did.
#[must_use]
pub fn recover_at_start(uid: u32, desk: WaitingDesk) -> StartupRecovery {
    let Some(path) = record_path() else {
        return StartupRecovery::Nothing;
    };
    let done = recover_record(&path, this_session(uid).as_ref(), |recorded_required| {
        // The desk the record says was required stays required, whatever
        // the configuration reads now (R4-02).
        let desk = desk.recovered(recorded_required);
        tracing::warn!(
            target: arcen_telemetry::names::target::SESSION,
            departure = "agent_failed",
            required = (desk == WaitingDesk::Required),
            "the agent before this one ended while a Deck was attached; locking the session first"
        );
        let mut host = MacOwnerGoneHost::new(uid, desk.private());
        let outcome = lock_after_owner(&mut host, desk);
        let unresolved = host.unresolved_displays();
        if !unresolved.is_empty() {
            tracing::error!(
                target: arcen_telemetry::names::target::SESSION,
                displays = ?unresolved,
                "a desk display did not read back lit after the session was handed back; its kept tables stay with this agent"
            );
        }
        let released = release_desk_left_behind();
        for line in host.notes.lines() {
            tracing::warn!(
                target: arcen_telemetry::names::target::SESSION,
                note = %line,
                "the lock after the agent before this one met a problem"
            );
        }
        if released > 0 {
            tracing::info!(
                target: arcen_telemetry::names::target::SESSION,
                released,
                "desk displays taken out of the Pier's mirror set"
            );
        }
        outcome
    });
    match (done.recovery, done.locked) {
        (StartupRecovery::LeaveAlone, _) => tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            "the Deck attachment record names another login session; it is left for that session"
        ),
        (_, Some(outcome)) if !done.removed => tracing::error!(
            target: arcen_telemetry::names::target::SESSION,
            outcome = outcome_token(outcome),
            "the session is not locked; the Deck attachment record stays so the next start locks it"
        ),
        (_, Some(outcome)) => tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            outcome = outcome_token(outcome),
            "the session left by the agent before this one is handed back"
        ),
        _ => {}
    }
    done.recovery
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// A guard that armed neither a guard process nor a record covers
    /// nothing, and is not admitted: the session it would serve is refused
    /// (#712 R5-10).
    #[test]
    fn a_guard_that_armed_nothing_is_not_admitted() {
        let unarmed = LockGuard::unarmed();
        assert_eq!(
            unarmed.cover(),
            arcen_session::console_session::owner_death::OwnerDeathCover::Uncovered
        );
        assert!(unarmed.admit().is_err());
    }

    #[test]
    fn the_record_lives_under_the_accounts_own_home() {
        let path = record_path().expect("HOME is set for tests");
        assert!(path.ends_with("Library/Application Support/Arcen/Pier/deck-attachment"));
        assert!(path.starts_with(std::env::var_os("HOME").expect("HOME")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn this_boot_has_a_stable_identifier() {
        let boot = boot_session().expect("kern.bootsessionuuid");
        assert_eq!(boot_session().as_deref(), Some(boot.as_str()));
        assert!(AttachmentRecord::new("1", &boot, 1).is_some(), "{boot}");
    }

    /// A directory beside the test binary, removed by the caller.
    fn scratch(name: &str) -> PathBuf {
        let binary = std::env::current_exe().expect("test binary");
        let directory = binary
            .parent()
            .expect("binary directory")
            .join(format!("arcen-lock-guard-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("scratch created");
        directory
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_agent_records_its_session_and_the_agent_after_it_locks_first() {
        use arcen_session::console_session::owner_death::{StoredRecord, startup_recovery_in};
        use std::os::unix::fs::PermissionsExt as _;
        let uid = crate::service::current_uid();
        // Read through `kCGSSessionIDKey`, which the session dictionary does
        // not carry, this was `None` in every process and no record was
        // ever written.
        let session = this_session(uid).expect("this process's login session");
        let directory = scratch("record");
        let path = directory.join("deck-attachment");
        assert_eq!(
            startup_recovery_in(&StoredRecord::read(&path), Some(&session)),
            StartupRecovery::Nothing
        );

        let written = write_record(path.clone(), &session).expect("record written");
        assert_eq!(written, path);
        let mode = std::fs::metadata(&path)
            .expect("record")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        // The agent launchd starts next runs in the same login session.
        let restarted = this_session(uid).expect("the same login session");
        assert_eq!(restarted, session);
        assert_eq!(
            startup_recovery_in(&StoredRecord::read(&path), Some(&restarted)),
            StartupRecovery::LockFirst
        );
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[test]
    fn a_record_behind_a_symlink_loop_locks_and_stays() {
        use arcen_session::console_session::owner_death::StoredRecord;
        let directory = scratch("looped");
        let looped = directory.join("deck-attachment");
        // Opening it fails with ELOOP, not NotFound.
        std::os::unix::fs::symlink(&looped, &looped).expect("symlink");
        assert_eq!(StoredRecord::read(&looped), StoredRecord::Unreadable);
        let current = AttachmentRecord::new("100017", "6F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0", 501)
            .expect("record");
        let done = recover_record(&looped, Some(&current), |_| {
            OwnerGoneOutcome::GaveBackUnlocked
        });
        assert_eq!(done.recovery, StartupRecovery::LockFirst);
        assert!(!done.removed);
        assert!(std::fs::symlink_metadata(&looped).is_ok());
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[test]
    fn overlapping_guards_leave_the_record_to_the_last_of_them() {
        let directory = scratch("overlap");
        let path = directory.join("deck-attachment");
        let record = AttachmentRecord::new("100017", "6F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0", 501)
            .expect("record");
        // An attachment being set up, and a streamed sign-in's hand-over
        // held beside it (#595).
        let attachment = LockGuard::record_only(path.clone(), &record).expect("attachment");
        let file = || {
            use std::os::unix::fs::MetadataExt as _;
            let metadata = std::fs::metadata(&path).expect("record");
            (metadata.dev(), metadata.ino())
        };
        let armed = file();
        let held = LockGuard::record_only(path.clone(), &record).expect("hand-over");
        assert_eq!(
            file(),
            armed,
            "the attachment's guard still reads the record as the file it was armed with (R6-02)"
        );
        held.release();
        assert!(path.exists(), "the attachment still stands on the record");
        drop(attachment);
        assert!(!path.exists(), "the last holder removes it");

        // A hand-over standing down for its successor leaves the record.
        let successor = LockGuard::record_only(path.clone(), &record).expect("successor");
        let taken = LockGuard::record_only(path.clone(), &record).expect("taken");
        taken.stand_down();
        assert!(path.exists());
        successor.release();
        assert!(!path.exists());
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    // A3-07: a hand-back that could not give the desk back hands it to the
    // recovery: its record stays for the guard (or a restarted agent), and
    // the next Deck's hand-back still removes its own.
    #[test]
    fn a_desk_not_given_back_leaves_its_record_to_the_recovery() {
        let directory = scratch("owed");
        let path = directory.join("deck-attachment");
        let record = AttachmentRecord::new("100017", "6F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0", 501)
            .expect("record");
        let owed = LockGuard::record_only(path.clone(), &record).expect("attachment");
        owed.hand_to_recovery();
        assert!(path.exists(), "the recovery is keyed on the record");
        std::fs::remove_file(&path).expect("record removed by the guard process");
        let next = LockGuard::record_only(path.clone(), &record).expect("next session");
        next.release();
        assert!(!path.exists());
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[test]
    fn a_session_that_panicked_leaves_later_hand_backs_their_record() {
        let directory = scratch("panicked");
        let path = directory.join("deck-attachment");
        let record = AttachmentRecord::new("100017", "6F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0", 501)
            .expect("record");
        let guard = LockGuard::record_only(path.clone(), &record).expect("panicking session");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = guard;
            panic!("a session panicked");
        }));
        assert!(panicked.is_err());
        assert!(path.exists(), "a panicking session leaves its record");
        // The guard process locks the session and removes the record.
        std::fs::remove_file(&path).expect("record removed by the guard process");

        // The agent goes on: the next Deck's own hand-back removes its record.
        let next = LockGuard::record_only(path.clone(), &record).expect("next session");
        next.release();
        assert!(
            !path.exists(),
            "no holder left behind by the panicked session"
        );
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[test]
    fn a_session_that_panicked_beside_another_holder_leaves_the_next_a_new_file() {
        let directory = scratch("panicked-beside");
        let path = directory.join("deck-attachment");
        let record = AttachmentRecord::new("100017", "6F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0", 501)
            .expect("record");
        let file = || {
            use std::os::unix::fs::MetadataExt as _;
            let metadata = std::fs::metadata(&path).expect("record");
            (metadata.dev(), metadata.ino())
        };
        let holding = LockGuard::record_only(path.clone(), &record).expect("holder");
        let guard = LockGuard::record_only(path.clone(), &record).expect("panicking session");
        let armed = file();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = guard;
            panic!("a session panicked");
        }));
        assert!(panicked.is_err());
        // Its guard fired with the file it was armed with: the next
        // attachment's record must read to it as a newer one.
        let next = LockGuard::record_only(path.clone(), &record).expect("next session");
        let renewed = file();
        assert_ne!(renewed, armed, "the fired guard's file is not kept");
        let beside = LockGuard::record_only(path.clone(), &record).expect("beside");
        assert_eq!(file(), renewed, "the new file is kept by later claims");
        beside.release();
        next.release();
        holding.release();
        assert!(!path.exists(), "the last holder removes it");
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[test]
    fn a_guard_whose_record_cannot_be_identified_is_not_armed() {
        let directory = scratch("unidentified");
        let looped = directory.join("deck-attachment");
        assert_eq!(
            read_armed_record(&looped).map(|seen| seen.stored),
            Some(StoredRecord::Absent)
        );
        // Opening it fails with ELOOP: no file to identify.
        std::os::unix::fs::symlink(&looped, &looped).expect("symlink");
        assert_eq!(read_armed_record(&looped), None);
        // A directory has an identity but is no record (R7-04).
        let folder = directory.join("folder");
        std::fs::create_dir(&folder).expect("folder");
        assert_eq!(read_armed_record(&folder), None);
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[test]
    fn only_a_shown_desks_guard_without_a_record_arms_without_reading_it() {
        // Its agent could not claim the record, so the record path may not
        // even be readable: it arms and only locks.
        assert!(!identifies_record(false, false));
        // A private desk's guard and a recorded guard still identify it
        // (`read_armed_record`) or do not arm.
        assert!(identifies_record(true, false));
        assert!(identifies_record(false, true));
        assert!(identifies_record(true, true));
    }

    #[test]
    fn a_held_record_that_cannot_be_read_is_not_replaced() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let directory = scratch("held-unreadable");
        let path = directory.join("deck-attachment");
        let record = AttachmentRecord::new("100017", "6F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0", 501)
            .expect("record");
        let file = || {
            let metadata = std::fs::metadata(&path).expect("record");
            (metadata.dev(), metadata.ino())
        };
        let holding = LockGuard::record_only(path.clone(), &record).expect("holder");
        let armed = file();
        let mode = |bits| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(bits));
        mode(0o000).expect("unreadable");
        let beside = LockGuard::record_only(path.clone(), &record).expect("beside");
        mode(0o600).expect("readable again");
        assert_eq!(
            file(),
            armed,
            "the holder's guard still reads its own file (R7-02)"
        );
        beside.release();
        holding.release();
        assert!(!path.exists());
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[test]
    fn a_guard_runs_only_for_its_own_account() {
        let other = crate::service::current_uid().wrapping_add(1).to_string();
        assert_eq!(run(&["--uid".to_owned(), other]), ExitCode::FAILURE);
        assert_eq!(run(&["--bogus".to_owned()]), ExitCode::FAILURE);
    }
}
