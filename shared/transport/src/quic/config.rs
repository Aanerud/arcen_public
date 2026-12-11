// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Transport-config helpers and connection parameter bundles.
//!
//! Callers remain in control of the actual `quinn::ServerConfig` /
//! `quinn::ClientConfig` (and therefore of the underlying rustls
//! `ServerConfig`/`ClientConfig`, certificate chains, and verifiers). This
//! module only offers a recommended `quinn::TransportConfig` helper that
//! configures the stream/datagram limits this adapter requires; callers
//! apply it to their own configs.

use std::sync::Arc;
use std::time::Duration;

use quinn::{AckFrequencyConfig, VarInt};

use crate::BoundedTransportPolicy;

use super::monitor::MAX_MONITOR_STREAMS_PER_CONNECTION;

// ---------------------------------------------------------------------------
// Tunable constants — all values here are starting points; operators and
// integration tests should validate against their own network profiles and
// adjust via the per-endpoint override hooks before locking in production.
// ---------------------------------------------------------------------------

/// Conservative initial MTU for Arcen QUIC endpoints.
///
/// RFC 9312 §4.10 notes that networks often prefer dropping oversize packets
/// over performing lower-layer fragmentation; fragmentation is a bottleneck
/// when it occurs silently. 1200 bytes is the RFC 9000 minimum MTU and works
/// across virtually all production paths including NAT-heavy enterprise and
/// mobile networks. The compatibility profile keeps this fixed rather than
/// probing above the path's known-safe floor.
///
/// **Do not raise without confirming your production network path.**
pub(super) const ARCEN_QUIC_INITIAL_MTU: u16 = 1200;

/// Minimum MTU floor used by Arcen QUIC endpoints.
///
/// Matches `ARCEN_QUIC_INITIAL_MTU`.
pub(super) const ARCEN_QUIC_MIN_MTU: u16 = 1200;

/// Largest UDP payload path MTU discovery may probe for, when enabled
/// ([`MtuDiscovery`]): a 1500-byte Ethernet MTU less IPv6 and UDP headers,
/// so a probe never needs fragmentation on an ordinary LAN.
pub const ARCEN_QUIC_MTU_UPPER_BOUND: u16 = 1452;

/// How often a connection re-probes for a larger MTU after a search ended.
pub(super) const ARCEN_QUIC_MTU_REPROBE_INTERVAL: Duration = Duration::from_secs(600);

/// How long a connection stays at the 1200-byte floor after a black hole
/// (a burst of lost packets larger than the floor) before probing again.
pub(super) const ARCEN_QUIC_MTU_BLACK_HOLE_COOLDOWN: Duration = Duration::from_secs(60);

/// Idle timeout (milliseconds). 30 s is the Quinn default and matches common
/// UDP NAT binding lifetimes (enterprise NAT floor ~30 s). Range: 20–60 s.
pub(super) const ARCEN_QUIC_IDLE_TIMEOUT_MS: u32 = 30_000;

/// Keep-alive interval for attached/active sessions.
///
/// Sent while a session is actively attached to keep NAT mappings alive.
/// Must be shorter than `ARCEN_QUIC_IDLE_TIMEOUT_MS`. Range: 15–30 s.
pub(super) const ARCEN_QUIC_KEEPALIVE_SECS: u64 = 20;

/// Per-stream flow-control receive window (1 MiB).
///
/// Sufficient for a single burst of compressed video frames or a batch of
/// control messages. Range: 512 KiB – 2 MiB.
pub(super) const ARCEN_QUIC_STREAM_RECV_WINDOW: u32 = 1 << 20;

/// Connection-level flow-control receive window (16 MiB).
///
/// Sized for concurrent control + media streams at typical remote-desktop
/// bitrates. Range: 8 – 64 MiB.
pub(super) const ARCEN_QUIC_CONN_RECV_WINDOW: u32 = 16 << 20;

/// Connection-level send window (16 MiB).
///
/// Symmetric with `ARCEN_QUIC_CONN_RECV_WINDOW`. Range: 8 – 64 MiB.
pub(super) const ARCEN_QUIC_CONN_SEND_WINDOW: u64 = (16 << 20) as u64;

/// Datagram send/receive buffer size (2 MiB).
///
/// Floor for H.264/audio datagram burst buffering. The actual value passed to
/// `recommended_transport_config` is `max(policy-computed, this constant)`.
/// Range: 1 – 8 MiB.
pub(super) const ARCEN_QUIC_DATAGRAM_BUFFER_BYTES: usize = 2 * 1024 * 1024;

/// Maximum pending unauthenticated direct QUIC attempts.
pub(super) const ARCEN_QUIC_DIRECT_MAX_INCOMING: usize = 64;
/// Per-attempt pre-accept buffering before product authentication.
pub(super) const ARCEN_QUIC_DIRECT_INCOMING_BUFFER_BYTES: u64 = 16 * 1024;
/// Aggregate pre-accept buffering for all unauthenticated attempts.
pub(super) const ARCEN_QUIC_DIRECT_INCOMING_BUFFER_TOTAL_BYTES: u64 = 512 * 1024;

/// Which QUIC congestion controller paces a connection's sender.
///
/// Cubic, Quinn's default, reads every loss as congestion. On Wi-Fi, cellular
/// and VPN paths that carry a random loss floor of a few tenths of a percent
/// that caps the window far below the path: at 0.3% loss and 32 ms RTT with
/// 1200-byte packets, about 7 Mbps for the whole session. BBR models the
/// bottleneck from delivery rate and RTT instead, so random loss does not
/// collapse the window.
///
/// BBR ignores loss entirely, which is its weakness: against a
/// shallow-buffered bottleneck slower than the video it overshoots to about
/// twice the link rate and loses half its packets.
///
/// BBR is the default. `bbr-guarded` ([`super::LossGuardedBbrConfig`]) is
/// opt-in: BBR under a loss-bounded window ceiling that only engages after
/// two round trips in a row lose more than 5 %. Measured on the Deck's real
/// Wi-Fi + VPN link against a Linux Pier (Speed, full-screen motion, three
/// alternating runs per case): equal to every controller on a clean path
/// (frame age p50 ≈ 19 ms); under 1 % random loss it keeps BBR's 16 Mbit/s
/// and ~19 ms where Cubic falls to 6 Mbit/s and ~675 ms; at a
/// shallow-buffered 8 Mbit/s bottleneck it cuts BBR's 54 % loss and 1.36 s
/// frame age (p95 1.89 s) to 12 % and 0.77 s (p95 1.06 s) (Cubic: 0.1 %,
/// ~0.66 s). It stays opt-in until it has field use. Earlier, on a VPN path with
/// a few tenths of a percent of random loss, BBR gave two displays 2.5-3x the
/// bitrate at half the video age of Cubic. Quinn labels its BBR experimental;
/// `ARCEN_QUIC_CONGESTION` selects `bbr`, `cubic` or `newreno` (the RFC 9002
/// reference controller, kept for comparisons) instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CongestionControl {
    /// Loss-based (Quinn's own default).
    Cubic,
    /// Model-based: bottleneck bandwidth and round-trip propagation time.
    #[default]
    Bbr,
    /// Loss-based RFC 9002 reference controller.
    NewReno,
    /// BBR under Arcen's loss-bounded window ceiling
    /// ([`super::LossGuardedBbrConfig`]). Opt-in (`bbr-guarded`).
    BbrGuarded,
}

impl CongestionControl {
    /// Environment override read by [`Self::from_env`].
    pub const ENV: &'static str = "ARCEN_QUIC_CONGESTION";

    /// Parses `cubic`, `bbr`, `newreno` or `bbr-guarded`, case-insensitively.
    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "cubic" => Some(Self::Cubic),
            "bbr" => Some(Self::Bbr),
            "newreno" => Some(Self::NewReno),
            "bbr-guarded" => Some(Self::BbrGuarded),
            _ => None,
        }
    }

    /// The operator's choice from [`Self::ENV`]; an unknown value keeps the
    /// default rather than guessing.
    #[must_use]
    pub fn from_env() -> Self {
        std::env::var(Self::ENV)
            .ok()
            .and_then(|value| Self::from_token(&value))
            .unwrap_or_default()
    }

    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Cubic => "cubic",
            Self::Bbr => "bbr",
            Self::NewReno => "newreno",
            Self::BbrGuarded => "bbr-guarded",
        }
    }

    /// Installs this controller on a transport config.
    pub fn apply(self, config: &mut quinn::TransportConfig) {
        match self {
            Self::Cubic => {
                config.congestion_controller_factory(Arc::new(
                    quinn::congestion::CubicConfig::default(),
                ));
            }
            Self::Bbr => {
                config.congestion_controller_factory(Arc::new(
                    quinn::congestion::BbrConfig::default(),
                ));
            }
            Self::NewReno => {
                config.congestion_controller_factory(Arc::new(
                    quinn::congestion::NewRenoConfig::default(),
                ));
            }
            Self::BbrGuarded => {
                config.congestion_controller_factory(Arc::new(
                    super::LossGuardedBbrConfig::default(),
                ));
            }
        }
    }
}

/// Whether a connection searches for a path MTU above the 1200-byte floor.
///
/// `ARCEN_QUIC_MTU_DISCOVERY=on` enables Quinn's packetization-layer path MTU
/// discovery (RFC 8899 DPLPMTUD): after the handshake it sends padded probe
/// packets up to [`ARCEN_QUIC_MTU_UPPER_BOUND`] bytes and adopts the largest
/// one the peer acknowledges. Probes are not data: a lost probe, including one
/// the local stack refuses because the interface MTU is smaller (a 1280-byte
/// `IPsec` tunnel), only narrows the search. If packets larger than the floor
/// are later lost in a burst (a black hole: the path shrank), the connection
/// falls back to 1200 bytes and probes again after
/// [`ARCEN_QUIC_MTU_BLACK_HOLE_COOLDOWN`]. Quinn only enables it on sockets
/// that set the don't-fragment bit.
///
/// Off by default, on evidence. Measured from a Linux Pier to a Deck behind
/// a 1280-byte `IPsec` VPN (Speed, full-screen motion, three alternating runs
/// each way), the tunnel fragmented oversize packets instead of dropping
/// them, so a 1452-byte probe was acknowledged; at full rate the fragmented
/// packets were then lost in bursts (130-1,000 packets per episode) until
/// black-hole detection returned the connection to 1200 bytes, and the
/// search repeated after every cooldown. A larger MTU never lasted beyond
/// one 2-second sample, and goodput fell by about 6 %. Turn it on only for paths that drop,
/// rather than fragment, oversize packets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MtuDiscovery {
    /// Fixed 1200-byte packets.
    #[default]
    Off,
    /// Probe up to [`ARCEN_QUIC_MTU_UPPER_BOUND`] with black-hole fallback.
    On,
}

impl MtuDiscovery {
    /// Environment switch read by [`Self::from_env`].
    pub const ENV: &'static str = "ARCEN_QUIC_MTU_DISCOVERY";

    /// Parses `on`/`off` (also `1`/`0`, `true`/`false`), case-insensitively.
    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "on" | "1" | "true" => Some(Self::On),
            "off" | "0" | "false" => Some(Self::Off),
            _ => None,
        }
    }

    /// The operator's choice from [`Self::ENV`]; an unknown value keeps the
    /// default.
    #[must_use]
    pub fn from_env() -> Self {
        std::env::var(Self::ENV)
            .ok()
            .and_then(|value| Self::from_token(&value))
            .unwrap_or_default()
    }

    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
        }
    }

    /// Installs this choice on a transport config. The initial and minimum
    /// MTU stay at the 1200-byte floor either way.
    pub fn apply(self, config: &mut quinn::TransportConfig) {
        config.initial_mtu(ARCEN_QUIC_INITIAL_MTU);
        config.min_mtu(ARCEN_QUIC_MIN_MTU);
        config.mtu_discovery_config(match self {
            Self::Off => None,
            Self::On => {
                let mut discovery = quinn::MtuDiscoveryConfig::default();
                discovery
                    .upper_bound(ARCEN_QUIC_MTU_UPPER_BOUND)
                    .interval(ARCEN_QUIC_MTU_REPROBE_INTERVAL)
                    .black_hole_cooldown(ARCEN_QUIC_MTU_BLACK_HOLE_COOLDOWN);
                Some(discovery)
            }
        });
    }
}

/// Builds a `quinn::TransportConfig` compatible with this adapter's stream
/// and datagram usage.
///
/// ## Configured parameters
///
/// | Parameter | Value | Notes |
/// |-----------|-------|-------|
/// | Congestion | BBR ([`CongestionControl`]) | `ARCEN_QUIC_CONGESTION` overrides (`bbr-guarded` adds a loss ceiling); see the enum |
/// | Concurrent bidi streams | 1 | Direct product carrier or advanced handshake |
/// | Concurrent uni streams | 1 | Advanced adapter's single persistent stream |
/// | Idle timeout | 30 s | Matches NAT floor; tune 20–60 s |
/// | Keep-alive | 20 s | Must be < idle timeout; tune 15–30 s |
/// | Initial MTU | 1200 | RFC 9000 minimum |
/// | Min MTU | 1200 | Floor; never fragment below |
/// | MTU discovery | off ([`MtuDiscovery`]) | `ARCEN_QUIC_MTU_DISCOVERY=on` probes up to 1452 with black-hole fallback |
/// | Datagram buffers | max(policy, 2 MiB) send + recv | Prevent media burst drops |
/// | Stream recv window | 1 MiB | Per-stream flow control |
/// | Conn recv/send window | 16 MiB | Connection-level flow control |
/// | Send fairness | true | Prevent per-stream HOL under mux |
/// | Segmentation offload | true | Reduces send-path CPU on supported NICs |
/// | ACK frequency | threshold=0, `max_delay=5ms` | Immediate per-packet ACK on LAN; gives CUBIC finer RTT samples, reducing burst delivery from CWND expansion |
///
/// Callers may further customize the returned config (e.g. swap in BBR,
/// adjust window sizes for BDP, or enable `ack_frequency_config`) before
/// attaching it to their `quinn::ServerConfig`/`quinn::ClientConfig`.
///
/// This is the **live** config used by both the direct product carrier and
/// the advanced `QuicPeer` adapter today; its concurrent unidirectional
/// stream limit stays at 1, matching the advanced adapter's single
/// persistent stream. It is unaffected by the additive direct-monitor
/// stream foundation ("Carrier B", not yet product-selected; see
/// [`super::monitor`]) — see [`monitor_carrier_transport_config`] for the
/// separate, test-only config that raises this limit.
///
/// ## Runtime policy (caller responsibility)
///
/// - If `Connection::max_datagram_size()` returns `None`: disable datagrams
///   for that connection and route all traffic over reliable streams.
/// - On repeated `SendDatagramError::TooLarge`: clamp payload size.
/// - On repeated `UnsupportedByPeer`/`Disabled`: pin to streams-only.
///
/// ## Multiple connections for `QoS`
///
/// QUIC stream IDs are inside encryption; the network cannot differentiate
/// stream classes (RFC 9308 §4.1). If control/input traffic and media frames
/// need different DSCP or network treatment, place them on **separate QUIC
/// connections** — each with its own `TransportConfig` and `QoS` marking.
#[must_use]
pub fn recommended_transport_config(policy: &BoundedTransportPolicy) -> quinn::TransportConfig {
    let mut config = quinn::TransportConfig::default();
    CongestionControl::from_env().apply(&mut config);

    // Stream concurrency: one bidi for either the direct product carrier or
    // the advanced binding handshake, plus the advanced `QuicPeer` adapter's
    // exactly one persistent uni stream per direction. This is the config of
    // today's single-stream product carrier; it intentionally does not raise
    // the uni-stream limit for the additive, not-yet-product-selected
    // direct-monitor stream foundation — see
    // `monitor_carrier_transport_config` for that separate, unwired,
    // test-only config. The lane carrier uses `lane_transport_config`, which
    // grants the contract-derived counts; it replaces this one when a product
    // switches to `LaneConnection`, so no endpoint grants streams that nothing
    // accepts.
    config.max_concurrent_bidi_streams(VarInt::from_u32(1));
    config.max_concurrent_uni_streams(VarInt::from_u32(1));

    // Flow-control windows sized for typical remote-desktop BDP.
    config.stream_receive_window(VarInt::from_u32(ARCEN_QUIC_STREAM_RECV_WINDOW));
    config.receive_window(VarInt::from_u32(ARCEN_QUIC_CONN_RECV_WINDOW));
    config.send_window(ARCEN_QUIC_CONN_SEND_WINDOW);

    // Per-stream fairness prevents a high-rate media stream from starving
    // control or input streams under congestion.
    config.send_fairness(true);

    // NAT survival: keep-alive shorter than idle timeout.
    config.keep_alive_interval(Some(Duration::from_secs(ARCEN_QUIC_KEEPALIVE_SECS)));
    // 30_000 ms always fits VarInt, so this never panics.
    config.max_idle_timeout(Some(quinn::IdleTimeout::from(VarInt::from_u32(
        ARCEN_QUIC_IDLE_TIMEOUT_MS,
    ))));

    // Packets start, and by default stay, at the QUIC minimum; see
    // `MtuDiscovery` for the opt-in search above it.
    MtuDiscovery::from_env().apply(&mut config);

    // Datagram buffers: floor at 2 MiB to absorb H.264/audio frame bursts.
    let datagram_buffer = policy
        .max_datagram_payload_bytes
        .saturating_mul(64)
        .max(policy.max_datagram_payload_bytes)
        .max(ARCEN_QUIC_DATAGRAM_BUFFER_BYTES);
    config.datagram_receive_buffer_size(Some(datagram_buffer));
    config.datagram_send_buffer_size(datagram_buffer);

    // Reduce send-path CPU on NICs with GSO support; no-op on unsupported.
    // `ARCEN_QUIC_SEGMENTATION_OFFLOAD=on|off` overrides (lab A/B knob); a
    // Windows Deck's lane carrier turns it off (`lane_transport_config`).
    config.enable_segmentation_offload(segmentation_offload_choice(
        std::env::var("ARCEN_QUIC_SEGMENTATION_OFFLOAD")
            .ok()
            .as_deref(),
        true,
    ));

    // ACK frequency: request the peer ACK every packet immediately (threshold
    // = 0) with a 5ms max delay. At ~33ms LAN RTT the default 25ms max_ack_delay
    // means the sender's CUBIC pacer operates with coarse ~58ms feedback, which
    // can produce 5–7 frame bursts when the CWND expands after a pause. Tighter
    // ACK cadence gives CUBIC ~38ms feedback, smoothing CWND growth and reducing
    // burst arrivals. Both endpoints must negotiate this extension; Quinn skips
    // the IMMEDIATE_ACK frame if the peer does not advertise support.
    let mut ack_freq = AckFrequencyConfig::default();
    ack_freq
        .ack_eliciting_threshold(VarInt::from_u32(0))
        .max_ack_delay(Some(Duration::from_millis(5)));
    config.ack_frequency_config(Some(ack_freq));

    config
}

/// Whether QUIC sends may use segmentation offload (GSO/USO): the
/// `ARCEN_QUIC_SEGMENTATION_OFFLOAD` override (`on|1|true`, `off|0|false`)
/// when it is one of those, else `default`.
fn segmentation_offload_choice(override_token: Option<&str>, default: bool) -> bool {
    match override_token.map(|token| token.trim().to_ascii_lowercase()) {
        Some(token) if matches!(token.as_str(), "on" | "1" | "true") => true,
        Some(token) if matches!(token.as_str(), "off" | "0" | "false") => false,
        _ => default,
    }
}

/// The segmentation-offload default for one end of a lane carrier.
///
/// Off for a Deck on Windows: Windows UDP segmentation offload hands the NIC
/// driver one large datagram to split, and a driver that mis-splits it loses
/// every segment silently (measured on a Windows Deck behind the virtio
/// `NetKVM` adapter: 915 of its first 1538 packets lost, and a sign-in
/// response two packets long never arrived; with offload off, none lost;
/// `virtio-win/kvm-guest-drivers-windows#1525`). A Deck sends little, so the
/// offload saves it nothing worth that risk. Pier and other platforms keep it.
#[must_use]
pub(crate) const fn segmentation_offload_default(
    local: arcen_protocol::lanes::LaneEndpoint,
    windows: bool,
) -> bool {
    !(windows && matches!(local, arcen_protocol::lanes::LaneEndpoint::Deck))
}

/// Smallest send window [`interactive_send_window`] returns.
///
/// This is only the bootstrap floor. Once a path has a congestion window, the
/// returned window is always at least that cwnd plus one burst, so growth is
/// not app-limited; on slow links it avoids the fixed 256 KiB latency floor.
pub const ARCEN_QUIC_INTERACTIVE_MIN_SEND_WINDOW: u64 = 96 * 1024;
/// Extra burst above cwnd so the sender can keep probing without accepting
/// seconds of video into QUIC.
const ARCEN_QUIC_INTERACTIVE_BURST_BYTES: u64 = 32 * 1024;
/// Largest send window [`interactive_send_window`] returns.
pub const ARCEN_QUIC_INTERACTIVE_MAX_SEND_WINDOW: u64 = 4 * 1024 * 1024;

/// A send window that keeps interactive media from queueing inside QUIC.
///
/// The connection send window bounds bytes accepted from the application and
/// not yet acknowledged — in flight *plus* waiting behind the congestion
/// window. At the default 16 MiB, and with a 1 MiB stream window, a sender on
/// a 4 Mbit/s path could accept two seconds of video the network could not
/// carry. The application saw every write complete at once and could neither
/// prioritise audio nor drop a stale picture: measured on a WAN session,
/// frames arrived 2.2 s late with a 36 ms RTT, and 13 s late under motion.
///
/// Sized from the live congestion window instead: at least cwnd plus a small
/// burst, and otherwise 1.5x cwnd, capped. Anything beyond that waits in the
/// application, where the host decides what is worth sending. Pure, so every
/// host applies the same rule.
#[must_use]
pub fn interactive_send_window(congestion_window: u64) -> u64 {
    let cwnd_plus_burst = congestion_window.saturating_add(ARCEN_QUIC_INTERACTIVE_BURST_BYTES);
    let one_and_half = congestion_window.saturating_add(congestion_window / 2);
    cwnd_plus_burst.max(one_and_half).clamp(
        ARCEN_QUIC_INTERACTIVE_MIN_SEND_WINDOW,
        ARCEN_QUIC_INTERACTIVE_MAX_SEND_WINDOW,
    )
}

/// How often [`keep_send_window_interactive`] follows the congestion window.
pub const SEND_WINDOW_RESIZE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Keeps `connection`'s send window at [`interactive_send_window`] of its live
/// congestion window until the connection closes.
///
/// Without it a connection keeps quinn's 16 MiB default, and on a link slower
/// than the video, seconds of pictures wait inside QUIC where nothing can
/// overtake them: measured on the Linux lab under a 3 Mbit/s bottleneck,
/// frames 3.7 s old with the path's RTT still 44 ms, and audio and input
/// feeling it too, because a priority stream only wins over bytes QUIC has not
/// yet accepted. Every Pier and Deck runs this for its session connection
/// through [`super::LaneConnection::keep_send_window_interactive`], which
/// ends it with the lane runtime. Called directly, it holds a strong handle
/// and so keeps `connection` open until something else closes it.
pub async fn keep_send_window_interactive(connection: quinn::Connection) {
    let mut tick = tokio::time::interval(SEND_WINDOW_RESIZE_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if connection.close_reason().is_some() {
            return;
        }
        let cwnd = connection.stats().path.cwnd;
        connection.set_send_window(interactive_send_window(cwnd));
    }
}

/// Wraps a `quinn::TransportConfig` for callers that want the recommended
/// defaults as an `Arc` ready for `ServerConfig::transport_config`/
/// `ClientConfig::transport_config`.
#[must_use]
pub fn recommended_transport_config_arc(
    policy: &BoundedTransportPolicy,
) -> Arc<quinn::TransportConfig> {
    Arc::new(recommended_transport_config(policy))
}

/// Transport config for the lane carrier ([`super::LaneConnection`]):
/// [`recommended_transport_config`] with the concurrent-stream limits
/// `local` grants its peer under ADR 0014 —
/// [`crate::lanes::PIER_LANE_STREAM_LIMITS`] (4 bidi, 2 uni) on a Pier and
/// [`crate::lanes::DECK_LANE_STREAM_LIMITS`] (0 bidi, 4 uni: video, audio, refine and one replacement) on a Deck: the
/// lanes the peer opens plus one replacement stream of headroom per shape.
///
/// Liveness is the lane carrier's own ([`crate::liveness`]): a keep-alive
/// every [`crate::liveness::LANE_KEEPALIVE_INTERVAL`] and an idle timeout of
/// [`crate::liveness::LANE_IDLE_TIMEOUT`], so a Deck that vanished without
/// closing frees the Pier's session within seconds and a same-user
/// reattachment can prove it silent.
///
/// The lanes are streams only, so the carrier neither advertises nor buffers
/// QUIC DATAGRAM frames: a peer cannot fill a receive queue nothing reads,
/// before sign-in or after. The datagram-capable `QuicPeer` adapter keeps
/// [`recommended_transport_config`]'s buffers.
///
/// Every other parameter — flow-control windows, fairness, MTU, ACK
/// frequency — is unchanged, and the Pier still runs
/// [`keep_send_window_interactive`]. The per-stream receive window stays well
/// below the connection window, so one lane the application stops reading
/// (a stalled video decoder) cannot consume the connection's credit and
/// block the other lanes.
#[must_use]
pub fn lane_transport_config(
    policy: &BoundedTransportPolicy,
    local: arcen_protocol::lanes::LaneEndpoint,
) -> quinn::TransportConfig {
    let limits = crate::lanes::LaneStreamLimits::granted_by(local);
    let mut config = recommended_transport_config(policy);
    config.max_concurrent_bidi_streams(VarInt::from_u32(limits.max_concurrent_bidi_streams));
    config.max_concurrent_uni_streams(VarInt::from_u32(limits.max_concurrent_uni_streams));
    config.keep_alive_interval(Some(crate::liveness::LANE_KEEPALIVE_INTERVAL));
    config.max_idle_timeout(Some(lane_idle_timeout()));
    config.datagram_receive_buffer_size(None);
    config.datagram_send_buffer_size(0);
    config.enable_segmentation_offload(segmentation_offload_choice(
        std::env::var("ARCEN_QUIC_SEGMENTATION_OFFLOAD")
            .ok()
            .as_deref(),
        segmentation_offload_default(local, cfg!(windows)),
    ));
    config
}

fn lane_idle_timeout() -> quinn::IdleTimeout {
    let millis = u32::try_from(crate::liveness::LANE_IDLE_TIMEOUT.as_millis()).unwrap_or(u32::MAX);
    quinn::IdleTimeout::from(VarInt::from_u32(millis))
}

/// `Arc`-wraps [`lane_transport_config`].
#[must_use]
pub fn lane_transport_config_arc(
    policy: &BoundedTransportPolicy,
    local: arcen_protocol::lanes::LaneEndpoint,
) -> Arc<quinn::TransportConfig> {
    Arc::new(lane_transport_config(policy, local))
}

/// Returns [`recommended_transport_config`] with its concurrent
/// unidirectional stream limit raised to the exact
/// [`MAX_MONITOR_STREAMS_PER_CONNECTION`] (4) the additive direct-monitor
/// stream foundation ("Carrier B", not yet product-selected; see
/// [`super::monitor`]) needs for its 1-4 monitor topology bound.
///
/// **This is not part of any live product transport config.** No product
/// server/client construction path calls this function; it exists solely so
/// the `tests/quic_monitor_stream.rs` loopback suite can open up to four
/// concurrent server-to-Deck monitor streams end to end. The direct product
/// carrier and the advanced `QuicPeer` adapter must keep using
/// [`recommended_transport_config`] unchanged, at its existing
/// `max_concurrent_uni_streams = 1`, until a reviewed product decision wires
/// Carrier B into an actual server/client config.
#[must_use]
pub fn monitor_carrier_transport_config(policy: &BoundedTransportPolicy) -> quinn::TransportConfig {
    let mut config = recommended_transport_config(policy);
    let max_uni_streams = u32::try_from(MAX_MONITOR_STREAMS_PER_CONNECTION).unwrap_or(u32::MAX);
    config.max_concurrent_uni_streams(VarInt::from_u32(max_uni_streams));
    config
}

/// `Arc`-wraps [`monitor_carrier_transport_config`] for the same test-only
/// `ServerConfig`/`ClientConfig::transport_config` convenience
/// [`recommended_transport_config_arc`] offers for the live config. See
/// [`monitor_carrier_transport_config`]'s doc for why this must never be
/// wired into product code.
#[must_use]
pub fn monitor_carrier_transport_config_arc(
    policy: &BoundedTransportPolicy,
) -> Arc<quinn::TransportConfig> {
    Arc::new(monitor_carrier_transport_config(policy))
}

/// Applies strict limits before product authentication accepts a direct
/// session.
pub fn apply_direct_server_limits(config: &mut quinn::ServerConfig) {
    config.max_incoming(ARCEN_QUIC_DIRECT_MAX_INCOMING);
    config.incoming_buffer_size(ARCEN_QUIC_DIRECT_INCOMING_BUFFER_BYTES);
    config.incoming_buffer_size_total(ARCEN_QUIC_DIRECT_INCOMING_BUFFER_TOTAL_BYTES);
}

/// Compatibility alias for the refusal-only migration scaffold.
pub fn apply_migration_stub_server_limits(config: &mut quinn::ServerConfig) {
    apply_direct_server_limits(config);
}

#[cfg(test)]
mod interactive_window_tests {
    use super::{
        ARCEN_QUIC_INTERACTIVE_MAX_SEND_WINDOW, ARCEN_QUIC_INTERACTIVE_MIN_SEND_WINDOW,
        interactive_send_window,
    };

    #[test]
    fn the_interactive_window_follows_the_path_within_bounds() {
        assert_eq!(
            interactive_send_window(0),
            ARCEN_QUIC_INTERACTIVE_MIN_SEND_WINDOW
        );
        assert_eq!(
            interactive_send_window(12_000),
            ARCEN_QUIC_INTERACTIVE_MIN_SEND_WINDOW
        );
        assert!(
            interactive_send_window(80_000) >= 80_000 + super::ARCEN_QUIC_INTERACTIVE_BURST_BYTES
        );
        assert_eq!(interactive_send_window(1_000_000), 1_500_000);
        assert_eq!(
            interactive_send_window(u64::MAX),
            ARCEN_QUIC_INTERACTIVE_MAX_SEND_WINDOW
        );
    }

    #[test]
    fn open_vpn_target_is_not_app_limited_by_the_floor() {
        const OPEN_TARGET_BPS: u64 = 9_150_000;
        const RTT_MS: u64 = 42;
        let bdp_bytes = OPEN_TARGET_BPS * RTT_MS / 1_000 / 8;
        let needed_window = bdp_bytes + bdp_bytes / 2;
        assert!(
            interactive_send_window(0) >= needed_window,
            "window {} is below 1.5x BDP {needed_window}",
            interactive_send_window(0)
        );
        assert!(
            interactive_send_window(bdp_bytes) >= needed_window,
            "cwnd-following window app-limits the open path"
        );
    }
}

#[cfg(test)]
mod lane_window_tests {
    use super::{ARCEN_QUIC_CONN_RECV_WINDOW, ARCEN_QUIC_STREAM_RECV_WINDOW};
    use crate::lanes::{DECK_LANE_STREAM_LIMITS, PIER_LANE_STREAM_LIMITS};

    #[test]
    fn stalled_lanes_cannot_exhaust_the_connection_receive_window() {
        // Every lane a peer may open, all stalled at a full stream window,
        // still leaves at least half the connection window for the others.
        for limits in [PIER_LANE_STREAM_LIMITS, DECK_LANE_STREAM_LIMITS] {
            let streams =
                u64::from(limits.max_concurrent_bidi_streams + limits.max_concurrent_uni_streams);
            let stalled = streams * u64::from(ARCEN_QUIC_STREAM_RECV_WINDOW);
            assert!(
                stalled * 2 <= u64::from(ARCEN_QUIC_CONN_RECV_WINDOW),
                "{limits:?}"
            );
        }
    }
}

#[cfg(test)]
mod segmentation_offload_tests {
    use super::{segmentation_offload_choice, segmentation_offload_default};
    use arcen_protocol::lanes::LaneEndpoint;

    #[test]
    fn a_windows_deck_sends_without_segmentation_offload() {
        assert!(!segmentation_offload_default(LaneEndpoint::Deck, true));
        assert!(segmentation_offload_default(LaneEndpoint::Pier, true));
        assert!(segmentation_offload_default(LaneEndpoint::Deck, false));
        assert!(segmentation_offload_default(LaneEndpoint::Pier, false));
    }

    #[test]
    fn the_override_wins_only_with_a_known_token() {
        assert!(segmentation_offload_choice(Some(" ON "), false));
        assert!(!segmentation_offload_choice(Some("0"), true));
        assert!(segmentation_offload_choice(Some("auto"), true));
        assert!(!segmentation_offload_choice(None, false));
    }
}

#[cfg(test)]
mod mtu_discovery_tests {
    use super::MtuDiscovery;

    #[test]
    fn mtu_discovery_is_off_unless_switched_on() {
        assert_eq!(MtuDiscovery::default(), MtuDiscovery::Off);
        assert_eq!(MtuDiscovery::from_token(" ON "), Some(MtuDiscovery::On));
        assert_eq!(MtuDiscovery::from_token("0"), Some(MtuDiscovery::Off));
        assert_eq!(MtuDiscovery::from_token("auto"), None);
        for choice in [MtuDiscovery::Off, MtuDiscovery::On] {
            assert_eq!(MtuDiscovery::from_token(choice.token()), Some(choice));
        }
    }
}

#[cfg(test)]
mod congestion_control_tests {
    use super::CongestionControl;

    #[test]
    fn congestion_control_tokens_are_exact_and_default_is_guarded_bbr() {
        assert_eq!(
            CongestionControl::from_token("bbr"),
            Some(CongestionControl::Bbr)
        );
        assert_eq!(
            CongestionControl::from_token(" BBR "),
            Some(CongestionControl::Bbr)
        );
        assert_eq!(
            CongestionControl::from_token("cubic"),
            Some(CongestionControl::Cubic)
        );
        assert_eq!(
            CongestionControl::from_token("NewReno"),
            Some(CongestionControl::NewReno)
        );
        assert_eq!(CongestionControl::from_token("reno"), None);
        assert_eq!(CongestionControl::default(), CongestionControl::Bbr);
        for control in [
            CongestionControl::Cubic,
            CongestionControl::Bbr,
            CongestionControl::NewReno,
            CongestionControl::BbrGuarded,
        ] {
            assert_eq!(
                CongestionControl::from_token(control.token()),
                Some(control)
            );
            control.apply(&mut quinn::TransportConfig::default());
        }
    }
}
