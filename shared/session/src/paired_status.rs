// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A Pier's ready / in-use status for the peers it paired with (ADR 0033).
//!
//! A peer that signed in once may hold a **status token**. With it the peer
//! asks the Pier whether it is free, before any sign-in, and is told `ready`
//! or `in_use` and nothing else. This module is every rule about the token:
//! how it is made, that the Pier keeps only its hash, its expiry, the cap,
//! revocation, and the answer that is the same for every token that is not
//! valid. A Pier adds only the directory that holds the file and the wiring.
//!
//! The Pier's whole state is one small JSON file bound to the identity of the
//! Pier's TLS certificate: a rotated certificate reads as an empty book, so
//! rotating revokes every token. It is read on every use, so an administrator's
//! revocation (a separate process) takes effect at the next question, with no
//! restart.

use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use arcen_protocol::paired_status::{
    IssuedStatusToken, PierStatus, STATUS_TOKEN_BYTES, SignInPurpose, StatusMsg, StatusQueryMsg,
    is_status_token_shape,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

mod broker_pairing;
pub use broker_pairing::{
    BrokerListing, BrokerPairingChallenge, MAX_PENDING_BROKERS, PENDING_BROKER_LIFETIME,
    PairedBrokerRef, PairedBrokerSummary, PendingBrokerSummary, ViaBrokerNote, ViaBrokerOutcome,
};

use crate::session_admission::PierUse;

/// How long a token is valid from the sign-in that issued it: 90 days.
pub const STATUS_TOKEN_LIFETIME: Duration = Duration::from_secs(90 * 24 * 60 * 60);

/// Tokens one Pier keeps. A Pier at the cap refuses to issue another until
/// the administrator revokes one (or one expires); it never evicts a peer.
pub const MAX_PAIRED_PEERS: usize = 64;

/// The least time a Pier spends on a status question, valid or not, before it
/// answers or closes, so the two cannot be told apart by timing.
pub const ANSWER_FLOOR: Duration = Duration::from_millis(250);

/// The most bytes of the file a Pier reads. A larger one is not its own.
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// The file's name, kept beside the Pier's certificate material.
pub const FILE_NAME: &str = "paired-peers.json";

const FILE_VERSION: u32 = 1;
const HASH_DOMAIN: &[u8] = b"arcen-status-token-v1:";
const ID_CHARS: usize = 12;

/// Why a token was not issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueRefusal {
    /// The Pier already keeps [`MAX_PAIRED_PEERS`] unexpired tokens.
    Full,
    /// The system could not give random bytes.
    NoEntropy,
    /// The file could not be read or written.
    Store,
}

impl IssueRefusal {
    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::NoEntropy => "no_entropy",
            Self::Store => "store",
        }
    }
}

/// What a sign-in does once its credentials are accepted
/// ([`PairingPlan::of`]): the one place that says a pairing-only sign-in
/// never claims the session slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingPlan {
    /// Claim the session slot and start a session.
    pub claims_slot: bool,
    /// Issue a status token with the answer.
    pub issues_token: bool,
}

impl PairingPlan {
    /// The plan for a sign-in of `purpose` that did (`token_requested`) or
    /// did not ask for a token. A pairing-only sign-in always issues one and
    /// never claims the slot, opens a desktop or displaces anyone.
    #[must_use]
    pub const fn of(purpose: SignInPurpose, token_requested: bool) -> Self {
        Self {
            claims_slot: purpose.claims_slot(),
            issues_token: token_requested || matches!(purpose, SignInPurpose::Pair),
        }
    }
}

/// One paired peer as an administrator sees it. The token is never here, and
/// nothing says who the peer is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedPeerSummary {
    /// A short label of the stored hash, to name the peer to `revoke`.
    pub id: String,
    /// Epoch seconds of issue.
    pub issued_at: u64,
    /// Epoch seconds the token stops being valid.
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PairedPeer {
    id: String,
    token_sha256: String,
    issued_at: u64,
    expires_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct PairedFile {
    version: u32,
    /// The identity of the certificate the tokens were issued under.
    host_identity: String,
    peers: Vec<PairedPeer>,
    /// The one broker this Pier is paired with (ADR 0036).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    broker: Option<broker_pairing::PairedBroker>,
    /// Brokers a Deck named and none has proved yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<broker_pairing::PendingBroker>,
}

fn hash_token(token: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(HASH_DOMAIN);
    hasher.update(token.as_bytes());
    hasher.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The tokens a Pier keeps, as hashes.
#[derive(Debug, Default)]
struct PairedPeers {
    peers: Vec<PairedPeer>,
    broker: Option<broker_pairing::PairedBroker>,
    pending: Vec<broker_pairing::PendingBroker>,
}

impl PairedPeers {
    /// Reads the file's text for the certificate `identity`. Text that is not
    /// this Pier's file, was issued under another certificate, or cannot be
    /// read is an empty book: every token it held is revoked.
    fn read(text: Option<&str>, identity: &str) -> Self {
        let Some(text) = text else {
            return Self::default();
        };
        match serde_json::from_str::<PairedFile>(text) {
            Ok(file) if file.version == FILE_VERSION && file.host_identity == identity => Self {
                peers: file.peers,
                broker: file.broker,
                pending: file.pending,
            },
            _ => Self::default(),
        }
    }

    fn to_text(&self, identity: &str) -> String {
        let file = PairedFile {
            version: FILE_VERSION,
            host_identity: identity.to_owned(),
            peers: self.peers.clone(),
            broker: self.broker.clone(),
            pending: self.pending.clone(),
        };
        serde_json::to_string_pretty(&file).unwrap_or_default()
    }

    fn purge_expired(&mut self, now: u64) {
        self.peers.retain(|peer| peer.expires_at > now);
        self.settle_broker(now);
    }

    /// Whether `token` is held and unexpired. Looks at every stored hash, the
    /// same way for a token of any shape, so the time says nothing.
    fn holds(&self, token: &str, now: u64) -> bool {
        let candidate = hash_token(token);
        let mut found = 0u8;
        for peer in &self.peers {
            let stored = decode_hash(&peer.token_sha256);
            let same = stored.ct_eq(&candidate);
            let live = u8::from(peer.expires_at > now);
            found |= same.unwrap_u8() & live;
        }
        found == 1
    }

    fn issue(
        &mut self,
        now: u64,
        entropy: [u8; STATUS_TOKEN_BYTES],
    ) -> Result<Zeroizing<String>, IssueRefusal> {
        self.purge_expired(now);
        if self.peers.len() >= MAX_PAIRED_PEERS {
            return Err(IssueRefusal::Full);
        }
        let token = Zeroizing::new(hex(&entropy));
        let hash = hash_token(&token);
        self.peers.push(PairedPeer {
            id: hex(&hash)[..ID_CHARS].to_owned(),
            token_sha256: hex(&hash),
            issued_at: now,
            expires_at: now.saturating_add(STATUS_TOKEN_LIFETIME.as_secs()),
        });
        Ok(token)
    }
}

fn decode_hash(text: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (slot, pair) in out.iter_mut().zip(text.as_bytes().chunks(2)) {
        let digit = |byte: u8| char::from(byte).to_digit(16).unwrap_or(0);
        if let [high, low] = pair {
            *slot = u8::try_from(digit(*high) * 16 + digit(*low)).unwrap_or(0);
        }
    }
    out
}

/// Where a Pier keeps the file.
pub trait PairedPeerStore {
    /// The file's text, or `None` when there is none.
    ///
    /// # Errors
    ///
    /// The file exists and cannot be read.
    fn read(&self) -> io::Result<Option<String>>;

    /// Replaces the file's text, whole or not at all.
    ///
    /// # Errors
    ///
    /// The file cannot be written.
    fn write(&self, text: &str) -> io::Result<()>;

    /// Holds every other writer off, in this process and in any other (the
    /// administrator command is one), until the returned guard is dropped.
    /// A change is read, made and written under it, so none is lost. A store
    /// only one writer can reach needs no lock.
    ///
    /// # Errors
    ///
    /// The lock cannot be taken.
    fn lock(&self) -> io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
}

/// The file store every Pier uses: a path, replaced by writing a sibling and
/// renaming it over the file.
#[derive(Debug, Clone)]
pub struct FileStore {
    path: PathBuf,
}

impl FileStore {
    /// A store at `path`, in a directory only the administrator may write.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl PairedPeerStore for FileStore {
    fn read(&self) -> io::Result<Option<String>> {
        use io::Read;
        let file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut text = String::new();
        file.take(MAX_FILE_BYTES + 1).read_to_string(&mut text)?;
        if text.len() as u64 > MAX_FILE_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
        }
        Ok(Some(text))
    }

    fn lock(&self) -> io::Result<Box<dyn std::any::Any>> {
        let mut path = self.path.clone().into_os_string();
        path.push(".lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        // `File::lock` is stable since 1.89; every build uses the toolchain
        // pinned in rust-toolchain.toml (1.96.1), not the declared minimum.
        #[allow(clippy::incompatible_msrv)]
        file.lock()?;
        // Closing the file releases the lock.
        Ok(Box::new(file))
    }

    fn write(&self, text: &str) -> io::Result<()> {
        static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut temporary = self.path.clone().into_os_string();
        temporary.push(format!(
            ".{}.{}.new",
            std::process::id(),
            WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let temporary = PathBuf::from(temporary);
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, &self.path).inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
    }
}

/// A Pier's answer to a status question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusAnswer {
    /// The reply to send, or `None`: close without a word.
    pub reply: Option<StatusMsg>,
}

impl StatusAnswer {
    /// The reply as the text a Pier sends.
    #[must_use]
    pub fn reply_text(&self) -> Option<String> {
        self.reply
            .as_ref()
            .and_then(|reply| serde_json::to_string(reply).ok())
    }

    /// How much longer a Pier waits before it answers or closes, `elapsed`
    /// after it read the question ([`ANSWER_FLOOR`]).
    #[must_use]
    pub fn remaining_hold(elapsed: Duration) -> Duration {
        ANSWER_FLOOR.saturating_sub(elapsed)
    }
}

/// Seconds since the epoch: the clock every Pier gives the book.
#[must_use]
pub fn epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The tokens a Pier keeps, in its store, for the certificate `identity`.
#[derive(Debug)]
pub struct PairedPeerBook<S> {
    store: S,
    identity: String,
    one_at_a_time: Mutex<()>,
}

impl PairedPeerBook<FileStore> {
    /// The book kept in `directory` ([`FILE_NAME`], beside the certificate)
    /// for the key whose identity is `identity`.
    #[must_use]
    pub fn in_directory(directory: &std::path::Path, identity: &str) -> Self {
        Self::new(FileStore::new(directory.join(FILE_NAME)), identity)
    }
}

impl<S: PairedPeerStore> PairedPeerBook<S> {
    /// A book over `store` for the Pier whose certificate is `identity` (its
    /// public key pin: any text that changes when the certificate does).
    #[must_use]
    pub fn new(store: S, identity: impl Into<String>) -> Self {
        Self {
            store,
            identity: identity.into(),
            one_at_a_time: Mutex::new(()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.one_at_a_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The in-process and the cross-process lock of a change.
    fn lock_writing(&self) -> io::Result<(std::sync::MutexGuard<'_, ()>, Box<dyn std::any::Any>)> {
        let process = self.lock();
        let file = self.store.lock()?;
        Ok((process, file))
    }

    fn load(&self) -> io::Result<PairedPeers> {
        Ok(PairedPeers::read(
            self.store.read()?.as_deref(),
            &self.identity,
        ))
    }

    /// Issues a token for a peer whose credentials were accepted.
    ///
    /// # Errors
    ///
    /// [`IssueRefusal`]: the cap, no entropy, or the store.
    pub fn issue(&self, now: u64) -> Result<IssuedStatusToken, IssueRefusal> {
        let mut entropy = [0u8; STATUS_TOKEN_BYTES];
        getrandom::getrandom(&mut entropy).map_err(|_| IssueRefusal::NoEntropy)?;
        let issued = self.issue_with(now, entropy);
        entropy.zeroize();
        issued
    }

    fn issue_with(
        &self,
        now: u64,
        entropy: [u8; STATUS_TOKEN_BYTES],
    ) -> Result<IssuedStatusToken, IssueRefusal> {
        let _guard = self.lock_writing().map_err(|_| IssueRefusal::Store)?;
        let mut peers = self.load().map_err(|_| IssueRefusal::Store)?;
        let token = peers.issue(now, entropy)?;
        self.store
            .write(&peers.to_text(&self.identity))
            .map_err(|_| IssueRefusal::Store)?;
        Ok(IssuedStatusToken {
            token,
            valid_secs: STATUS_TOKEN_LIFETIME.as_secs(),
        })
    }

    /// Answers the text a peer sent in place of its sign-in, read as a status
    /// question. `in_use` is read for every question (a valid token or not),
    /// so the work is the same; only a valid, unexpired token gets the reply.
    /// Everything else (a token never issued, expired, revoked, of the wrong
    /// shape, a store that cannot be read) is the same answer: none.
    pub fn answer(&self, text: &str, now: u64, in_use: impl FnOnce() -> PierUse) -> StatusAnswer {
        let state = match in_use() {
            PierUse::Free => PierStatus::Ready,
            PierUse::InUse => PierStatus::InUse,
        };
        let valid = StatusQueryMsg::read(text).is_some_and(|query| {
            let _guard = self.lock();
            let shaped = is_status_token_shape(&query.token);
            let held = self
                .load()
                .is_ok_and(|peers| peers.holds(&query.token, now));
            shaped & held
        });
        StatusAnswer {
            reply: valid.then(|| StatusMsg::new(state)),
        }
    }

    /// The unexpired paired peers, oldest first.
    ///
    /// # Errors
    ///
    /// The store cannot be read.
    pub fn list(&self, now: u64) -> io::Result<Vec<PairedPeerSummary>> {
        let _guard = self.lock();
        let mut peers = self.load()?;
        peers.purge_expired(now);
        Ok(peers
            .peers
            .iter()
            .map(|peer| PairedPeerSummary {
                id: peer.id.clone(),
                issued_at: peer.issued_at,
                expires_at: peer.expires_at,
            })
            .collect())
    }

    /// Revokes the peer named `id` ([`PairedPeerSummary::id`]); whether there
    /// was one.
    ///
    /// # Errors
    ///
    /// The store cannot be read or written.
    pub fn revoke(&self, id: &str) -> io::Result<bool> {
        let _guard = self.lock_writing()?;
        let mut peers = self.load()?;
        let before = peers.peers.len();
        peers.peers.retain(|peer| peer.id != id);
        let removed = peers.peers.len() != before;
        peers.settle_broker(epoch_secs());
        if removed {
            self.store.write(&peers.to_text(&self.identity))?;
        }
        Ok(removed)
    }

    /// Revokes every paired peer; how many there were.
    ///
    /// # Errors
    ///
    /// The store cannot be read or written.
    pub fn revoke_all(&self) -> io::Result<usize> {
        let _guard = self.lock_writing()?;
        let peers = self.load()?;
        let count = peers.peers.len();
        self.store
            .write(&PairedPeers::default().to_text(&self.identity))?;
        Ok(count)
    }
}

/// The words of the administrator command every Pier has
/// (`paired-peers list | revoke <id> | revoke-all`): one parser and one
/// output for every Pier, which only supplies the book and the time.
///
/// # Errors
///
/// A message for the administrator: the usage, or why the file could not be
/// read or written.
pub fn run_admin<S: PairedPeerStore>(
    book: &PairedPeerBook<S>,
    args: &[String],
    now: u64,
) -> Result<String, String> {
    const USAGE: &str = "usage: paired-peers list | revoke <id> | revoke-all";
    let failed = |error: io::Error| format!("paired peers: {error}");
    match args {
        [command] if command == "list" => {
            let peers = book.list(now).map_err(failed)?;
            let brokers = book.list_brokers(now).map_err(failed)?;
            if peers.is_empty() && brokers.paired.is_none() && brokers.pending.is_empty() {
                return Ok("no paired peers".to_owned());
            }
            let mut lines: Vec<String> = peers
                .iter()
                .map(|peer| {
                    format!(
                        "{}  issued {}  expires {} (epoch seconds)",
                        peer.id, peer.issued_at, peer.expires_at
                    )
                })
                .collect();
            lines.extend(brokers.lines());
            Ok(lines.join("\n"))
        }
        [command, id] if command == "revoke" => {
            let broker_token = book
                .list_brokers(now)
                .map_err(failed)?
                .paired
                .map(|broker| broker.token_id);
            if book.revoke(id).map_err(failed)? {
                if broker_token.as_deref() == Some(id.as_str()) {
                    return Ok(format!(
                        "revoked {id}; the paired broker stays reserved until revoke-all"
                    ));
                }
                Ok(format!("revoked {id}"))
            } else {
                Err(format!("no paired peer {id}"))
            }
        }
        [command] if command == "revoke-all" => {
            let count = book.revoke_all().map_err(failed)?;
            Ok(format!("revoked {count} paired peer(s)"))
        }
        _ => Err(USAGE.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_admission::SessionAdmissionRuntime;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Memory(RefCell<Option<String>>);

    impl PairedPeerStore for Memory {
        fn read(&self) -> io::Result<Option<String>> {
            Ok(self.0.borrow().clone())
        }
        fn write(&self, text: &str) -> io::Result<()> {
            *self.0.borrow_mut() = Some(text.to_owned());
            Ok(())
        }
    }

    const NOW: u64 = 1_000_000;

    /// A scratch directory of its own in the system's temporary directory,
    /// removed when dropped, so a failing test leaves nothing behind.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("arcen-paired-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn book() -> PairedPeerBook<Memory> {
        PairedPeerBook::new(Memory::default(), "pin-a")
    }

    fn query(token: &str) -> String {
        serde_json::to_string(&StatusQueryMsg::new(token)).unwrap()
    }

    fn entropy(byte: u8) -> [u8; STATUS_TOKEN_BYTES] {
        [byte; STATUS_TOKEN_BYTES]
    }

    #[test]
    fn a_token_is_stored_only_as_a_hash_and_answers_ready_then_in_use_then_ready() {
        let book = book();
        let issued = book.issue(NOW).unwrap();
        assert!(is_status_token_shape(&issued.token));
        assert_eq!(issued.valid_secs, STATUS_TOKEN_LIFETIME.as_secs());
        let stored = book.store.read().unwrap().unwrap();
        assert!(
            !stored.contains(issued.token.as_str()),
            "the token is never kept"
        );

        let runtime = SessionAdmissionRuntime::new();
        let ask = |runtime: &SessionAdmissionRuntime| {
            book.answer(&query(&issued.token), NOW + 1, || runtime.observe_use())
                .reply
                .map(|reply| reply.state)
        };
        assert_eq!(ask(&runtime), Some(PierStatus::Ready));
        let lease = runtime.admit_new().unwrap();
        runtime.record_holder(&lease, "uid:501", Some(1)).unwrap();
        assert_eq!(ask(&runtime), Some(PierStatus::InUse));
        runtime.complete(&lease).unwrap();
        assert_eq!(ask(&runtime), Some(PierStatus::Ready));
    }

    #[test]
    fn every_token_that_is_not_valid_gets_the_same_no_answer() {
        let book = book();
        let good = book.issue_with(NOW, entropy(0xab)).unwrap();
        let revoked = book.issue_with(NOW, entropy(2)).unwrap();
        let id = book.list(NOW).unwrap()[1].id.clone();
        assert!(book.revoke(&id).unwrap());
        let expired_at = NOW + STATUS_TOKEN_LIFETIME.as_secs();

        let none = |text: &str, now: u64| book.answer(text, now, || PierUse::Free).reply;
        assert!(none(&query(&good.token), NOW).is_some());
        // Revoked, expired, never issued, wrongly shaped, not a query.
        assert!(none(&query(&revoked.token), NOW).is_none());
        assert!(none(&query(&good.token), expired_at).is_none());
        assert!(none(&query(&hex(&entropy(9))), NOW).is_none());
        assert!(none(&query("short"), NOW).is_none());
        assert!(none(&query(&good.token.to_uppercase()), NOW).is_none());
        assert!(none(r#"{"type":"status_query"}"#, NOW).is_none());
        assert!(none("not json", NOW).is_none());
        // Whatever the reason, the answer is one value.
        assert_eq!(
            book.answer(&query("x"), NOW, || PierUse::InUse),
            book.answer("{}", NOW, || PierUse::Free)
        );
    }

    #[test]
    fn the_question_does_the_same_work_whether_the_token_is_valid_or_not() {
        let book = book();
        let good = book.issue(NOW).unwrap();
        for token in [good.token.as_str(), "nope"] {
            let mut reads = 0;
            let _ = book.answer(&query(token), NOW, || {
                reads += 1;
                PierUse::Free
            });
            assert_eq!(reads, 1);
        }
        assert_eq!(StatusAnswer::remaining_hold(Duration::ZERO), ANSWER_FLOOR);
        assert_eq!(
            StatusAnswer::remaining_hold(ANSWER_FLOOR * 2),
            Duration::ZERO
        );
    }

    #[test]
    fn the_answer_never_carries_who_is_signed_in() {
        let book = book();
        let token = book.issue(NOW).unwrap().token;
        let runtime = SessionAdmissionRuntime::new();
        let lease = runtime.admit_new().unwrap();
        runtime
            .record_holder(&lease, "alice@corp.example", Some(1))
            .unwrap();
        let answer = book.answer(&query(&token), NOW, || runtime.observe_use());
        let text = answer.reply_text().unwrap();
        assert_eq!(text, r#"{"type":"status","state":"in_use"}"#);
        assert!(!text.contains("alice"));
        let stored = book.store.read().unwrap().unwrap();
        assert!(!stored.contains("alice"));
    }

    #[test]
    fn the_cap_refuses_and_an_expired_token_frees_its_place() {
        let book = book();
        for index in 0..MAX_PAIRED_PEERS {
            let byte = u8::try_from(index).unwrap();
            book.issue_with(NOW, entropy(byte)).unwrap();
        }
        assert_eq!(book.issue_with(NOW, entropy(200)), Err(IssueRefusal::Full));
        assert!(
            book.issue_with(NOW + STATUS_TOKEN_LIFETIME.as_secs(), entropy(200))
                .is_ok()
        );
    }

    #[test]
    fn revoking_one_or_all_ends_the_token_and_a_rotated_certificate_ends_every_token() {
        let book = book();
        let first = book.issue_with(NOW, entropy(1)).unwrap();
        let second = book.issue_with(NOW, entropy(2)).unwrap();
        let live = |book: &PairedPeerBook<Memory>, token: &str| {
            book.answer(&query(token), NOW, || PierUse::Free)
                .reply
                .is_some()
        };
        let id = book.list(NOW).unwrap()[0].id.clone();
        assert!(book.revoke(&id).unwrap());
        assert!(!book.revoke(&id).unwrap());
        assert!(!live(&book, &first.token));
        assert!(live(&book, &second.token));

        // The same file under another certificate holds nothing.
        let rotated =
            PairedPeerBook::new(Memory(RefCell::new(book.store.read().unwrap())), "pin-b");
        assert!(!live(&rotated, &second.token));
        assert!(rotated.list(NOW).unwrap().is_empty());

        assert_eq!(book.revoke_all().unwrap(), 1);
        assert!(!live(&book, &second.token));
    }

    #[test]
    fn a_file_that_is_not_the_piers_is_an_empty_book() {
        let book = book();
        let token = book.issue_with(NOW, entropy(1)).unwrap().token;
        for text in [
            "",
            "{",
            r#"{"version":2,"host_identity":"pin-a","peers":[]}"#,
        ] {
            *book.store.0.borrow_mut() = Some(text.to_owned());
            assert!(
                book.answer(&query(&token), NOW, || PierUse::Free)
                    .reply
                    .is_none()
            );
        }
    }

    #[test]
    fn a_pairing_only_sign_in_never_claims_the_slot_or_displaces_a_user() {
        let plan = PairingPlan::of(SignInPurpose::Pair, false);
        assert!(!plan.claims_slot);
        assert!(plan.issues_token);
        let session = PairingPlan::of(SignInPurpose::Session, false);
        assert!(session.claims_slot && !session.issues_token);
        assert_eq!(
            PairingPlan::of(SignInPurpose::Session, true),
            PairingPlan {
                claims_slot: true,
                issues_token: true
            }
        );

        // With a user signed in, pairing leaves the gate exactly as it was.
        let book = book();
        let runtime = SessionAdmissionRuntime::new();
        let lease = runtime.admit_new().unwrap();
        runtime.record_holder(&lease, "uid:501", Some(1)).unwrap();
        assert!(!plan.claims_slot);
        let issued = book.issue(NOW).unwrap();
        assert_eq!(runtime.observe_use(), PierUse::InUse);
        assert!(
            runtime.complete(&lease).is_ok(),
            "the holder is still the holder"
        );
        assert!(
            book.answer(&query(&issued.token), NOW, || runtime.observe_use())
                .reply
                .is_some()
        );
    }

    #[test]
    fn the_administrator_command_lists_and_revokes_without_showing_a_token() {
        let book = book();
        let args = |words: &[&str]| {
            words
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            run_admin(&book, &args(&["list"]), NOW).unwrap(),
            "no paired peers"
        );
        let token = book.issue(NOW).unwrap().token;
        let listing = run_admin(&book, &args(&["list"]), NOW).unwrap();
        assert!(!listing.contains(token.as_str()));
        let id = listing.split_whitespace().next().unwrap().to_owned();
        assert!(run_admin(&book, &args(&["revoke", "nope"]), NOW).is_err());
        assert_eq!(
            run_admin(&book, &args(&["revoke", &id]), NOW).unwrap(),
            format!("revoked {id}")
        );
        assert_eq!(
            run_admin(&book, &args(&["revoke-all"]), NOW).unwrap(),
            "revoked 0 paired peer(s)"
        );
        assert!(run_admin(&book, &args(&["bogus"]), NOW).is_err());
    }

    #[test]
    fn writers_in_separate_books_never_lose_each_others_changes() {
        let scratch = TempDir::new("race");
        let directory = scratch.0.clone();
        // Each thread has its own book, as each process does.
        let writers: Vec<_> = (0..4u8)
            .map(|writer| {
                let directory = directory.clone();
                std::thread::spawn(move || {
                    let book = PairedPeerBook::in_directory(&directory, "pin-a");
                    for turn in 0..8u8 {
                        let mut entropy = [writer; STATUS_TOKEN_BYTES];
                        entropy[0] = turn;
                        book.issue_with(NOW, entropy).unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let book = PairedPeerBook::in_directory(&directory, "pin-a");
        assert_eq!(book.list(NOW).unwrap().len(), 32, "no update was lost");

        // A revocation made while others issue is not undone by one of them.
        let id = book.list(NOW).unwrap()[0].id.clone();
        let issuers: Vec<_> = (10..14u8)
            .map(|writer| {
                let directory = directory.clone();
                std::thread::spawn(move || {
                    let book = PairedPeerBook::in_directory(&directory, "pin-a");
                    for turn in 0..4u8 {
                        let mut entropy = [writer; STATUS_TOKEN_BYTES];
                        entropy[0] = turn;
                        book.issue_with(NOW, entropy).unwrap();
                    }
                })
            })
            .collect();
        assert!(book.revoke(&id).unwrap());
        for issuer in issuers {
            issuer.join().unwrap();
        }
        let listed = book.list(NOW).unwrap();
        assert!(
            listed.iter().all(|peer| peer.id != id),
            "the revocation held"
        );
        assert_eq!(listed.len(), 32 - 1 + 16);
    }

    #[test]
    fn the_file_store_replaces_its_file_whole() {
        let scratch = TempDir::new("store");
        let directory = scratch.0.clone();
        let store = FileStore::new(directory.join("paired.json"));
        assert_eq!(store.read().unwrap(), None);
        let book = PairedPeerBook::new(store, "pin-a");
        let token = book.issue(NOW).unwrap().token;
        assert!(
            book.answer(&query(&token), NOW, || PierUse::Free)
                .reply
                .is_some()
        );
        assert!(!directory.join("paired.json.new").exists());
    }
}
