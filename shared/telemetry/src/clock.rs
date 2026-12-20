// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A shared clock check against an operator-named NTP server (ADR 0035).
//!
//! Nothing here sets a clock. A Pier or a Deck asks the configured server what
//! time it is, compares that with its own operating-system clock, and states
//! whether the two agree and by how much. Two machines that agree with the same
//! server agree with each other to within the sum of their offsets, which is
//! what makes a frame's capture time comparable with the time it is shown.
//!
//! The packet parse and the offset arithmetic are sans-I/O ([`build_request`],
//! [`parse_response`]); [`query_server`] is the one blocking exchange and
//! [`ClockWatcher`] repeats it on a thread of its own.

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The size of an SNTP packet without extension fields or authentication.
pub const SNTP_PACKET_BYTES: usize = 48;
/// The registered NTP port.
pub const NTP_PORT: u16 = 123;
/// Seconds from 1900-01-01 (the NTP epoch) to 1970-01-01 (the Unix epoch).
const NTP_UNIX_EPOCH_SECONDS: i64 = 2_208_988_800;
/// One NTP era, in seconds.
const NTP_ERA_SECONDS: i64 = 1 << 32;
/// The largest offset, either way, at which a clock counts as synchronised.
///
/// Frame latency is measured in tens of milliseconds, so a clock
/// further out than this makes the figure meaningless rather than merely
/// imprecise.
pub const SYNCED_OFFSET_LIMIT_US: i64 = 50_000;
/// How often a [`ClockWatcher`] asks the server again.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// How long a successful check stays valid. Three intervals: one lost reply
/// does not unsynchronise a clock, a server that stays silent does.
pub const CHECK_VALID_FOR: Duration = Duration::from_secs(180);
/// How long one exchange waits for the server.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
/// The longest server name accepted in a configuration.
pub const MAX_SERVER_BYTES: usize = 255;

/// Why a reply, or a configured server, was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SntpError {
    /// Shorter than an SNTP packet.
    Short,
    /// Not a server reply (wrong mode or version).
    NotAServerReply,
    /// The server says its own clock is not synchronised (alarm, or stratum 0
    /// or 16 and above, which includes a kiss-o'-death).
    ServerUnsynchronised,
    /// The reply echoes a different request than the one sent.
    OriginMismatch,
    /// A timestamp the server left empty.
    MissingTimestamp,
    /// The reply is older than the request, or the server held it for longer
    /// than the exchange took: the local clock moved during it.
    InconsistentTimes,
}

impl std::fmt::Display for SntpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Short => "the reply is shorter than an SNTP packet",
            Self::NotAServerReply => "the reply is not an SNTP server reply",
            Self::ServerUnsynchronised => {
                "the server reports that its own clock is not synchronised"
            }
            Self::OriginMismatch => "the reply does not answer this request",
            Self::MissingTimestamp => "the reply leaves a timestamp empty",
            Self::InconsistentTimes => "the exchange's timestamps contradict each other",
        })
    }
}

impl std::error::Error for SntpError {}

/// One request on the wire and what is needed to read its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SntpRequest {
    /// The 48 bytes to send.
    pub packet: [u8; SNTP_PACKET_BYTES],
    sent_unix_us: i64,
    transmit: u64,
}

/// What one valid exchange measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SntpSample {
    /// Server time minus local time, in microseconds. Positive: the local
    /// clock is behind the server.
    pub offset_us: i64,
    /// The round trip less the server's own processing, in microseconds.
    pub delay_us: i64,
    /// The server's stratum, 1 to 15.
    pub stratum: u8,
}

fn unix_us_to_ntp(unix_us: i64) -> u64 {
    let seconds = unix_us.div_euclid(1_000_000) + NTP_UNIX_EPOCH_SECONDS;
    let micros = unix_us.rem_euclid(1_000_000);
    let fraction = (i128::from(micros) << 32) / 1_000_000;
    let seconds = u64::from(u32::try_from(seconds.rem_euclid(NTP_ERA_SECONDS)).unwrap_or(0));
    (seconds << 32) | u64::try_from(fraction).unwrap_or(0)
}

/// An NTP timestamp as Unix microseconds, in the era nearest `near_unix_us`.
fn ntp_to_unix_us(timestamp: u64, near_unix_us: i64) -> i64 {
    let seconds = i64::try_from(timestamp >> 32).unwrap_or(0);
    let fraction = i128::from(timestamp & 0xFFFF_FFFF);
    let micros = i64::try_from((fraction * 1_000_000) >> 32).unwrap_or(0);
    let mut unix_seconds = seconds - NTP_UNIX_EPOCH_SECONDS;
    let near_seconds = near_unix_us.div_euclid(1_000_000);
    while unix_seconds < near_seconds - NTP_ERA_SECONDS / 2 {
        unix_seconds += NTP_ERA_SECONDS;
    }
    while unix_seconds > near_seconds + NTP_ERA_SECONDS / 2 {
        unix_seconds -= NTP_ERA_SECONDS;
    }
    unix_seconds * 1_000_000 + micros
}

/// Builds a client request that carries `now_unix_us` as its transmit time.
#[must_use]
pub fn build_request(now_unix_us: i64) -> SntpRequest {
    let transmit = unix_us_to_ntp(now_unix_us);
    let mut packet = [0u8; SNTP_PACKET_BYTES];
    // Leap indicator 0, version 4, mode 3 (client).
    packet[0] = (4 << 3) | 3;
    packet[40..48].copy_from_slice(&transmit.to_be_bytes());
    SntpRequest {
        packet,
        sent_unix_us: now_unix_us,
        transmit,
    }
}

fn be64(bytes: &[u8]) -> u64 {
    bytes
        .get(..8)
        .and_then(|b| <[u8; 8]>::try_from(b).ok())
        .map_or(0, u64::from_be_bytes)
}

/// Reads a server's reply to `request`, received at `received_unix_us`.
///
/// # Errors
///
/// A reply that is short, is not a server reply, belongs to another request,
/// comes from an unsynchronised server, lacks a timestamp, or whose times
/// contradict each other.
pub fn parse_response(
    request: &SntpRequest,
    reply: &[u8],
    received_unix_us: i64,
) -> Result<SntpSample, SntpError> {
    if reply.len() < SNTP_PACKET_BYTES {
        return Err(SntpError::Short);
    }
    let version = (reply[0] >> 3) & 0b111;
    let mode = reply[0] & 0b111;
    if !(3..=4).contains(&version) || mode != 4 {
        return Err(SntpError::NotAServerReply);
    }
    let leap = reply[0] >> 6;
    let stratum = reply[1];
    if leap == 3 || stratum == 0 || stratum >= 16 {
        return Err(SntpError::ServerUnsynchronised);
    }
    if be64(&reply[24..32]) != request.transmit {
        return Err(SntpError::OriginMismatch);
    }
    let receive = be64(&reply[32..40]);
    let transmit = be64(&reply[40..48]);
    if receive == 0 || transmit == 0 {
        return Err(SntpError::MissingTimestamp);
    }
    let t0 = request.sent_unix_us;
    let t1 = ntp_to_unix_us(receive, t0);
    let t2 = ntp_to_unix_us(transmit, t0);
    let t3 = received_unix_us;
    let delay_us = (t3 - t0) - (t2 - t1);
    if t3 < t0 || t2 < t1 || delay_us < 0 {
        return Err(SntpError::InconsistentTimes);
    }
    Ok(SntpSample {
        offset_us: ((t1 - t0) + (t2 - t3)) / 2,
        delay_us,
        stratum,
    })
}

/// A server name, for comparing two configurations: case, a trailing dot and
/// the default port do not make a different server.
#[must_use]
pub fn normalize_server(server: &str) -> String {
    let trimmed = server.trim().to_ascii_lowercase();
    let trimmed = trimmed
        .strip_suffix(":123")
        .filter(|rest| !rest.contains(':') || rest.starts_with('['))
        .unwrap_or(&trimmed);
    trimmed.trim_end_matches('.').to_owned()
}

/// Whether `server` is usable in a configuration: non-empty, bounded, with no
/// whitespace or control characters inside (surrounding space is trimmed).
#[must_use]
pub fn is_valid_server(server: &str) -> bool {
    let server = server.trim();
    !server.is_empty()
        && server.len() <= MAX_SERVER_BYTES
        && !server.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn now_unix_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_micros()).ok())
        .unwrap_or(0)
}

fn resolve(server: &str) -> std::io::Result<SocketAddr> {
    let mut addresses = match server.to_socket_addrs() {
        Ok(addresses) => addresses.collect::<Vec<_>>(),
        Err(_) => (server, NTP_PORT).to_socket_addrs()?.collect(),
    };
    addresses.sort_by_key(SocketAddr::is_ipv6);
    addresses
        .into_iter()
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no address"))
}

/// Why one exchange with a server failed.
#[derive(Debug)]
pub enum QueryError {
    /// The name did not resolve, or the exchange failed or timed out.
    Io(std::io::Error),
    /// The reply was refused.
    Reply(SntpError),
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Reply(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for QueryError {}

/// Asks `server` (a name or address, with or without a port) what time it is.
/// Blocks for at most `timeout`; call it from a thread that may block.
///
/// # Errors
///
/// [`QueryError`] when the name does not resolve, no valid reply arrives in
/// time, or the reply is refused.
pub fn query_server(server: &str, timeout: Duration) -> Result<SntpSample, QueryError> {
    let address = resolve(server).map_err(QueryError::Io)?;
    let bind: SocketAddr = if address.is_ipv4() {
        SocketAddr::from(([0, 0, 0, 0], 0))
    } else {
        SocketAddr::from(([0u16; 8], 0))
    };
    let socket = UdpSocket::bind(bind).map_err(QueryError::Io)?;
    socket
        .set_read_timeout(Some(timeout))
        .map_err(QueryError::Io)?;
    socket.connect(address).map_err(QueryError::Io)?;
    let request = build_request(now_unix_us());
    socket.send(&request.packet).map_err(QueryError::Io)?;
    let mut reply = [0u8; 512];
    let length = socket.recv(&mut reply).map_err(QueryError::Io)?;
    parse_response(&request, &reply[..length], now_unix_us()).map_err(QueryError::Reply)
}

/// What a machine states about its clock: the shape of the Pier's hello and of
/// the Deck's own check.
#[derive(Debug, Clone, PartialEq)]
pub struct ClockStatus {
    /// The configured server, as written.
    pub server: String,
    /// The clock agrees with the server within [`SYNCED_OFFSET_LIMIT_US`] and
    /// the check is current.
    pub synced: bool,
    /// Server time minus local time at the last valid check, in milliseconds;
    /// `None` before the first one.
    pub offset_ms: Option<f64>,
}

/// Whether a check taken `age` ago and measuring `sample` counts as synced.
#[must_use]
pub fn is_synced(sample: Option<SntpSample>, age: Duration) -> bool {
    sample.is_some_and(|s| s.offset_us.abs() <= SYNCED_OFFSET_LIMIT_US) && age <= CHECK_VALID_FOR
}

#[allow(
    clippy::cast_precision_loss,
    reason = "a microsecond offset far below f64's exact integer range"
)]
fn micros_to_ms(us: i64) -> f64 {
    us as f64 / 1_000.0
}

struct Checked {
    sample: SntpSample,
    at: Instant,
}

struct Shared {
    server: String,
    last: Mutex<Option<Checked>>,
    stop: Mutex<bool>,
    wake: Condvar,
}

/// A background check of the local clock against one server.
///
/// Dropping it asks the thread to stop and returns at once; the thread ends
/// within its current exchange.
pub struct ClockWatcher {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ClockWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClockWatcher")
            .field("server", &self.shared.server)
            .finish_non_exhaustive()
    }
}

impl ClockWatcher {
    /// Starts checking against `server`. `None` when the name is not usable or
    /// the thread cannot start; the caller then states no clock.
    #[must_use]
    pub fn start(server: &str) -> Option<Self> {
        if !is_valid_server(server) {
            return None;
        }
        let shared = Arc::new(Shared {
            server: server.trim().to_owned(),
            last: Mutex::new(None),
            stop: Mutex::new(false),
            wake: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("arcen-clock-check".to_owned())
            .spawn(move || worker.run())
            .ok()?;
        Some(Self { shared })
    }

    /// The clock as it stands now.
    #[must_use]
    pub fn status(&self) -> ClockStatus {
        let last = self
            .shared
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ClockStatus {
            server: self.shared.server.clone(),
            synced: is_synced(
                last.as_ref().map(|c| c.sample),
                last.as_ref().map_or(Duration::MAX, |c| c.at.elapsed()),
            ),
            offset_ms: last.as_ref().map(|c| micros_to_ms(c.sample.offset_us)),
        }
    }
}

impl Drop for ClockWatcher {
    fn drop(&mut self) {
        *self
            .shared
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.shared.wake.notify_all();
    }
}

impl Shared {
    fn run(&self) {
        loop {
            if let Ok(sample) = query_server(&self.server, QUERY_TIMEOUT) {
                *self
                    .last
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Checked {
                    sample,
                    at: Instant::now(),
                });
            }
            let stopped = self
                .stop
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (stopped, _) = self
                .wake
                .wait_timeout_while(stopped, CHECK_INTERVAL, |stop| !*stop)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *stopped {
                return;
            }
        }
    }
}

static PROCESS_WATCHER: std::sync::OnceLock<Option<ClockWatcher>> = std::sync::OnceLock::new();

/// Starts this process's one clock check against `server` (`None`: none is
/// configured). The first call decides; a later one changes nothing.
pub fn start_process_watcher(server: Option<&str>) {
    PROCESS_WATCHER.get_or_init(|| server.and_then(ClockWatcher::start));
}

/// The process's clock claim, or `None` when no server is configured (or none
/// could be started): "clock: none".
#[must_use]
pub fn process_status() -> Option<ClockStatus> {
    PROCESS_WATCHER.get()?.as_ref().map(ClockWatcher::status)
}

/// One end's claim, reduced to what comparing needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockClaim<'a> {
    /// The server this end names.
    pub server: &'a str,
    /// Whether this end's clock agrees with it.
    pub synced: bool,
    /// Server time minus this end's time, in milliseconds.
    pub offset_ms: f64,
}

/// Whether two ends' timestamps can be compared, and if not, why not.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Comparability {
    /// Both ends agree with the same server; the figure is good to within
    /// `uncertainty_ms`, the two offsets added.
    Shared {
        /// The two offsets' magnitudes, added.
        uncertainty_ms: f64,
    },
    /// This end names no server.
    LocalUnconfigured,
    /// The Pier names no server, or is an older Pier that says nothing.
    PeerUnconfigured,
    /// This end's clock does not agree with its server.
    LocalUnsynced,
    /// The Pier's clock does not agree with its server.
    PeerUnsynced,
    /// The two ends name different servers.
    DifferentServers,
}

/// The one rule for "comparable": both ends configured, both synchronised, the
/// same server. A missing claim, an older peer included, is never comparable.
#[must_use]
pub fn compare(local: Option<ClockClaim<'_>>, peer: Option<ClockClaim<'_>>) -> Comparability {
    let Some(local) = local else {
        return Comparability::LocalUnconfigured;
    };
    let Some(peer) = peer else {
        return Comparability::PeerUnconfigured;
    };
    if !local.synced {
        return Comparability::LocalUnsynced;
    }
    if !peer.synced {
        return Comparability::PeerUnsynced;
    }
    if normalize_server(local.server) != normalize_server(peer.server) {
        return Comparability::DifferentServers;
    }
    Comparability::Shared {
        uncertainty_ms: local.offset_ms.abs() + peer.offset_ms.abs(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_800_000_000_000_000;

    fn reply(request: &SntpRequest, t1: i64, t2: i64, stratum: u8) -> [u8; SNTP_PACKET_BYTES] {
        let mut packet = [0u8; SNTP_PACKET_BYTES];
        packet[0] = (4 << 3) | 4;
        packet[1] = stratum;
        packet[24..32].copy_from_slice(&request.transmit.to_be_bytes());
        packet[32..40].copy_from_slice(&unix_us_to_ntp(t1).to_be_bytes());
        packet[40..48].copy_from_slice(&unix_us_to_ntp(t2).to_be_bytes());
        packet
    }

    #[test]
    fn a_request_is_a_version_four_client_packet_carrying_its_send_time() {
        let request = build_request(T0);
        assert_eq!(request.packet[0], 0x23);
        assert_eq!(
            ntp_to_unix_us(be64(&request.packet[40..48]), T0),
            T0,
            "the transmit time round-trips to the microsecond"
        );
    }

    #[test]
    fn a_reply_gives_the_server_clock_minus_ours_and_the_round_trip() {
        let request = build_request(T0);
        // The server runs 20 ms ahead; 10 ms out, 1 ms held, 9 ms back.
        let ahead = 20_000;
        let packet = reply(&request, T0 + 10_000 + ahead, T0 + 11_000 + ahead, 2);
        let sample = parse_response(&request, &packet, T0 + 20_000).expect("valid reply");
        // NTP's binary fractions round to the microsecond.
        assert!(sample.offset_us.abs_diff(ahead + 500) <= 1);
        assert!(sample.delay_us.abs_diff(19_000) <= 1);
        assert_eq!(sample.stratum, 2);
    }

    #[test]
    fn a_reply_that_is_not_a_clean_answer_is_refused() {
        let request = build_request(T0);
        let good = reply(&request, T0 + 5_000, T0 + 5_500, 2);
        assert_eq!(
            parse_response(&request, &good[..47], T0 + 10_000),
            Err(SntpError::Short)
        );
        let mut client_mode = good;
        client_mode[0] = 0x23;
        assert_eq!(
            parse_response(&request, &client_mode, T0 + 10_000),
            Err(SntpError::NotAServerReply)
        );
        for stratum in [0, 16] {
            assert_eq!(
                parse_response(&request, &reply(&request, T0, T0, stratum), T0 + 10_000),
                Err(SntpError::ServerUnsynchronised)
            );
        }
        let mut alarm = good;
        alarm[0] |= 0b1100_0000;
        assert_eq!(
            parse_response(&request, &alarm, T0 + 10_000),
            Err(SntpError::ServerUnsynchronised)
        );
        let other = build_request(T0 + 1);
        assert_eq!(
            parse_response(&other, &good, T0 + 10_000),
            Err(SntpError::OriginMismatch)
        );
        let mut empty = good;
        empty[32..40].fill(0);
        assert_eq!(
            parse_response(&request, &empty, T0 + 10_000),
            Err(SntpError::MissingTimestamp)
        );
        assert_eq!(
            parse_response(&request, &good, T0 - 1),
            Err(SntpError::InconsistentTimes)
        );
    }

    #[test]
    fn server_names_compare_by_what_they_name() {
        assert_eq!(
            normalize_server(" Time.Example.Internal. "),
            normalize_server("time.example.internal:123")
        );
        assert_ne!(
            normalize_server("a.example.internal"),
            normalize_server("b.example.internal")
        );
        assert!(is_valid_server("time.example.internal"));
        assert!(!is_valid_server(""));
        assert!(!is_valid_server("two words"));
    }

    #[test]
    fn synced_means_close_to_the_server_and_checked_recently() {
        let sample = |offset_us| {
            Some(SntpSample {
                offset_us,
                delay_us: 1_000,
                stratum: 2,
            })
        };
        let fresh = Duration::from_secs(10);
        assert!(is_synced(sample(SYNCED_OFFSET_LIMIT_US), fresh));
        assert!(is_synced(sample(-SYNCED_OFFSET_LIMIT_US), fresh));
        assert!(!is_synced(sample(SYNCED_OFFSET_LIMIT_US + 1), fresh));
        assert!(!is_synced(
            sample(0),
            CHECK_VALID_FOR + Duration::from_secs(1)
        ));
        assert!(!is_synced(None, Duration::ZERO));
    }

    fn claim(server: &str, synced: bool, offset_ms: f64) -> Option<ClockClaim<'_>> {
        Some(ClockClaim {
            server,
            synced,
            offset_ms,
        })
    }

    #[test]
    fn frames_compare_only_when_both_ends_agree_with_the_same_server() {
        let server = "time.example.internal";
        assert_eq!(
            compare(
                claim(server, true, 2.0),
                claim("TIME.example.internal.", true, -3.5)
            ),
            Comparability::Shared {
                uncertainty_ms: 5.5
            }
        );
        assert_eq!(
            compare(
                claim(server, true, 0.0),
                claim("other.example.internal", true, 0.0)
            ),
            Comparability::DifferentServers
        );
        assert_eq!(
            compare(claim(server, false, 0.0), claim(server, true, 0.0)),
            Comparability::LocalUnsynced
        );
        assert_eq!(
            compare(claim(server, true, 0.0), claim(server, false, 0.0)),
            Comparability::PeerUnsynced
        );
        // An older Pier says nothing about its clock; so does an unconfigured one.
        assert_eq!(
            compare(claim(server, true, 0.0), None),
            Comparability::PeerUnconfigured
        );
        assert_eq!(
            compare(None, claim(server, true, 0.0)),
            Comparability::LocalUnconfigured
        );
    }

    #[test]
    fn a_server_that_cannot_be_reached_leaves_the_clock_unsynced() {
        assert!(ClockWatcher::start("two words").is_none());
        let watcher = ClockWatcher::start("127.0.0.1:9").expect("starts");
        let status = watcher.status();
        assert!(!status.synced);
        assert_eq!(status.offset_ms, None);
    }
}
