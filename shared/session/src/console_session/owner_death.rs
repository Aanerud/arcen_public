// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A Pier process that dies while a Deck is attached to the user's session
//! (ADR 0025 §4: disconnect locks, never ends).
//!
//! The process serving the Deck locks the session when the Deck leaves
//! ([`super::DETACH_STEPS`]). If that process dies, the operating system
//! gives the desk its displays and input back at once, and the session is
//! unlocked. Something that outlives the process must lock it, and it must
//! do so before anything else is given back. Two mechanisms do this, and a
//! Pier uses whichever its operating system allows:
//!
//! - **A lock guard.** When a Deck is attached, the owner starts a small
//!   process outside its own process group. The guard reads a pipe from the
//!   owner and reports [`GUARD_ARMED`] once it is ready. Once the owner has
//!   handed the session back itself, it sends [`GUARD_RELEASE`]. Anything
//!   else means the owner is gone: the pipe closing without a release (which
//!   happens however the owner dies, `SIGKILL` included), a partial line, or
//!   noise. The guard then locks the session ([`guard_end`]).
//! - **An attachment record.** When a Deck is attached, the owner writes a
//!   record naming the operating system's login session, the boot it
//!   belongs to (a per-boot identifier, never a boot time: a clock step
//!   moves the boot time) and the account, and removes it after the hand-back.
//!   Whether the desk was required private is kept beside it, in a
//!   [desk sidecar](desk_sidecar_path), so the record itself stays readable
//!   by every earlier Pier. A Pier
//!   process that starts in the same login session and boot and finds such a
//!   record locks the session before it serves anything
//!   ([`startup_recovery`]). A record from another login session or boot is
//!   stale, because the session it names has ended, and is discarded. A
//!   record that cannot be read is treated as this session's, so the check
//!   fails closed.
//!
//!   A service that runs outside its users' sessions decides with
//!   [`service_startup_recovery`] instead: it compares the record with every
//!   login session alive now, and locks only the one it names exactly. A
//!   record it cannot read names no session, so it locks none: locking
//!   whoever holds the console now could lock an account the record never
//!   named.
//!
//! The Linux Pier's service runs outside the session and keeps a root
//! journal of the console it made private (`recover_console`). The macOS
//! Pier's per-user agent uses both mechanisms in its own session. The
//! Windows Pier's broker uses both from session 0: its guard is a `LocalSystem`
//! process outside the broker, and the record names the WTS session and its
//! logon, the boot, and the account's SID.

use super::Departure;

/// What a lock guard writes to its owner once it watches the pipe: the
/// owner knows the session is covered from then on.
pub const GUARD_ARMED: &[u8] = b"arcen-lock-guard armed\n";

/// What the owner writes to its lock guard after handing the session back
/// itself (locked, or deliberately not: the console went to another
/// account, or the lock was refused for the whole grace).
pub const GUARD_RELEASE: &[u8] = b"arcen-lock-guard release\n";

/// The most a guard reads from its owner: a release, and one byte more to
/// tell a release from a release followed by noise.
pub const GUARD_READ_LIMIT: usize = GUARD_RELEASE.len() + 1;

/// How a lock guard's watch over its owner ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardEnd {
    /// The owner handed the session back itself; the guard does nothing.
    Released,
    /// The owner is gone without handing the session back: the guard
    /// locks it.
    OwnerGone,
}

impl GuardEnd {
    /// Why the Deck's attachment ended, when the guard must act on it.
    #[must_use]
    pub const fn departure(self) -> Option<Departure> {
        match self {
            Self::Released => None,
            Self::OwnerGone => Some(Departure::AgentFailed),
        }
    }
}

/// Reads what a lock guard received from its owner before the pipe closed
/// (at most [`GUARD_READ_LIMIT`] bytes): only an exact [`GUARD_RELEASE`]
/// releases it.
#[must_use]
pub fn guard_end(received: &[u8]) -> GuardEnd {
    if received == GUARD_RELEASE {
        GuardEnd::Released
    } else {
        GuardEnd::OwnerGone
    }
}

/// The first line of an attachment record.
const RECORD_HEADER: &str = "arcen-attachment 1";
/// The longest token (login session, boot) a record holds.
const MAX_TOKEN: usize = 64;
/// The longest Windows SID a record holds: `S-1-` and fifteen 32-bit
/// sub-authorities fit in 184 bytes.
const MAX_SID: usize = 184;

/// The account a recorded login session belongs to, as its platform names
/// accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordAccount {
    /// A POSIX user id (Linux, macOS).
    Uid(u32),
    /// A Windows security identifier in its string form (`S-1-5-21-…`).
    Sid(String),
}

impl RecordAccount {
    /// A SID account, or `None` unless `sid` is `S-` followed by at least
    /// two dash-separated decimal components, at most 184 bytes.
    #[must_use]
    pub fn sid(sid: &str) -> Option<Self> {
        sid_valid(sid).then(|| Self::Sid(sid.to_owned()))
    }

    fn to_line(&self) -> String {
        match self {
            Self::Uid(uid) => format!("uid {uid}"),
            Self::Sid(sid) => format!("sid {sid}"),
        }
    }

    fn parse_line(line: &str) -> Option<Self> {
        if let Some(uid) = line.strip_prefix("uid ") {
            return u32::try_from(parse_decimal(uid)?).ok().map(Self::Uid);
        }
        Self::sid(line.strip_prefix("sid ")?)
    }
}

/// A Deck attached to a login session, as recorded for the next Pier
/// process that starts in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRecord {
    /// The operating system's login session, as the platform names it (a
    /// security session id, a logind session id, a WTS session and logon
    /// id): `[A-Za-z0-9._:-]`, at most 64 bytes.
    pub login_session: String,
    /// The boot the session belongs to, as a per-boot identifier (a boot
    /// session UUID, a boot id; never a boot time, which moves when the
    /// clock is stepped): a login session id may be reused after a restart.
    /// The same characters and length as `login_session`.
    pub boot: String,
    /// The account the session belongs to.
    pub account: RecordAccount,
}

impl AttachmentRecord {
    /// A record of a POSIX account's session, or `None` when the
    /// login-session or boot token is not a short identifier.
    #[must_use]
    pub fn new(login_session: &str, boot: &str, uid: u32) -> Option<Self> {
        Self::for_account(login_session, boot, RecordAccount::Uid(uid))
    }

    /// A record of `account`'s session, or `None` when the login-session or
    /// boot token is not a short identifier or the SID is malformed.
    #[must_use]
    pub fn for_account(login_session: &str, boot: &str, account: RecordAccount) -> Option<Self> {
        let account_valid = match &account {
            RecordAccount::Uid(_) => true,
            RecordAccount::Sid(sid) => sid_valid(sid),
        };
        (token_valid(login_session) && token_valid(boot) && account_valid).then(|| Self {
            login_session: login_session.to_owned(),
            boot: boot.to_owned(),
            account,
        })
    }

    /// The record as stored.
    #[must_use]
    pub fn to_text(&self) -> String {
        format!(
            "{RECORD_HEADER}\nlogin_session {}\nboot {}\n{}\n",
            self.login_session,
            self.boot,
            self.account.to_line()
        )
    }

    /// Parses a stored record, strictly: the header, the three fields in
    /// order, then only `key value` lines, which are ignored: a later Pier
    /// may add fields, and a record it wrote must still name its session to
    /// this one rather than read as unreadable (which locks whatever session
    /// this process starts in).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut lines = text.strip_suffix('\n')?.split('\n');
        if lines.next()? != RECORD_HEADER {
            return None;
        }
        let login_session = lines.next()?.strip_prefix("login_session ")?;
        let boot = lines.next()?.strip_prefix("boot ")?;
        let account = RecordAccount::parse_line(lines.next()?)?;
        if !lines.all(later_field) {
            return None;
        }
        Self::for_account(login_session, boot, account)
    }
}

/// A field a later Pier may append to a record: `key value`, the key
/// lowercase ASCII letters, digits and `_`, the value not empty.
fn later_field(line: &str) -> bool {
    line.split_once(' ').is_some_and(|(key, value)| {
        !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            && !value.is_empty()
    })
}

fn sid_valid(sid: &str) -> bool {
    let Some(components) = sid.strip_prefix("S-") else {
        return false;
    };
    sid.len() <= MAX_SID
        && components.split('-').count() >= 2
        && components
            .split('-')
            .all(|part| (1..=10).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()))
}

fn token_valid(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_TOKEN
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn parse_decimal(text: &str) -> Option<u64> {
    if text.is_empty() || text.len() > 20 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// What a Pier process found where its attachment record lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredRecord {
    /// Nothing there: the read failed with `NotFound`, and only that.
    Absent,
    /// Something there that could not be read (permissions, a symlink loop,
    /// an I/O error, text that is not UTF-8). It may be this session's
    /// record, so it is not trusted to be absent: it locks.
    Unreadable,
    /// The stored text, at most [`StoredRecord::READ_LIMIT`] bytes of it.
    Text(String),
}

impl StoredRecord {
    /// How much of a record is read; longer than any record, so a larger
    /// file fails to parse (and locks) rather than being trusted.
    pub const READ_LIMIT: u64 = 512;

    /// Reads the record at `path`, at most [`Self::READ_LIMIT`] bytes.
    #[must_use]
    pub fn read(path: &std::path::Path) -> Self {
        use std::io::Read as _;
        Self::from_read(std::fs::File::open(path).and_then(|file| {
            let mut text = String::new();
            file.take(Self::READ_LIMIT)
                .read_to_string(&mut text)
                .map(|_| text)
        }))
    }

    /// Classifies a read of the record: only `NotFound` is "no record".
    #[must_use]
    pub fn from_read(read: std::io::Result<String>) -> Self {
        match read {
            Ok(text) => Self::Text(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Absent,
            Err(_) => Self::Unreadable,
        }
    }
}

/// What a Pier process does with the attachment record it finds at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupRecovery {
    /// No record: nothing was attached.
    Nothing,
    /// A Deck was attached to this login session when the process before
    /// this one ended, or the record cannot be trusted: lock the session
    /// before serving anything, and remove the record only once it is
    /// locked ([`Self::removes_record`]).
    LockFirst,
    /// The record is of an earlier boot or another account: remove it.
    Stale,
    /// The record names another login session of this boot and account
    /// (the process runs outside it, such as over SSH, or the account's
    /// earlier login session): neither lock nor remove; it is that
    /// session's agent's, or the next boot's, to decide.
    LeaveAlone,
}

impl StartupRecovery {
    /// Why the Deck's attachment ended, when the session must be locked.
    #[must_use]
    pub const fn departure(self) -> Option<Departure> {
        match self {
            Self::LockFirst => Some(Departure::AgentFailed),
            Self::Nothing | Self::Stale | Self::LeaveAlone => None,
        }
    }

    /// Whether the record is removed after this recovery, `locked` being
    /// how the lock of [`Self::LockFirst`] ended. A session left unlocked
    /// keeps its record, so the next start tries again.
    #[must_use]
    pub const fn removes_record(self, locked: Option<OwnerGoneOutcome>) -> bool {
        match self {
            Self::Stale => true,
            Self::LockFirst => match locked {
                Some(outcome) => outcome.clears_record(),
                None => false,
            },
            Self::Nothing | Self::LeaveAlone => false,
        }
    }
}

/// Decides what a Pier process starting in login session `current` does
/// with the stored record `stored` (`None`: no record). A record that
/// cannot be parsed locks: it may be this session's, and a lock is only
/// ever a password away. A record of another login session is stale only
/// when it is of another boot or account; one of this boot and account is
/// left alone, since only the agent in that session may judge it.
#[must_use]
pub fn startup_recovery(stored: Option<&str>, current: &AttachmentRecord) -> StartupRecovery {
    let Some(text) = stored else {
        return StartupRecovery::Nothing;
    };
    match AttachmentRecord::parse(text) {
        None => StartupRecovery::LockFirst,
        Some(record) if record == *current => StartupRecovery::LockFirst,
        Some(record) if record.boot != current.boot || record.account != current.account => {
            StartupRecovery::Stale
        }
        Some(_) => StartupRecovery::LeaveAlone,
    }
}

/// [`startup_recovery`] for what a Pier process found
/// ([`StoredRecord`]), when its own login session may not be readable
/// (`current` is `None`). A record that cannot be read, or one a process
/// that cannot name its session finds, locks: it may be this session's.
#[must_use]
pub fn startup_recovery_in(
    stored: &StoredRecord,
    current: Option<&AttachmentRecord>,
) -> StartupRecovery {
    match (stored, current) {
        (StoredRecord::Absent, _) => StartupRecovery::Nothing,
        (StoredRecord::Unreadable, _) | (StoredRecord::Text(_), None) => StartupRecovery::LockFirst,
        (StoredRecord::Text(text), Some(current)) => startup_recovery(Some(text), current),
    }
}

/// What [`recover_record`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordRecovery {
    /// What the record asked for.
    pub recovery: StartupRecovery,
    /// How the lock ended, when the record asked for one.
    pub locked: Option<OwnerGoneOutcome>,
    /// Whether the record was removed.
    pub removed: bool,
}

/// What a [desk sidecar](desk_sidecar_path) holds when the attachment's desk
/// was required private ([`WaitingDesk::Required`](super::lock_wait::WaitingDesk::Required)).
pub const DESK_REQUIRED: &str = "arcen-attachment-desk 1\nrequired\n";

/// Where the desk sidecar of the record at `record` lives: beside it, its
/// file name with `.desk` appended. It says whether the attachment's desk
/// was required private, so recovery holds it so whatever the
/// configuration reads by then (R4-02). It is kept out of the record
/// itself, which every earlier Pier must still read as its session's.
#[must_use]
pub fn desk_sidecar_path(record: &std::path::Path) -> std::path::PathBuf {
    let mut name = record.as_os_str().to_owned();
    name.push(".desk");
    std::path::PathBuf::from(name)
}

/// Whether the desk sidecar beside the record at `record` says the desk was
/// required private. Its exact [`DESK_REQUIRED`] text does; a missing
/// sidecar (an attachment recorded before sidecars existed) or one with
/// other text leaves the desk to the caller's configuration, as before. A
/// sidecar that exists but cannot be read is held required: like an
/// unreadable record, it fails closed.
#[must_use]
pub fn recorded_required_desk(record: &std::path::Path) -> bool {
    use std::io::Read as _;
    let mut text = String::new();
    match std::fs::File::open(desk_sidecar_path(record)).and_then(|file| {
        file.take(StoredRecord::READ_LIMIT)
            .read_to_string(&mut text)
    }) {
        Ok(_) => text == DESK_REQUIRED,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Removes the record at `path` and its desk sidecar. Returns whether the
/// record was removed; a sidecar left without a record is never read.
#[must_use]
pub fn remove_record(path: &std::path::Path) -> bool {
    let removed = std::fs::remove_file(path).is_ok();
    let _ = std::fs::remove_file(desk_sidecar_path(path));
    removed
}

/// The attachment record a lock guard found at the record's path: what was
/// stored, and which file it was read from (device and inode, `None` when
/// that could not be read). A claim writes a new file over the path (one
/// beside another holder in the same Pier process keeps that holder's
/// identical file), so a newer attachment's record is another file even
/// when it names the same session, boot and account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordSeen {
    /// What was stored there.
    pub stored: StoredRecord,
    /// The file it was read from.
    pub file: Option<(u64, u64)>,
}

/// Where the record a lock guard found when it was armed stands now
/// ([`record_standing`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordStanding {
    /// The record the owner left is still there, read as the same file:
    /// the guard may give the desk back and remove it.
    Ours,
    /// Nothing is there (the next Pier process recovered it). No newer
    /// attachment has claimed the path, as one writes its record before it
    /// makes its desk private, so the guard may still give the desk back,
    /// but has no record to remove.
    Gone,
    /// A newer attachment claimed the path, read as another file or another
    /// record: its desk and its record are its own, so the guard gives
    /// nothing back and removes nothing (R5-07).
    Superseded,
    /// The path could not be read well enough to say whose record is there
    /// (an I/O error, or a file whose identity could not be read). Not a
    /// newer attachment's: the guard keeps what it holds, gives nothing
    /// back, removes nothing, and reads again (R6-05).
    Inconclusive,
}

/// Where the record `armed` (read when the guard was armed, before its
/// owner could die, R6-02) stands, given what is there `now`. Only a
/// successful reading decides: another file (device and inode) or another
/// record is [`RecordStanding::Superseded`], the same file is
/// [`RecordStanding::Ours`], and a reading that cannot tell is
/// [`RecordStanding::Inconclusive`], never a newer attachment's.
#[must_use]
pub fn record_standing(armed: &RecordSeen, now: &RecordSeen) -> RecordStanding {
    let text = match &now.stored {
        StoredRecord::Absent => return RecordStanding::Gone,
        StoredRecord::Unreadable => return RecordStanding::Inconclusive,
        StoredRecord::Text(text) => text,
    };
    let other_record = match &armed.stored {
        StoredRecord::Absent => true,
        StoredRecord::Text(then) => then != text,
        StoredRecord::Unreadable => false,
    };
    if other_record {
        return RecordStanding::Superseded;
    }
    match (armed.file, now.file) {
        (Some(then), Some(seen)) if then == seen => RecordStanding::Ours,
        (Some(_), Some(_)) => RecordStanding::Superseded,
        _ => RecordStanding::Inconclusive,
    }
}

/// What a Pier process starting in `current` does with the record at
/// `path`: [`startup_recovery_in`] on what is there, `lock` when that is
/// [`StartupRecovery::LockFirst`] (given whether its
/// [desk sidecar](recorded_required_desk) says the desk was required
/// private), and the record and its sidecar removed only when
/// [`StartupRecovery::removes_record`] says so. Fails closed: a record that
/// cannot be read locks, a session left unlocked keeps its record, and
/// another login session's record is left alone.
pub fn recover_record(
    path: &std::path::Path,
    current: Option<&AttachmentRecord>,
    lock: impl FnOnce(bool) -> OwnerGoneOutcome,
) -> RecordRecovery {
    let recovery = startup_recovery_in(&StoredRecord::read(path), current);
    let locked =
        (recovery == StartupRecovery::LockFirst).then(|| lock(recorded_required_desk(path)));
    let removed = recovery.removes_record(locked) && remove_record(path);
    RecordRecovery {
        recovery,
        locked,
        removed,
    }
}

/// The holders, within one agent, of an account's one attachment record.
///
/// Every guard of an account writes and removes the same record. While two
/// overlap (a streamed sign-in's hand-over held beside an attachment still
/// being set up, or a take-over beside the hand-over it took), a holder
/// that lets go must not remove a record another one still stands on: a
/// Deck could stream with no record, and an agent restarted after a death
/// that took the guard too would find nothing to lock. So the record goes
/// only with its last holder.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecordHolders {
    holders: usize,
    /// A holder's guard fired while the agent went on, armed with the file
    /// now on disk.
    fired: bool,
}

impl RecordHolders {
    /// One more holder wrote (or re-wrote) the record.
    pub const fn claim(&mut self) {
        self.holders = self.holders.saturating_add(1);
    }

    /// A holder handed the session back itself. Returns whether the record
    /// is to be removed: only when no other holder stands on it.
    pub const fn release(&mut self) -> bool {
        self.holders = self.holders.saturating_sub(1);
        self.holders == 0
    }

    /// A holder stood down for a successor that wrote its own record: the
    /// record is never removed by it, even when it was the last holder (a
    /// successor whose record could not be written leaves the stale one,
    /// which locks at the next start).
    pub const fn stand_down(&mut self) {
        self.holders = self.holders.saturating_sub(1);
    }

    /// Whether any holder stands on the record.
    #[must_use]
    pub const fn held(&self) -> bool {
        self.holders > 0
    }

    /// A holder's guard fired while the agent goes on (a session that
    /// panicked): it stands down, and its guard still acts on the file it
    /// was armed with, so the next claim writes a new file rather than keep
    /// that one (R6-02).
    pub const fn fire(&mut self) {
        self.stand_down();
        self.fired = true;
    }

    /// Whether a claim may keep the record on disk rather than write a new
    /// file: another holder stands on it and no guard armed with it fired.
    #[must_use]
    pub const fn keeps_file(&self) -> bool {
        self.held() && !self.fired
    }

    /// A claim wrote a new file over the record: no guard armed with it
    /// has fired.
    pub const fn rewritten(&mut self) {
        self.fired = false;
    }
}

/// What a service that runs outside its users' sessions does with the
/// attachment record it finds at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceStartupRecovery {
    /// No record: nothing was attached.
    Nothing,
    /// The login session the record names is alive, in this boot, with the
    /// same account: lock it before giving the desk anything back, then
    /// remove the record.
    LockFirst(AttachmentRecord),
    /// No login session alive now is the one the record names (it ended, or
    /// its id now belongs to another logon, account or boot): remove it
    /// without locking anyone.
    Stale,
    /// The record cannot be read, so it names no session: lock nobody, and
    /// keep it aside for the operator.
    Unreadable,
}

impl ServiceStartupRecovery {
    /// Why the Deck's attachment ended, when a session must be locked.
    #[must_use]
    pub const fn departure(&self) -> Option<Departure> {
        match self {
            Self::LockFirst(_) => Some(Departure::AgentFailed),
            Self::Nothing | Self::Stale | Self::Unreadable => None,
        }
    }
}

/// Decides what a service starting outside its users' sessions does with
/// the stored record `stored` (`None`: no record), given every login session
/// `alive` now, each described as a record would describe it (this boot, its
/// logon, its account). Only an exact match is locked: a login session id
/// reused by another logon, account or boot is not the recorded one.
#[must_use]
pub fn service_startup_recovery(
    stored: Option<&str>,
    alive: &[AttachmentRecord],
) -> ServiceStartupRecovery {
    let Some(text) = stored else {
        return ServiceStartupRecovery::Nothing;
    };
    let Some(record) = AttachmentRecord::parse(text) else {
        return ServiceStartupRecovery::Unreadable;
    };
    if alive.contains(&record) {
        ServiceStartupRecovery::LockFirst(record)
    } else {
        ServiceStartupRecovery::Stale
    }
}

/// What covers an attached session if the process serving it dies, known
/// before the session is served (#711). An owner that could arm neither
/// mechanism must not serve: nothing would lock a session it unlocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerDeathCover {
    /// A lock guard watches the owner and locks at once. `record` says
    /// whether the attachment record also covers a guard stopped with it.
    Guard {
        /// The attachment record was written too.
        record: bool,
    },
    /// Only the attachment record: the session is locked when the Pier
    /// starts again, not when the owner dies.
    RecordOnly,
    /// Neither started.
    Uncovered,
}

impl OwnerDeathCover {
    /// The cover from what the owner armed.
    #[must_use]
    pub const fn new(guard_armed: bool, record_written: bool) -> Self {
        match (guard_armed, record_written) {
            (true, record) => Self::Guard { record },
            (false, true) => Self::RecordOnly,
            (false, false) => Self::Uncovered,
        }
    }

    /// The log token: `guard_and_record`, `guard_only`, `record_only` or
    /// `uncovered`.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Guard { record: true } => "guard_and_record",
            Self::Guard { record: false } => "guard_only",
            Self::RecordOnly => "record_only",
            Self::Uncovered => "uncovered",
        }
    }

    /// Whether the session may be served with this cover.
    ///
    /// # Errors
    ///
    /// [`UncoveredAttachment`] when neither mechanism is armed.
    pub const fn admit(self) -> Result<Self, UncoveredAttachment> {
        match self {
            Self::Uncovered => Err(UncoveredAttachment),
            covered => Ok(covered),
        }
    }
}

/// A session refused because nothing would lock it if its owner died.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UncoveredAttachment;

impl std::fmt::Display for UncoveredAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("neither the lock guard nor the attachment record could be armed")
    }
}

impl std::error::Error for UncoveredAttachment {}

/// The `reason_class` of a sign-in refused for [`UncoveredAttachment`].
pub const UNCOVERED_REASON_CLASS: &str = "owner_guard_unarmed";

/// What the Deck is told when a session was refused for
/// [`UncoveredAttachment`].
pub const DECK_REASON_UNCOVERED: &str = "The host could not make sure the session locks if the host service stops, so it refused the session. See its service log.";

/// What a process that outlives the owner (a lock guard, or the next Pier
/// process finding a record) can do to the session and the desk.
pub trait OwnerGoneHost {
    /// Whether the console is this session's account's, read once now.
    fn console_is_ours(&mut self) -> bool;
    /// Makes the desk private again, as far as this process can (on macOS,
    /// darkens the desk's displays). Called before every lock attempt.
    fn keep_private(&mut self);
    /// Asks the session to lock and waits, bounded, until it reports
    /// itself locked.
    fn lock(&mut self) -> bool;
    /// Gives back what [`Self::keep_private`] took. What could not be
    /// given back stays the host's, for the next give-back.
    fn give_back(&mut self);
    /// Whether everything [`Self::keep_private`] took has been given back
    /// (on macOS, every darkened display reads back lit). A host that keeps
    /// nothing private has nothing outstanding.
    fn all_given_back(&self) -> bool {
        true
    }
    /// Waits, keeping the desk private meanwhile when it is.
    fn wait(&mut self, duration: std::time::Duration);
    /// How long since the owner was found gone.
    fn elapsed(&self) -> std::time::Duration;
    /// The session has refused to lock for [`super::UNLOCKED_GRACE`] and the
    /// desk is required private: it stays private until the session locks.
    /// Called once, when the hold begins, for the host to report it.
    fn held(&mut self) {}
}

/// How many times [`lock_after_owner`] gives the desk back before it ends,
/// when a give-back leaves part of it private (a display whose picture
/// could not be proved restored): the guard is the only process that still
/// holds what restores it, and goes once it returns.
pub const GIVE_BACK_ATTEMPTS: u32 = 5;

/// The pause between those attempts.
pub const GIVE_BACK_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

/// Gives the desk back, and again every [`GIVE_BACK_RETRY`] while
/// something is outstanding, at most [`GIVE_BACK_ATTEMPTS`] times.
fn give_back_settled(host: &mut impl OwnerGoneHost) {
    host.give_back();
    for _ in 1..GIVE_BACK_ATTEMPTS {
        if host.all_given_back() {
            return;
        }
        host.wait(GIVE_BACK_RETRY);
        host.give_back();
    }
}

/// How [`lock_after_owner`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerGoneOutcome {
    /// The session is locked; the desk got it back on the lock screen.
    Locked,
    /// The console is another account's (or the login window's): the
    /// session is not on screen, and the desk was left to whoever holds it.
    NotOurs,
    /// The session would not lock for [`super::UNLOCKED_GRACE`]; the desk
    /// got it back unlocked, as after a hand-back whose lock was refused.
    GaveBackUnlocked,
}

impl OwnerGoneOutcome {
    /// Whether the attachment record may go: only once the session is
    /// locked. A session left unlocked (refused, or behind another
    /// account's console) keeps it for the next start to try again.
    #[must_use]
    pub const fn clears_record(self) -> bool {
        matches!(self, Self::Locked)
    }
}

/// The hand-back a lock guard (or the next Pier process) does for an owner
/// that died: [`super::DETACH_STEPS`] from the start. The desk is kept
/// private when `desk` is (it was while the Deck was attached), then the
/// session is locked, then the desk gets back what was taken. The wait is
/// the live hand-back's ([`LockWait`](super::lock_wait::LockWait)): a lock
/// that fails is asked again every
/// [`LOCK_RETRY`](super::desk_privacy::LOCK_RETRY) for at most
/// [`super::UNLOCKED_GRACE`], and a
/// [`WaitingDesk::Required`](super::lock_wait::WaitingDesk::Required) desk
/// (`privacy.desk = "required"`) is never given back unlocked: it stays
/// private and the lock is asked for again every
/// [`HELD_LOCK_RETRY`](super::lock_wait::HELD_LOCK_RETRY) until the session
/// locks or the console leaves the account. A console read as another
/// account's on
/// [`CONSOLE_AWAY_READINGS`](super::desk_privacy::CONSOLE_AWAY_READINGS)
/// consecutive readings is left alone: one failed reading is not a switch of
/// account, and nothing of another account's desk is darkened. A required
/// desk is kept private through those readings and given back only once the
/// console has left (R4-01): a reading that is merely inconclusive never
/// shows the unlocked session. A give-back that leaves part of the desk
/// private is retried ([`GIVE_BACK_ATTEMPTS`]) before this returns (R4-08).
pub fn lock_after_owner(
    host: &mut impl OwnerGoneHost,
    desk: super::lock_wait::WaitingDesk,
) -> OwnerGoneOutcome {
    use super::lock_wait::{LockAttempt, LockWait, LockWaitEnd, LockWaitVerdict};
    let mut wait = LockWait::for_desk(desk);
    let mut kept_private = false;
    loop {
        let attempt = if host.console_is_ours() {
            if desk.private() {
                host.keep_private();
                kept_private = true;
            }
            if host.lock() {
                LockAttempt::Locked
            } else {
                LockAttempt::NotLocked
            }
        } else {
            // A required desk stays private until the wait confirms the
            // console left (`LockWaitEnd::ConsoleLeft`) on consecutive
            // readings.
            if kept_private && desk != super::lock_wait::WaitingDesk::Required {
                host.give_back();
                kept_private = false;
            }
            LockAttempt::NotOurs
        };
        let pause = match wait.next(attempt, host.elapsed()) {
            LockWaitVerdict::RetryAfter(pause) => pause,
            LockWaitVerdict::HoldPrivate { retry_after, first } => {
                if first {
                    host.held();
                }
                retry_after
            }
            LockWaitVerdict::Done(end) => {
                if kept_private || !host.all_given_back() {
                    give_back_settled(host);
                }
                return match end {
                    LockWaitEnd::Locked => OwnerGoneOutcome::Locked,
                    LockWaitEnd::ConsoleLeft => OwnerGoneOutcome::NotOurs,
                    LockWaitEnd::GraceExpired | LockWaitEnd::YieldedToNewDeck => {
                        OwnerGoneOutcome::GaveBackUnlocked
                    }
                };
            }
        };
        host.wait(pause);
    }
}

#[cfg(test)]
mod tests {
    use super::super::lock_wait::WaitingDesk;
    use super::*;
    use std::time::Duration;

    #[test]
    fn an_owner_serves_only_with_a_guard_or_a_record() {
        assert_eq!(
            OwnerDeathCover::new(true, true).admit(),
            Ok(OwnerDeathCover::Guard { record: true })
        );
        assert_eq!(
            OwnerDeathCover::new(true, false).admit(),
            Ok(OwnerDeathCover::Guard { record: false })
        );
        assert_eq!(
            OwnerDeathCover::new(false, true).admit(),
            Ok(OwnerDeathCover::RecordOnly)
        );
        assert_eq!(
            OwnerDeathCover::new(false, false).admit(),
            Err(UncoveredAttachment)
        );
        assert_eq!(OwnerDeathCover::new(false, false).token(), "uncovered");
        assert_eq!(OwnerDeathCover::new(false, true).token(), "record_only");
    }

    #[test]
    fn the_record_goes_only_with_its_last_holder() {
        // An attachment being set up and a streamed sign-in's hand-over
        // held beside it: either letting go first leaves the record.
        let mut record = RecordHolders::default();
        record.claim();
        record.claim();
        assert!(!record.release());
        assert!(record.held());
        assert!(record.release());
        assert!(!record.held());

        // A holder standing down for a successor never removes it.
        record.claim();
        record.stand_down();
        assert!(!record.held());
        record.claim();
        record.claim();
        record.stand_down();
        assert!(record.release());

        // A guard that fired while another holder stays: the next claim
        // writes a new file, which later claims keep.
        record.claim();
        record.claim();
        assert!(record.keeps_file());
        record.fire();
        assert!(record.held());
        assert!(!record.keeps_file());
        record.rewritten();
        record.claim();
        assert!(record.keeps_file());
    }

    /// A lock guard's record, read when it was armed (R6-02), against what
    /// a later claim or recovery leaves at the path (R5-07): a successor's
    /// record naming the same session is still another file.
    #[test]
    fn a_guard_stands_aside_for_a_newer_attachments_record() {
        let text = AttachmentRecord::new("100017", "6F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0", 501)
            .expect("record")
            .to_text();
        let seen = |stored: StoredRecord, file: Option<(u64, u64)>| RecordSeen { stored, file };
        let armed = seen(StoredRecord::Text(text.clone()), Some((1, 42)));
        assert_eq!(record_standing(&armed, &armed), RecordStanding::Ours);
        assert_eq!(
            record_standing(&armed, &seen(StoredRecord::Absent, None)),
            RecordStanding::Gone
        );
        assert_eq!(
            record_standing(
                &armed,
                &seen(StoredRecord::Text(text.clone()), Some((1, 43)))
            ),
            RecordStanding::Superseded
        );
        // No record when the guard was armed: any record since is a successor's.
        let none = seen(StoredRecord::Absent, None);
        assert_eq!(
            record_standing(
                &none,
                &seen(StoredRecord::Text(text.clone()), Some((1, 42)))
            ),
            RecordStanding::Superseded
        );
        assert_eq!(record_standing(&none, &none), RecordStanding::Gone);

        // A reading that fails, or a file whose identity could not be read,
        // is not a newer attachment's (R6-05); another record still is.
        assert_eq!(
            record_standing(&armed, &seen(StoredRecord::Unreadable, Some((1, 42)))),
            RecordStanding::Inconclusive
        );
        assert_eq!(
            record_standing(&armed, &seen(StoredRecord::Text(text.clone()), None)),
            RecordStanding::Inconclusive
        );
        assert_eq!(
            record_standing(
                &seen(StoredRecord::Unreadable, Some((1, 42))),
                &seen(StoredRecord::Text(text.clone()), Some((1, 42)))
            ),
            RecordStanding::Ours
        );
        assert_eq!(
            record_standing(&armed, &seen(StoredRecord::Text(format!("{text}x")), None)),
            RecordStanding::Superseded
        );
    }

    /// Records what the hand-back did, in order.
    struct FakeHost {
        console: Vec<bool>,
        locks: Vec<bool>,
        elapsed: Duration,
        log: Vec<&'static str>,
        /// How many give-backs it takes to give everything back.
        unresolved: u32,
    }

    impl FakeHost {
        fn new(console: &[bool], locks: &[bool]) -> Self {
            Self {
                console: console.iter().rev().copied().collect(),
                locks: locks.iter().rev().copied().collect(),
                elapsed: Duration::ZERO,
                log: Vec::new(),
                unresolved: 0,
            }
        }
    }

    impl OwnerGoneHost for FakeHost {
        fn console_is_ours(&mut self) -> bool {
            self.console.pop().unwrap_or(true)
        }
        fn keep_private(&mut self) {
            self.log.push("private");
        }
        fn lock(&mut self) -> bool {
            self.log.push("lock");
            self.locks.pop().unwrap_or(false)
        }
        fn give_back(&mut self) {
            self.log.push("give_back");
            self.unresolved = self.unresolved.saturating_sub(1);
        }
        fn all_given_back(&self) -> bool {
            self.unresolved == 0
        }
        fn wait(&mut self, duration: Duration) {
            self.log.push("wait");
            self.elapsed += duration;
        }
        fn elapsed(&self) -> Duration {
            self.elapsed
        }
        fn held(&mut self) {
            self.log.push("held");
        }
    }

    #[test]
    fn an_owner_that_died_has_its_session_locked_before_the_desk_gets_anything_back() {
        let mut host = FakeHost::new(&[true], &[true]);
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Private),
            OwnerGoneOutcome::Locked
        );
        assert_eq!(host.log, ["private", "lock", "give_back"]);

        let mut host = FakeHost::new(&[true], &[true]);
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Live),
            OwnerGoneOutcome::Locked
        );
        assert_eq!(host.log, ["lock"]);
    }

    #[test]
    fn a_refused_lock_is_retried_with_the_desk_private_and_given_back_after_the_grace() {
        let mut host = FakeHost::new(&[], &[false, true]);
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Private),
            OwnerGoneOutcome::Locked
        );
        assert_eq!(
            host.log,
            ["private", "lock", "wait", "private", "lock", "give_back"]
        );

        let mut host = FakeHost::new(&[], &[]);
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Private),
            OwnerGoneOutcome::GaveBackUnlocked
        );
        assert!(host.elapsed >= super::super::UNLOCKED_GRACE);
        assert_eq!(host.log.last(), Some(&"give_back"));
        assert!(
            host.log
                .iter()
                .rposition(|step| *step == "lock")
                .is_some_and(|last_lock| !host.log[..last_lock].contains(&"give_back"))
        );
    }

    /// `privacy.desk = "required"`: an owner's death never gives a desk
    /// back unlocked; it stays private past the grace until the session
    /// locks (R3-09).
    #[test]
    fn a_required_desk_stays_private_past_the_grace_until_the_session_locks() {
        let refusals = usize::try_from(
            super::super::UNLOCKED_GRACE.as_secs()
                / super::super::desk_privacy::LOCK_RETRY.as_secs(),
        )
        .expect("a few asks")
            + 3;
        let mut locks = vec![false; refusals];
        locks.push(true);
        let mut host = FakeHost::new(&[], &locks);
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Required),
            OwnerGoneOutcome::Locked
        );
        assert!(
            host.elapsed >= super::super::UNLOCKED_GRACE + super::super::lock_wait::HELD_LOCK_RETRY
        );
        assert_eq!(
            host.log.iter().filter(|step| **step == "give_back").count(),
            1
        );
        // Reported once, when the hold begins.
        assert_eq!(host.log.iter().filter(|step| **step == "held").count(), 1);
        assert_eq!(host.log.last(), Some(&"give_back"));
    }

    #[test]
    fn a_console_another_account_holds_is_left_alone_after_consecutive_readings() {
        let mut host = FakeHost::new(&[false, false, false], &[]);
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Private),
            OwnerGoneOutcome::NotOurs
        );
        assert_eq!(host.log, ["wait", "wait"]);

        // One failed reading is not a switch of account.
        let mut host = FakeHost::new(&[false, true], &[true]);
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Private),
            OwnerGoneOutcome::Locked
        );
        assert_eq!(host.log, ["wait", "private", "lock", "give_back"]);

        // A desk darkened for this account is given back when another
        // account turns out to hold the console.
        let mut host = FakeHost::new(&[true, false, false, false], &[false]);
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Private),
            OwnerGoneOutcome::NotOurs
        );
        assert_eq!(
            host.log,
            ["private", "lock", "wait", "give_back", "wait", "wait"]
        );
    }

    /// A required desk is not given back on a console reading that is not
    /// this account's until the wait confirms the console left (R4-01).
    #[test]
    fn a_required_desk_stays_private_through_an_inconclusive_console_reading() {
        let mut host = FakeHost::new(&[true, false, true], &[false, true]);
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Required),
            OwnerGoneOutcome::Locked
        );
        assert_eq!(
            host.log,
            [
                "private",
                "lock",
                "wait",
                "wait",
                "private",
                "lock",
                "give_back"
            ]
        );

        let mut host = FakeHost::new(&[true, false, false, false], &[false]);
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Required),
            OwnerGoneOutcome::NotOurs
        );
        assert_eq!(
            host.log,
            ["private", "lock", "wait", "wait", "wait", "give_back"]
        );
    }

    /// A give-back that leaves a display dark is retried, bounded, before
    /// the guard ends (R4-08).
    #[test]
    fn a_give_back_that_leaves_the_desk_dark_is_retried_a_bounded_number_of_times() {
        let mut host = FakeHost::new(&[true], &[true]);
        host.unresolved = 3;
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Private),
            OwnerGoneOutcome::Locked
        );
        assert_eq!(
            host.log,
            [
                "private",
                "lock",
                "give_back",
                "wait",
                "give_back",
                "wait",
                "give_back"
            ]
        );

        let mut host = FakeHost::new(&[true], &[true]);
        host.unresolved = u32::MAX;
        assert_eq!(
            lock_after_owner(&mut host, WaitingDesk::Private),
            OwnerGoneOutcome::Locked
        );
        assert_eq!(
            host.log.iter().filter(|step| **step == "give_back").count(),
            usize::try_from(GIVE_BACK_ATTEMPTS).expect("a few attempts")
        );
    }

    const BOOT: &str = "6D1F4A52-0C2B-4E43-9E0A-5B8A1C3D2E10";

    fn current() -> AttachmentRecord {
        AttachmentRecord::new("100008", BOOT, 501).expect("record")
    }

    #[test]
    fn only_an_exact_release_releases_the_guard() {
        assert_eq!(guard_end(GUARD_RELEASE), GuardEnd::Released);
        assert_eq!(guard_end(b""), GuardEnd::OwnerGone);
        assert_eq!(
            guard_end(&GUARD_RELEASE[..GUARD_RELEASE.len() - 1]),
            GuardEnd::OwnerGone
        );
        let mut trailing = GUARD_RELEASE.to_vec();
        trailing.push(b'x');
        assert_eq!(trailing.len(), GUARD_READ_LIMIT);
        assert_eq!(guard_end(&trailing), GuardEnd::OwnerGone);
        assert_eq!(guard_end(GUARD_ARMED), GuardEnd::OwnerGone);
        assert_eq!(GuardEnd::Released.departure(), None);
        let departure = GuardEnd::OwnerGone.departure().expect("departure");
        assert_eq!(departure, Departure::AgentFailed);
        assert!(departure.locks_session());
    }

    #[test]
    fn a_record_round_trips_and_is_parsed_strictly() {
        let record = current();
        assert_eq!(AttachmentRecord::parse(&record.to_text()), Some(record));
        for bad in [
            "",
            "arcen-attachment 1\nlogin_session 100008\nboot 6D1F4A52-0C2B-4E43-9E0A-5B8A1C3D2E10\nuid 501",
            "arcen-attachment 2\nlogin_session 100008\nboot 6D1F4A52-0C2B-4E43-9E0A-5B8A1C3D2E10\nuid 501\n",
            "arcen-attachment 1\nboot 6D1F4A52-0C2B-4E43-9E0A-5B8A1C3D2E10\nlogin_session 100008\nuid 501\n",
            "arcen-attachment 1\nlogin_session 100008\nboot 6D1F4A52-0C2B-4E43-9E0A-5B8A1C3D2E10\nuid 501\nextra\n",
            "arcen-attachment 1\nlogin_session 1 2\nboot 6D1F4A52-0C2B-4E43-9E0A-5B8A1C3D2E10\nuid 501\n",
            "arcen-attachment 1\nlogin_session 100008\nboot a/b\nuid 501\n",
            "arcen-attachment 1\nlogin_session 100008\nboot 6D1F4A52-0C2B-4E43-9E0A-5B8A1C3D2E10\nuid 4294967296\n",
        ] {
            assert_eq!(AttachmentRecord::parse(bad), None, "{bad:?}");
        }
        assert!(AttachmentRecord::new("", BOOT, 1).is_none());
        assert!(AttachmentRecord::new("1", "", 1).is_none());
        assert!(AttachmentRecord::new(&"a".repeat(65), BOOT, 1).is_none());
        assert!(AttachmentRecord::new("1", "boot id", 1).is_none());
        assert!(AttachmentRecord::new("c2:logon-0x1f.a_b", BOOT, 1).is_some());
    }

    /// A record a later Pier wrote with more fields still names its
    /// session: an earlier Pier never takes it for unreadable, which would
    /// lock whatever session it starts in (#890 review).
    #[test]
    fn a_record_with_later_fields_still_names_its_session() {
        let text = current().to_text();
        for later in ["desk required\n", "desk required\nnext_field 2\n"] {
            let extended = format!("{text}{later}");
            assert_eq!(
                AttachmentRecord::parse(&extended),
                Some(current()),
                "{later:?}"
            );
            assert_eq!(
                startup_recovery(Some(&extended), &current()),
                StartupRecovery::LockFirst
            );
            let elsewhere = AttachmentRecord::new("100009", BOOT, 501).expect("record");
            assert_eq!(
                startup_recovery(Some(&extended), &elsewhere),
                StartupRecovery::LeaveAlone
            );
        }
        for bad in ["extra\n", "Desk required\n", "desk \n", " required\n"] {
            assert_eq!(
                AttachmentRecord::parse(&format!("{text}{bad}")),
                None,
                "{bad:?}"
            );
        }
    }

    /// Whether the desk was required lives in a sidecar beside the record,
    /// which stays in the format every earlier Pier reads; a missing
    /// sidecar leaves the desk to the configuration, and the sidecar goes
    /// with the record (R4-02).
    #[test]
    fn a_desk_sidecar_says_whether_the_desk_was_required_and_goes_with_the_record() {
        let directory = scratch("sidecar");
        let path = directory.join("deck-attachment");
        let sidecar = desk_sidecar_path(&path);
        assert_eq!(sidecar, directory.join("deck-attachment.desk"));
        let current = current();
        assert!(current.to_text().ends_with("\nuid 501\n"));

        std::fs::write(&path, current.to_text()).expect("record written");
        assert!(!recorded_required_desk(&path));
        let done = recover_record(&path, Some(&current), |required| {
            assert!(!required, "no sidecar: the configured desk decides");
            OwnerGoneOutcome::Locked
        });
        assert!(done.removed);

        std::fs::write(&path, current.to_text()).expect("record written");
        std::fs::write(&sidecar, "something else\n").expect("sidecar written");
        assert!(!recorded_required_desk(&path));
        std::fs::write(&sidecar, DESK_REQUIRED).expect("sidecar written");
        assert!(recorded_required_desk(&path));
        let done = recover_record(&path, Some(&current), |required| {
            assert!(required, "the sidecar says the desk was required");
            OwnerGoneOutcome::GaveBackUnlocked
        });
        assert!(!done.removed);
        assert!(sidecar.exists(), "a record kept keeps its sidecar");
        let done = recover_record(&path, Some(&current), |_| OwnerGoneOutcome::Locked);
        assert!(done.removed);
        assert!(!path.exists());
        assert!(!sidecar.exists(), "the sidecar goes with the record");
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[test]
    fn a_process_starting_in_the_recorded_session_locks_first() {
        let record = current();
        assert_eq!(startup_recovery(None, &record), StartupRecovery::Nothing);
        assert_eq!(
            startup_recovery(Some(&record.to_text()), &record),
            StartupRecovery::LockFirst
        );
        assert_eq!(
            StartupRecovery::LockFirst.departure(),
            Some(Departure::AgentFailed)
        );
        // An unreadable record may be this session's: it locks.
        assert_eq!(
            startup_recovery(Some("garbage"), &record),
            StartupRecovery::LockFirst
        );
    }

    #[test]
    fn only_a_record_that_is_not_there_counts_as_no_record() {
        use std::io::{Error, ErrorKind};
        assert_eq!(
            StoredRecord::from_read(Err(Error::from(ErrorKind::NotFound))),
            StoredRecord::Absent
        );
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidData,
            ErrorKind::IsADirectory,
            ErrorKind::Other,
        ] {
            let stored = StoredRecord::from_read(Err(Error::from(kind)));
            assert_eq!(stored, StoredRecord::Unreadable, "{kind:?}");
            assert_eq!(
                startup_recovery_in(&stored, Some(&current())),
                StartupRecovery::LockFirst
            );
        }
        let elsewhere = AttachmentRecord::new("100009", BOOT, 501).expect("record");
        assert_eq!(
            startup_recovery_in(&StoredRecord::Unreadable, Some(&elsewhere)),
            StartupRecovery::LockFirst
        );
        let text = current().to_text();
        assert_eq!(
            StoredRecord::from_read(Ok(text.clone())),
            StoredRecord::Text(text)
        );
    }

    #[test]
    fn a_process_that_cannot_name_its_session_locks_on_any_record() {
        let record = current();
        assert_eq!(
            startup_recovery_in(&StoredRecord::Absent, None),
            StartupRecovery::Nothing
        );
        for stored in [
            StoredRecord::Text(record.to_text()),
            StoredRecord::Text("garbage".to_owned()),
            StoredRecord::Unreadable,
        ] {
            assert_eq!(
                startup_recovery_in(&stored, None),
                StartupRecovery::LockFirst
            );
        }
        assert_eq!(
            startup_recovery_in(&StoredRecord::Text(record.to_text()), Some(&record)),
            StartupRecovery::LockFirst
        );
    }

    #[test]
    fn a_record_goes_only_once_its_session_is_locked() {
        assert!(StartupRecovery::LockFirst.removes_record(Some(OwnerGoneOutcome::Locked)));
        for left_unlocked in [
            Some(OwnerGoneOutcome::GaveBackUnlocked),
            Some(OwnerGoneOutcome::NotOurs),
            None,
        ] {
            assert!(!StartupRecovery::LockFirst.removes_record(left_unlocked));
        }
        assert!(StartupRecovery::Stale.removes_record(None));
        assert!(!StartupRecovery::LeaveAlone.removes_record(None));
        assert!(!StartupRecovery::Nothing.removes_record(None));
        assert!(OwnerGoneOutcome::Locked.clears_record());
        assert!(!OwnerGoneOutcome::GaveBackUnlocked.clears_record());
    }

    #[test]
    fn a_record_of_another_boot_or_account_is_stale() {
        let record = current();
        for other in [
            AttachmentRecord::new(
                &record.login_session,
                "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0",
                501,
            ),
            AttachmentRecord::new("100009", "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0", 501),
            AttachmentRecord::new(&record.login_session, &record.boot, 502),
        ] {
            let other = other.expect("record");
            assert_eq!(
                startup_recovery(Some(&other.to_text()), &record),
                StartupRecovery::Stale
            );
        }
        assert_eq!(StartupRecovery::Stale.departure(), None);
    }

    #[test]
    fn a_record_of_another_session_of_this_boot_and_account_is_left_alone() {
        // A process outside the recorded session (over SSH, say) neither
        // locks that session nor removes its record.
        let record = current();
        let outside = AttachmentRecord::new("100009", &record.boot, 501).expect("record");
        let recovery = startup_recovery(Some(&record.to_text()), &outside);
        assert_eq!(recovery, StartupRecovery::LeaveAlone);
        assert_eq!(recovery.departure(), None);
        assert!(!recovery.removes_record(None));
    }

    /// A directory beside the test binary, emptied first; removed by the
    /// caller.
    fn scratch(name: &str) -> std::path::PathBuf {
        let binary = std::env::current_exe().expect("test binary");
        let directory = binary
            .parent()
            .expect("binary directory")
            .join(format!("arcen-owner-death-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("scratch created");
        directory
    }

    /// [`recover_record`] with a lock that ends as `outcome`.
    fn recover_with(
        path: &std::path::Path,
        current: &AttachmentRecord,
        outcome: OwnerGoneOutcome,
    ) -> RecordRecovery {
        recover_record(path, Some(current), |_| outcome)
    }

    #[test]
    fn a_record_that_cannot_be_read_locks_and_is_not_taken_for_absent() {
        let directory = scratch("unreadable");
        let current = current();
        // A directory opens, and reading it fails.
        let folder = directory.join("folder");
        std::fs::create_dir(&folder).expect("folder");
        // Not UTF-8.
        let binary = directory.join("binary");
        std::fs::write(&binary, [0xff, 0xfe, 0x00]).expect("binary");
        for path in [&folder, &binary] {
            assert_eq!(StoredRecord::read(path), StoredRecord::Unreadable);
            assert_eq!(
                recover_with(path, &current, OwnerGoneOutcome::GaveBackUnlocked),
                RecordRecovery {
                    recovery: StartupRecovery::LockFirst,
                    locked: Some(OwnerGoneOutcome::GaveBackUnlocked),
                    removed: false,
                },
                "{}",
                path.display()
            );
        }
        let absent = directory.join("absent");
        assert_eq!(StoredRecord::read(&absent), StoredRecord::Absent);
        assert_eq!(
            recover_record(&absent, Some(&current), |_| panic!("nothing to lock")),
            RecordRecovery {
                recovery: StartupRecovery::Nothing,
                locked: None,
                removed: false,
            }
        );
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[test]
    fn a_record_stays_until_its_session_is_locked() {
        let directory = scratch("unlocked");
        let path = directory.join("deck-attachment");
        let current = current();
        std::fs::write(&path, current.to_text()).expect("record written");
        for unlocked in [
            OwnerGoneOutcome::GaveBackUnlocked,
            OwnerGoneOutcome::NotOurs,
        ] {
            let done = recover_with(&path, &current, unlocked);
            assert_eq!(done.recovery, StartupRecovery::LockFirst);
            assert_eq!(done.locked, Some(unlocked));
            assert!(!done.removed);
            assert_eq!(
                StoredRecord::read(&path),
                StoredRecord::Text(current.to_text()),
                "{unlocked:?}"
            );
        }
        let done = recover_with(&path, &current, OwnerGoneOutcome::Locked);
        assert!(done.removed);
        assert_eq!(StoredRecord::read(&path), StoredRecord::Absent);
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[test]
    fn only_a_new_boot_or_account_removes_another_sessions_record() {
        let directory = scratch("stale");
        let path = directory.join("deck-attachment");
        let recorded = current();
        std::fs::write(&path, recorded.to_text()).expect("record written");
        // A process outside the recorded session, such as one started over
        // SSH, or the account's next login session in this boot.
        let outside = AttachmentRecord::new("100250", BOOT, 501).expect("record");
        assert_eq!(
            recover_record(&path, Some(&outside), |_| panic!("not its session to lock")),
            RecordRecovery {
                recovery: StartupRecovery::LeaveAlone,
                locked: None,
                removed: false,
            }
        );
        assert_eq!(
            StoredRecord::read(&path),
            StoredRecord::Text(recorded.to_text())
        );
        let next_boot =
            AttachmentRecord::new("100008", "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0", 501)
                .expect("record");
        assert_eq!(
            recover_record(&path, Some(&next_boot), |_| panic!(
                "stale records lock nothing"
            )),
            RecordRecovery {
                recovery: StartupRecovery::Stale,
                locked: None,
                removed: true,
            }
        );
        assert_eq!(StoredRecord::read(&path), StoredRecord::Absent);
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    const SID: &str = "S-1-5-21-1004336348-1177238915-682003330-1001";

    fn windows_session(login_session: &str, boot: &str, sid: &str) -> AttachmentRecord {
        AttachmentRecord::for_account(login_session, boot, RecordAccount::sid(sid).expect("sid"))
            .expect("record")
    }

    #[test]
    fn a_windows_record_names_the_account_by_sid_and_parses_strictly() {
        let record = windows_session("wts2-logon-00000000000a1b2c", BOOT, SID);
        let text = record.to_text();
        assert!(text.ends_with(&format!("\nsid {SID}\n")), "{text}");
        assert_eq!(AttachmentRecord::parse(&text), Some(record.clone()));
        // A POSIX record still reads as before.
        assert_eq!(
            AttachmentRecord::parse(
                "arcen-attachment 1\nlogin_session 100008\nboot 6D1F4A52-0C2B-4E43-9E0A-5B8A1C3D2E10\nuid 501\n"
            ),
            Some(current())
        );
        for bad in [
            "S-1",
            "S-",
            "s-1-5-18",
            "S-1-5-x",
            "S-1--5",
            "S-1-5-21-12345678901",
            "1-5-21",
            "S-1-5 18",
        ] {
            assert_eq!(RecordAccount::sid(bad), None, "{bad:?}");
            let text = record.to_text().replace(SID, bad);
            assert_eq!(AttachmentRecord::parse(&text), None, "{bad:?}");
        }
        let longest = format!("S-1{}", "-4294967295".repeat(17));
        assert!(longest.len() > MAX_SID);
        assert_eq!(RecordAccount::sid(&longest), None);
        assert!(RecordAccount::sid("S-1-5-18").is_some());
        assert!(
            AttachmentRecord::for_account("1", BOOT, RecordAccount::Sid("bogus".to_owned()))
                .is_none()
        );
    }

    #[test]
    fn a_service_locks_only_the_live_session_a_record_names_exactly() {
        let record = windows_session("wts2-logon-00000000000a1b2c", BOOT, SID);
        let text = record.to_text();
        let another_user =
            windows_session("wts3-logon-00000000000b0001", BOOT, "S-1-5-21-1-2-3-1002");
        assert_eq!(
            service_startup_recovery(None, std::slice::from_ref(&record)),
            ServiceStartupRecovery::Nothing
        );
        let recovery =
            service_startup_recovery(Some(&text), &[another_user.clone(), record.clone()]);
        assert_eq!(recovery, ServiceStartupRecovery::LockFirst(record.clone()));
        assert_eq!(recovery.departure(), Some(Departure::AgentFailed));
        assert!(recovery.departure().is_some_and(Departure::locks_session));

        // The session ended, or its id came back for another logon of the
        // same account, another account, or another boot: nobody is locked.
        for alive in [
            vec![],
            vec![another_user.clone()],
            vec![windows_session("wts2-logon-00000000000a1b2d", BOOT, SID)],
            vec![windows_session(
                "wts2-logon-00000000000a1b2c",
                BOOT,
                "S-1-5-21-1004336348-1177238915-682003330-1002",
            )],
            vec![windows_session(
                "wts2-logon-00000000000a1b2c",
                "0F1E2D3C4B5A69788796A5B4C3D2E1F0",
                SID,
            )],
        ] {
            let recovery = service_startup_recovery(Some(&text), &alive);
            assert_eq!(recovery, ServiceStartupRecovery::Stale, "{alive:?}");
            assert_eq!(recovery.departure(), None);
        }

        // A record that cannot be read names nobody: locking whoever holds
        // the console could lock an account it never named.
        for unreadable in ["", "garbage", &text[..text.len() - 1]] {
            let recovery =
                service_startup_recovery(Some(unreadable), &[record.clone(), another_user.clone()]);
            assert_eq!(
                recovery,
                ServiceStartupRecovery::Unreadable,
                "{unreadable:?}"
            );
            assert_eq!(recovery.departure(), None);
        }
    }
}
