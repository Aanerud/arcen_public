// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Backing off repeated failed sign-ins.
//!
//! A Pier authenticates against the machine's own account database, which on
//! a directory-bound machine is the organisation's. Without a limit, anyone
//! who can reach the port can guess passwords as fast as the host answers, and
//! can lock domain accounts out by failing on purpose. The policy here is the
//! same for every host: a few free failures, then an exponentially growing
//! wait, tracked per source address and per account name separately so that
//! neither spreading guesses across accounts nor across addresses escapes it.
//!
//! [`AuthThrottle`] is pure and clock-free: the caller passes the time, so the
//! policy is tested exactly. [`HostAuthThrottle`] is the one adapter every
//! Pier uses around it — the lock, the monotonic clock, the keys for a
//! sign-in, and the bound on credential checks in flight — so the policy and
//! its wiring cannot drift between hosts. A host only classifies its own
//! verifier's outcome into an [`AttemptOutcome`].
//!
//! Every Pier answers a throttled sign-in with [`THROTTLED_MESSAGE`] and
//! without checking the password.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// What a Deck is told when its sign-in is refused by the throttle. It says
/// nothing about the credential, which was not checked.
pub const THROTTLED_MESSAGE: &str =
    "too many failed sign-ins; wait a few minutes before trying again";

/// The longest account name, in bytes, any Pier checks or remembers. A
/// longer name is refused before the throttle or the password check
/// ([`account_name_admissible`]); no account database has one.
pub const MAX_ACCOUNT_NAME_BYTES: usize = 256;

/// Whether a Deck's account name may be checked: not empty and at most
/// [`MAX_ACCOUNT_NAME_BYTES`]. A longer one is refused, never truncated:
/// a truncated name could check another account than the one typed.
#[must_use]
pub const fn account_name_admissible(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_ACCOUNT_NAME_BYTES
}

/// The one key every account name longer than [`MAX_ACCOUNT_NAME_BYTES`]
/// counts against. It holds a NUL, which a folded name never does.
const OVERSIZED_ACCOUNT: &str = "\0oversized";

/// How strict the back-off is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthThrottlePolicy {
    /// Failures allowed before any wait is imposed.
    pub free_failures: u32,
    /// The first wait.
    pub base_delay: Duration,
    /// The longest wait.
    pub max_delay: Duration,
    /// How long a key with no new failure is remembered.
    pub forget_after: Duration,
    /// Most keys remembered at once, so a flood of addresses cannot grow the
    /// table without bound. A key that is backing off is never forgotten to
    /// make room: when the table is full of them, a sign-in that would need
    /// a new key waits instead (fail closed), so a flood of fresh addresses
    /// or names cannot push a throttled account out of the table.
    pub max_keys: usize,
    /// Most credential checks in flight at once for one key. Without it a
    /// client that opens many connections gets every guess checked before
    /// the first failure is recorded, and the back-off never applies to them.
    pub max_in_flight: u32,
}

impl Default for AuthThrottlePolicy {
    fn default() -> Self {
        Self {
            free_failures: 3,
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(300),
            forget_after: Duration::from_secs(15 * 60),
            max_keys: 65_536,
            max_in_flight: 2,
        }
    }
}

/// What is being throttled.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ThrottleKey {
    /// A network source.
    Source(String),
    /// An account name as the client typed it, lowercased.
    Account(String),
}

impl ThrottleKey {
    /// A key for an account name. Case-folded, because directory lookups are
    /// case-insensitive and a guesser would otherwise get a fresh budget per
    /// spelling.
    ///
    /// A `DOMAIN\` prefix and an `@realm` suffix are dropped too: `bob`,
    /// `CORP\bob`, `.\bob` and `bob@corp.example` may all name one
    /// account, and each spelling must not get a budget of its own. Two
    /// accounts with the same name in different domains then share one
    /// history, which only ever errs towards waiting.
    ///
    /// The name ends at its first NUL, as it does for the C APIs that check
    /// it, so `bob\0anything` is `bob` here too.
    ///
    /// A name longer than [`MAX_ACCOUNT_NAME_BYTES`] is not folded or kept:
    /// every such name counts against one shared key, so whatever a caller
    /// passes, a remembered key is never longer than that bound.
    #[must_use]
    pub fn account(name: &str) -> Self {
        if name.len() > MAX_ACCOUNT_NAME_BYTES {
            return Self::Account(OVERSIZED_ACCOUNT.to_owned());
        }
        let name = name.split('\0').next().unwrap_or_default().trim();
        let name = name.rsplit_once('\\').map_or(name, |(_, user)| user);
        let name = name.split_once('@').map_or(name, |(user, _)| user);
        Self::Account(name.trim().to_lowercase())
    }

    /// A key for a network source.
    ///
    /// An IPv4-mapped IPv6 address is its IPv4 address, and an IPv6 address
    /// counts as its /64: one host is normally given a whole /64, so keying
    /// by the full address would hand every guess a fresh budget.
    #[must_use]
    pub fn source(address: IpAddr) -> Self {
        match crate::session_admission::source_network(address) {
            IpAddr::V6(network) => Self::Source(format!("{network}/64")),
            IpAddr::V4(address) => Self::Source(address.to_string()),
        }
    }
}

/// The address in a peer's text form: a socket address (`198.51.100.7:4433`,
/// `[2001:db8::1]:4433`) or a bare IP address, as host adapters log them.
#[must_use]
pub fn peer_address(peer: &str) -> Option<IpAddr> {
    peer.parse::<std::net::SocketAddr>()
        .map(|socket| socket.ip())
        .or_else(|_| peer.parse::<IpAddr>())
        .ok()
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    failures: u32,
    last_failure: Duration,
    blocked_until: Duration,
    /// Tells apart entries with equal times in the indexes below.
    serial: u64,
}

impl Entry {
    /// When the entry is forgotten: a while after its last failure, and
    /// never while it is backing off.
    fn expires_at(&self, forget_after: Duration) -> Duration {
        self.last_failure
            .saturating_add(forget_after)
            .max(self.blocked_until)
    }
}

/// Failure history, keyed by source and by account.
///
/// Every remembered key is in two ordered indexes beside the table: by
/// expiry, and either by the end of its back-off (while it is backing off)
/// or by its last failure (once it is not). Forgetting stale keys, counting
/// the places a new key may take and choosing the key to evict then take
/// work in proportion to what changes, not to how many keys are remembered,
/// so a table full of recent failures does not lengthen the lock every
/// sign-in takes (#799 R1-14).
#[derive(Debug, Clone, Default)]
pub struct AuthThrottle {
    policy: AuthThrottlePolicy,
    entries: HashMap<ThrottleKey, Entry>,
    in_flight: HashMap<ThrottleKey, u32>,
    by_expiry: BTreeMap<(Duration, u64), ThrottleKey>,
    backing_off: BTreeMap<(Duration, u64), ThrottleKey>,
    evictable: BTreeMap<(Duration, u64), ThrottleKey>,
    /// The latest time the indexes were brought up to.
    swept_to: Duration,
    next_serial: u64,
}

impl AuthThrottle {
    /// Creates an empty throttle.
    #[must_use]
    pub fn new(policy: AuthThrottlePolicy) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    /// Admits one credential check for `keys`, or returns how long to wait.
    ///
    /// Refused while any key is backing off ([`Self::retry_after`]) or
    /// already has [`AuthThrottlePolicy::max_in_flight`] checks running; a
    /// check refused for being one too many is told to wait the base delay.
    /// Every admitted check must be ended with [`Self::end_check`].
    ///
    /// # Errors
    ///
    /// The wait, when the check may not run now.
    pub fn begin_check(&mut self, keys: &[ThrottleKey], now: Duration) -> Result<(), Duration> {
        if let Some(wait) = self.retry_after(keys, now) {
            return Err(wait);
        }
        self.forget_stale(now);
        if !self.has_room_for(keys, now) {
            return Err(self.policy.base_delay);
        }
        let busy = keys
            .iter()
            .any(|key| self.in_flight.get(key).copied().unwrap_or(0) >= self.policy.max_in_flight);
        if busy {
            return Err(self.policy.base_delay);
        }
        for key in keys {
            *self.in_flight.entry(key.clone()).or_insert(0) += 1;
        }
        Ok(())
    }

    /// Ends a check admitted by [`Self::begin_check`]. Records nothing: the
    /// outcome is [`Self::record_failure`] or [`Self::record_success`].
    pub fn end_check(&mut self, keys: &[ThrottleKey]) {
        for key in keys {
            if let Some(count) = self.in_flight.get_mut(key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.in_flight.remove(key);
                }
            }
        }
    }

    /// Returns how long to wait before any of `keys` may try again, or `None`
    /// when all of them may try now.
    ///
    /// `now` is a monotonic time chosen by the caller, the same clock for
    /// every call.
    #[must_use]
    pub fn retry_after(&self, keys: &[ThrottleKey], now: Duration) -> Option<Duration> {
        keys.iter()
            .filter_map(|key| self.entries.get(key))
            .filter(|entry| entry.blocked_until > now)
            .map(|entry| entry.blocked_until.saturating_sub(now))
            .max()
    }

    /// Whether a failure against every one of `keys` could be recorded now:
    /// each is already remembered, or there is a free place or one held by
    /// a key that is not backing off.
    fn has_room_for(&mut self, keys: &[ThrottleKey], now: Duration) -> bool {
        let new_keys = keys
            .iter()
            .filter(|key| !self.entries.contains_key(*key))
            .count();
        if new_keys == 0 {
            return true;
        }
        let free = self.policy.max_keys.saturating_sub(self.entries.len());
        free >= new_keys || {
            self.sweep(now);
            free + self.evictable.len() >= new_keys
        }
    }

    /// Records a failed attempt against every key.
    ///
    /// A key with no place in a table full of keys that are backing off is
    /// not recorded; [`Self::begin_check`] refuses such an attempt up front,
    /// so this only happens to checks admitted before the table filled.
    pub fn record_failure(&mut self, keys: &[ThrottleKey], now: Duration) {
        self.forget_stale(now);
        for key in keys {
            if !self.entries.contains_key(key)
                && self.entries.len() >= self.policy.max_keys
                && !self.evict_oldest_unblocked(now)
            {
                continue;
            }
            let mut entry = self.unindex(key).unwrap_or_else(|| {
                self.next_serial = self.next_serial.wrapping_add(1);
                Entry {
                    failures: 0,
                    last_failure: now,
                    blocked_until: Duration::ZERO,
                    serial: self.next_serial,
                }
            });
            entry.failures = entry.failures.saturating_add(1);
            entry.last_failure = now;
            let over = entry.failures.saturating_sub(self.policy.free_failures);
            if over > 0 {
                let exponent = (over - 1).min(16);
                let delay = self
                    .policy
                    .base_delay
                    .saturating_mul(1_u32 << exponent)
                    .min(self.policy.max_delay);
                entry.blocked_until = now.saturating_add(delay);
            }
            self.index(key.clone(), entry);
        }
    }

    /// Clears the history of every key after a successful sign-in.
    pub fn record_success(&mut self, keys: &[ThrottleKey]) {
        for key in keys {
            self.unindex(key);
        }
    }

    /// Remembers `entry` for `key` in the table and its indexes.
    fn index(&mut self, key: ThrottleKey, entry: Entry) {
        let serial = entry.serial;
        self.by_expiry.insert(
            (entry.expires_at(self.policy.forget_after), serial),
            key.clone(),
        );
        if entry.blocked_until > self.swept_to {
            self.backing_off
                .insert((entry.blocked_until, serial), key.clone());
        } else {
            self.evictable
                .insert((entry.last_failure, serial), key.clone());
        }
        self.entries.insert(key, entry);
    }

    /// Forgets `key`, from the table and its indexes; returns what was
    /// remembered.
    fn unindex(&mut self, key: &ThrottleKey) -> Option<Entry> {
        let entry = self.entries.remove(key)?;
        let serial = entry.serial;
        self.by_expiry
            .remove(&(entry.expires_at(self.policy.forget_after), serial));
        if self
            .backing_off
            .remove(&(entry.blocked_until, serial))
            .is_none()
        {
            self.evictable.remove(&(entry.last_failure, serial));
        }
        Some(entry)
    }

    /// Brings the indexes up to `now`: keys whose back-off has ended become
    /// evictable. Each key moves at most once per recorded failure.
    fn sweep(&mut self, now: Duration) {
        if now <= self.swept_to {
            return;
        }
        self.swept_to = now;
        while let Some(entry) = self.backing_off.first_entry() {
            if entry.key().0 > now {
                break;
            }
            let ((_, serial), key) = entry.remove_entry();
            if let Some(entry) = self.entries.get(&key) {
                self.evictable.insert((entry.last_failure, serial), key);
            }
        }
    }

    fn forget_stale(&mut self, now: Duration) {
        self.sweep(now);
        while let Some(entry) = self.by_expiry.first_entry() {
            if entry.key().0 > now {
                break;
            }
            let key = entry.remove();
            self.unindex(&key);
        }
    }

    /// Forgets the key with the oldest failure among those not backing off.
    /// Returns whether one was forgotten.
    fn evict_oldest_unblocked(&mut self, now: Duration) -> bool {
        self.sweep(now);
        let Some((_, key)) = self.evictable.pop_first() else {
            return false;
        };
        self.unindex(&key).is_some()
    }
}

/// How one credential check ended, as far as the throttle is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// The credential was proved. The source's history is cleared. The
    /// account's is not: its key is folded (case, domain, realm) and may be
    /// shared by another real account, whose sign-in must not wipe the
    /// failures against this one. It expires by itself
    /// ([`AuthThrottlePolicy::forget_after`]).
    Accepted,
    /// The account database refused the credential or the account. Counts
    /// as a failure against every key.
    Refused,
    /// The host could not judge the credential (its verifier was unavailable,
    /// timed out, or failed after the check). Nothing was learned about the
    /// person asking, so nothing is recorded.
    Undecided,
}

/// A sign-in refused by the throttle, without checking the credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThrottleRefusal {
    /// How long until this source and account may try again.
    pub retry_after: Duration,
}

/// The throttle a Pier process shares between all of its connections: the
/// policy, a lock, and a monotonic clock.
///
/// Use one per process, for example in a `static` `LazyLock`, and wrap every
/// credential check in [`Self::begin`] … [`AuthAttempt::finish`].
#[derive(Debug)]
pub struct HostAuthThrottle {
    epoch: Instant,
    state: Mutex<AuthThrottle>,
}

impl Default for HostAuthThrottle {
    fn default() -> Self {
        Self::new(AuthThrottlePolicy::default())
    }
}

impl HostAuthThrottle {
    /// A throttle with `policy`, starting now.
    #[must_use]
    pub fn new(policy: AuthThrottlePolicy) -> Self {
        Self {
            epoch: Instant::now(),
            state: Mutex::new(AuthThrottle::new(policy)),
        }
    }

    /// The keys a sign-in from `source` for `account` counts against.
    #[must_use]
    pub fn keys(source: Option<IpAddr>, account: &str) -> Vec<ThrottleKey> {
        let mut keys = vec![ThrottleKey::account(account)];
        keys.extend(source.map(ThrottleKey::source));
        keys
    }

    /// Asks to check a credential for `account` from `source`.
    ///
    /// Call it before the password is checked; refuse the sign-in with
    /// [`THROTTLED_MESSAGE`] on `Err`.
    ///
    /// # Errors
    ///
    /// [`ThrottleRefusal`] while this source or account is backing off, or
    /// has too many checks in flight.
    pub fn begin(
        &self,
        source: Option<IpAddr>,
        account: &str,
    ) -> Result<AuthAttempt<'_>, ThrottleRefusal> {
        let keys = Self::keys(source, account);
        let now = self.now();
        self.lock()
            .begin_check(&keys, now)
            .map_err(|retry_after| ThrottleRefusal { retry_after })?;
        Ok(AuthAttempt {
            throttle: self,
            keys,
        })
    }

    fn now(&self) -> Duration {
        self.epoch.elapsed()
    }

    // The state is a pair of maps updated without any call that can panic
    // part-way, so a poisoned lock still holds a consistent table. Recovering
    // keeps the throttle in force; giving up on it would let every attempt
    // through.
    fn lock(&self) -> MutexGuard<'_, AuthThrottle> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One admitted credential check. Dropping it without [`Self::finish`] (a
/// cancelled sign-in) frees its place and records nothing.
#[derive(Debug)]
#[must_use = "finish the attempt with its outcome"]
pub struct AuthAttempt<'a> {
    throttle: &'a HostAuthThrottle,
    keys: Vec<ThrottleKey>,
}

impl AuthAttempt<'_> {
    /// Records how the check ended.
    pub fn finish(self, outcome: AttemptOutcome) {
        let now = self.throttle.now();
        let mut state = self.throttle.lock();
        match outcome {
            AttemptOutcome::Accepted => {
                let sources: Vec<ThrottleKey> = self
                    .keys
                    .iter()
                    .filter(|key| matches!(key, ThrottleKey::Source(_)))
                    .cloned()
                    .collect();
                state.record_success(&sources);
            }
            AttemptOutcome::Refused => state.record_failure(&self.keys, now),
            AttemptOutcome::Undecided => {}
        }
        // `Drop` ends the check, and takes the lock again.
        drop(state);
    }
}

impl Drop for AuthAttempt<'_> {
    fn drop(&mut self) {
        self.throttle.lock().end_check(&self.keys);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> [ThrottleKey; 2] {
        [
            ThrottleKey::Source("203.0.113.9".to_owned()),
            ThrottleKey::account("Someone"),
        ]
    }

    const fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn a_few_mistakes_cost_nothing() {
        let mut throttle = AuthThrottle::new(AuthThrottlePolicy::default());
        for second in 0..3 {
            assert_eq!(throttle.retry_after(&keys(), at(second)), None);
            throttle.record_failure(&keys(), at(second));
        }
        assert_eq!(throttle.retry_after(&keys(), at(3)), None);
    }

    #[test]
    fn repeated_failures_wait_longer_each_time() {
        let mut throttle = AuthThrottle::new(AuthThrottlePolicy::default());
        for _ in 0..4 {
            throttle.record_failure(&keys(), at(0));
        }
        assert_eq!(throttle.retry_after(&keys(), at(0)), Some(at(2)));
        throttle.record_failure(&keys(), at(2));
        assert_eq!(throttle.retry_after(&keys(), at(2)), Some(at(4)));
        throttle.record_failure(&keys(), at(6));
        assert_eq!(throttle.retry_after(&keys(), at(6)), Some(at(8)));
        assert_eq!(throttle.retry_after(&keys(), at(14)), None);
    }

    #[test]
    fn the_wait_is_capped() {
        let mut throttle = AuthThrottle::new(AuthThrottlePolicy::default());
        for _ in 0..64 {
            throttle.record_failure(&keys(), at(0));
        }
        assert_eq!(throttle.retry_after(&keys(), at(0)), Some(at(300)));
    }

    #[test]
    fn spreading_guesses_across_addresses_does_not_escape_the_account_limit() {
        let mut throttle = AuthThrottle::new(AuthThrottlePolicy::default());
        for address in 0..4 {
            let keys = [
                ThrottleKey::Source(format!("203.0.113.{address}")),
                ThrottleKey::account("someone"),
            ];
            throttle.record_failure(&keys, at(0));
        }
        let fresh_address = [
            ThrottleKey::Source("203.0.113.200".to_owned()),
            ThrottleKey::account("SOMEONE"),
        ];
        assert!(throttle.retry_after(&fresh_address, at(0)).is_some());
    }

    #[test]
    fn a_success_clears_the_history() {
        let mut throttle = AuthThrottle::new(AuthThrottlePolicy::default());
        for _ in 0..5 {
            throttle.record_failure(&keys(), at(0));
        }
        throttle.record_success(&keys());
        assert_eq!(throttle.retry_after(&keys(), at(0)), None);
    }

    #[test]
    fn old_failures_are_forgotten_and_the_table_is_bounded() {
        let policy = AuthThrottlePolicy {
            max_keys: 8,
            ..AuthThrottlePolicy::default()
        };
        let mut throttle = AuthThrottle::new(policy);
        throttle.record_failure(&keys(), at(0));
        throttle.record_failure(&[ThrottleKey::account("other")], at(16 * 60));
        assert!(!throttle.entries.contains_key(&keys()[0]), "stale key kept");
        for index in 0..100 {
            throttle.record_failure(
                &[ThrottleKey::Source(format!("198.51.100.{index}"))],
                at(16 * 60),
            );
        }
        assert!(throttle.entries.len() <= 8);
    }

    #[test]
    fn spellings_of_one_account_share_one_history() {
        let bob = ThrottleKey::account("bob");
        for spelling in [
            " Bob ",
            "CORP\\bob",
            ".\\BOB",
            "bob@corp.example",
            "CORP\\Bob@corp.example",
            "bob\0anything",
        ] {
            assert_eq!(ThrottleKey::account(spelling), bob, "{spelling}");
        }
        assert_ne!(ThrottleKey::account("alice"), bob);
    }

    /// However long a name a caller passes, the key remembered for it is
    /// bounded: every name past the limit shares one key, which a real name
    /// never equals. A name at the limit is its own key.
    #[test]
    fn an_account_key_is_bounded_whatever_the_caller_passes() {
        let key_len = |key: &ThrottleKey| match key {
            ThrottleKey::Account(name) | ThrottleKey::Source(name) => name.len(),
        };
        let huge = "a".repeat(1 << 20);
        let other = "b".repeat(MAX_ACCOUNT_NAME_BYTES + 1);
        assert!(key_len(&ThrottleKey::account(&huge)) <= MAX_ACCOUNT_NAME_BYTES);
        assert_eq!(ThrottleKey::account(&huge), ThrottleKey::account(&other));
        let longest = "c".repeat(MAX_ACCOUNT_NAME_BYTES);
        assert_eq!(
            ThrottleKey::account(&longest),
            ThrottleKey::Account(longest.clone())
        );
        assert_ne!(ThrottleKey::account(&longest), ThrottleKey::account(&huge));
        assert!(account_name_admissible(&longest));
        assert!(!account_name_admissible(&other));
        assert!(!account_name_admissible(""));
    }

    #[test]
    fn sources_are_keyed_by_address_and_ipv6_by_its_64() {
        let v4: IpAddr = "203.0.113.9".parse().expect("v4");
        let mapped: IpAddr = "::ffff:203.0.113.9".parse().expect("mapped");
        assert_eq!(ThrottleKey::source(mapped), ThrottleKey::source(v4));
        assert_eq!(
            ThrottleKey::source(v4),
            ThrottleKey::Source("203.0.113.9".to_owned())
        );
        let one: IpAddr = "2001:db8:1:2::1".parse().expect("v6");
        let same_64: IpAddr = "2001:db8:1:2:ffff:ffff:ffff:fffe".parse().expect("v6");
        let other_64: IpAddr = "2001:db8:1:3::1".parse().expect("v6");
        assert_eq!(ThrottleKey::source(one), ThrottleKey::source(same_64));
        assert_ne!(ThrottleKey::source(one), ThrottleKey::source(other_64));
        assert_eq!(
            ThrottleKey::source(one),
            ThrottleKey::Source("2001:db8:1:2::/64".to_owned())
        );
    }

    #[test]
    fn peer_text_is_read_with_or_without_a_port() {
        let expected: IpAddr = "198.51.100.7".parse().expect("v4");
        assert_eq!(peer_address("198.51.100.7:4433"), Some(expected));
        assert_eq!(peer_address("198.51.100.7"), Some(expected));
        let v6: IpAddr = "2001:db8::1".parse().expect("v6");
        assert_eq!(peer_address("[2001:db8::1]:4433"), Some(v6));
        assert_eq!(peer_address("2001:db8::1"), Some(v6));
        assert_eq!(peer_address("deck.example.internal"), None);
    }

    #[test]
    fn checks_in_flight_are_bounded_per_key() {
        let mut throttle = AuthThrottle::new(AuthThrottlePolicy::default());
        assert_eq!(throttle.begin_check(&keys(), at(0)), Ok(()));
        assert_eq!(throttle.begin_check(&keys(), at(0)), Ok(()));
        // A third concurrent guess from the same address, even for another
        // account, waits the base delay.
        let other_account = [keys()[0].clone(), ThrottleKey::account("other")];
        assert_eq!(throttle.begin_check(&other_account, at(0)), Err(at(2)));
        throttle.end_check(&keys());
        assert_eq!(throttle.begin_check(&other_account, at(0)), Ok(()));
        throttle.end_check(&keys());
        throttle.end_check(&other_account);
        assert!(throttle.in_flight.is_empty());
    }

    #[test]
    fn a_host_throttle_refuses_after_the_free_failures() {
        let host = HostAuthThrottle::default();
        let source = Some("203.0.113.9".parse().expect("v4"));
        for _ in 0..4 {
            host.begin(source, "someone")
                .expect("admitted")
                .finish(AttemptOutcome::Refused);
        }
        let refusal = host.begin(source, "someone").expect_err("backing off");
        assert!(refusal.retry_after > Duration::ZERO);
        assert!(refusal.retry_after <= at(2));
        // The account is throttled from a fresh address too, and the
        // address for a fresh account.
        assert!(
            host.begin(Some("198.51.100.1".parse().expect("v4")), "SOMEONE")
                .is_err()
        );
        assert!(host.begin(source, "another").is_err());
        assert!(
            host.begin(Some("198.51.100.1".parse().expect("v4")), "another")
                .is_ok()
        );
    }

    #[test]
    fn only_a_refused_credential_counts_and_success_clears_the_source() {
        let host = HostAuthThrottle::default();
        let source = Some("203.0.113.9".parse().expect("v4"));
        let elsewhere = Some("198.51.100.1".parse().expect("v4"));
        for _ in 0..10 {
            host.begin(source, "someone")
                .expect("admitted")
                .finish(AttemptOutcome::Undecided);
            // A cancelled sign-in records nothing and frees its place.
            drop(host.begin(source, "someone").expect("admitted"));
        }
        for _ in 0..3 {
            host.begin(source, "someone")
                .expect("admitted")
                .finish(AttemptOutcome::Refused);
        }
        host.begin(source, "someone")
            .expect("still free")
            .finish(AttemptOutcome::Accepted);
        // The source starts again: three more free failures for another name.
        for _ in 0..3 {
            host.begin(source, "another")
                .expect("source history cleared")
                .finish(AttemptOutcome::Refused);
        }
        // The account keeps its failures: a same-named account's success
        // (`OTHERDOM\someone`) must not wipe them, so one more from
        // anywhere starts the back-off.
        host.begin(elsewhere, "CORP\\someone")
            .expect("fourth failure")
            .finish(AttemptOutcome::Refused);
        assert!(
            host.begin(Some("192.0.2.1".parse().expect("v4")), "someone")
                .is_err()
        );
        assert!(host.lock().in_flight.is_empty(), "every check ended");
    }

    #[test]
    fn a_full_table_never_forgets_a_key_that_is_backing_off() {
        let policy = AuthThrottlePolicy {
            max_keys: 4,
            ..AuthThrottlePolicy::default()
        };
        let mut throttle = AuthThrottle::new(policy);
        let victim = [ThrottleKey::account("victim")];
        for _ in 0..4 {
            throttle.record_failure(&victim, at(0));
        }
        let blocked = throttle.retry_after(&victim, at(0));
        assert!(blocked.is_some());
        // Fresh names fill the rest; each is one failure, so evictable.
        for index in 0..3 {
            throttle.record_failure(&[ThrottleKey::account(&format!("n{index}"))], at(1));
        }
        // A flood of fresh keys cycles through the unblocked places only.
        for index in 0..50 {
            let fresh = [ThrottleKey::account(&format!("flood{index}"))];
            assert_eq!(throttle.begin_check(&fresh, at(1)), Ok(()));
            throttle.end_check(&fresh);
            throttle.record_failure(&fresh, at(1));
        }
        assert_eq!(throttle.retry_after(&victim, at(1)), Some(at(1)));

        // When every place is held by a key that is backing off, a sign-in
        // needing a new key waits rather than going unrecorded.
        let mut full = AuthThrottle::new(policy);
        for index in 0..4 {
            let key = [ThrottleKey::account(&format!("blocked{index}"))];
            for _ in 0..4 {
                full.record_failure(&key, at(0));
            }
        }
        let fresh = [ThrottleKey::account("fresh")];
        assert_eq!(full.begin_check(&fresh, at(0)), Err(at(2)));
        full.record_failure(&fresh, at(0));
        assert_eq!(full.entries.len(), 4);
        assert!(!full.entries.contains_key(&fresh[0]));
        // Once the waits have passed the places are free again.
        assert_eq!(full.begin_check(&fresh, at(3)), Ok(()));
    }

    /// The table as a plain scan decides it: what the indexes must agree
    /// with. Ties in the oldest failure go to the key remembered first.
    #[derive(Default)]
    struct ScanModel {
        entries: HashMap<ThrottleKey, (Entry, u64)>,
        created: u64,
    }

    impl ScanModel {
        fn forget_stale(&mut self, policy: &AuthThrottlePolicy, now: Duration) {
            self.entries.retain(|_, (entry, _)| {
                now.saturating_sub(entry.last_failure) < policy.forget_after
                    || entry.blocked_until > now
            });
        }

        fn has_room_for(
            &self,
            policy: &AuthThrottlePolicy,
            keys: &[ThrottleKey],
            now: Duration,
        ) -> bool {
            let new_keys = keys
                .iter()
                .filter(|key| !self.entries.contains_key(*key))
                .count();
            let free = policy.max_keys.saturating_sub(self.entries.len());
            new_keys == 0
                || free
                    + self
                        .entries
                        .values()
                        .filter(|(entry, _)| entry.blocked_until <= now)
                        .count()
                    >= new_keys
        }

        fn record_failure(
            &mut self,
            policy: &AuthThrottlePolicy,
            keys: &[ThrottleKey],
            now: Duration,
        ) {
            self.forget_stale(policy, now);
            for key in keys {
                if !self.entries.contains_key(key) && self.entries.len() >= policy.max_keys {
                    let oldest = self
                        .entries
                        .iter()
                        .filter(|(_, (entry, _))| entry.blocked_until <= now)
                        .min_by_key(|(_, (entry, created))| (entry.last_failure, *created))
                        .map(|(key, _)| key.clone());
                    let Some(oldest) = oldest else { continue };
                    self.entries.remove(&oldest);
                }
                self.created += 1;
                let created = self.created;
                let (entry, _) = self.entries.entry(key.clone()).or_insert((
                    Entry {
                        failures: 0,
                        last_failure: now,
                        blocked_until: Duration::ZERO,
                        serial: 0,
                    },
                    created,
                ));
                entry.failures += 1;
                entry.last_failure = now;
                let over = entry.failures.saturating_sub(policy.free_failures);
                if over > 0 {
                    let delay = policy
                        .base_delay
                        .saturating_mul(1_u32 << (over - 1).min(16))
                        .min(policy.max_delay);
                    entry.blocked_until = now + delay;
                }
            }
        }
    }

    /// The indexed table decides exactly as a scan of every key would, over
    /// a long mixed run that fills it, backs keys off and lets them expire
    /// (#799 R1-14).
    #[test]
    fn the_indexed_table_decides_as_a_full_scan_would() {
        let policy = AuthThrottlePolicy {
            max_keys: 6,
            forget_after: Duration::from_secs(40),
            ..AuthThrottlePolicy::default()
        };
        let mut throttle = AuthThrottle::new(policy);
        let mut model = ScanModel::default();
        let names: Vec<ThrottleKey> = (0..10)
            .map(|index| ThrottleKey::account(&format!("n{index}")))
            .collect();
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut now = Duration::ZERO;
        for _ in 0..20_000 {
            now += Duration::from_millis(next() % 3_000);
            let first = &names[usize::try_from(next() % 10).unwrap()];
            let second = &names[usize::try_from(next() % 10).unwrap()];
            let keys = [first.clone(), second.clone()];
            match next() % 4 {
                0 => {
                    let backing_off = throttle.retry_after(&keys, now).is_some();
                    let admitted = throttle.begin_check(&keys, now);
                    if !backing_off {
                        model.forget_stale(&policy, now);
                        let expected = model.has_room_for(&policy, &keys, now);
                        assert_eq!(admitted.is_ok(), expected, "admission at {now:?}");
                    }
                    if admitted.is_ok() {
                        throttle.end_check(&keys);
                    }
                }
                1 => {
                    for key in &keys {
                        model.entries.remove(key);
                    }
                    throttle.record_success(&keys);
                }
                _ => {
                    model.record_failure(&policy, &keys, now);
                    throttle.record_failure(&keys, now);
                }
            }
            assert_eq!(throttle.entries.len(), model.entries.len());
            assert_eq!(throttle.by_expiry.len(), throttle.entries.len());
            assert_eq!(
                throttle.backing_off.len() + throttle.evictable.len(),
                throttle.entries.len()
            );
            for key in &names {
                assert_eq!(
                    throttle.entries.get(key).map(|entry| entry.blocked_until),
                    model.entries.get(key).map(|(entry, _)| entry.blocked_until),
                    "{key:?} at {now:?}"
                );
            }
        }
    }

    #[test]
    fn concurrent_attempts_cannot_outrun_the_back_off() {
        let host = HostAuthThrottle::default();
        let source = Some("203.0.113.9".parse().expect("v4"));
        let first = host.begin(source, "someone").expect("admitted");
        let second = host.begin(source, "someone").expect("admitted");
        assert!(host.begin(source, "someone").is_err(), "third in flight");
        first.finish(AttemptOutcome::Refused);
        second.finish(AttemptOutcome::Refused);
    }
}
