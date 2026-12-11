// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pure network snapshot and LAN/WAN classification contracts.

use std::error::Error;
use std::fmt::{Display, Formatter};
use std::net::IpAddr;

use serde::Serialize;

use crate::{FieldValue, LifecycleEventKind, StructuredFields};

/// Maximum schema-approved network identity length.
pub const MAX_NETWORK_IDENTITY_BYTES: usize = 64;
/// Minimum accepted interface MTU.
pub const MIN_NETWORK_MTU: u32 = 576;
/// Maximum accepted interface MTU, including Linux and Windows loopback.
pub const MAX_NETWORK_MTU: u32 = 65_536;

/// Active interface kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InterfaceKind {
    /// Wired Ethernet.
    Ethernet,
    /// Wi-Fi.
    Wifi,
    /// Cellular.
    Cellular,
    /// Virtual private network.
    Vpn,
    /// Local loopback.
    Loopback,
    /// Other or unknown interface.
    Other,
}

impl InterfaceKind {
    /// The token a network-path event reports.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Ethernet => "ethernet",
            Self::Wifi => "wifi",
            Self::Cellular => "cellular",
            Self::Vpn => "vpn",
            Self::Loopback => "loopback",
            Self::Other => "other",
        }
    }
}

/// Endpoint network scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkScope {
    /// Private, loopback, link-local, or unique-local addressing.
    Lan,
    /// Public addressing.
    Wan,
}

impl NetworkScope {
    /// The token a network-path event reports.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Lan => "lan",
            Self::Wan => "wan",
        }
    }
}

/// One network-path event of a Pier session and the snapshots it reports
/// (#633 F1). Each Pier reads its own adapter facts (sysfs and procfs on
/// Linux, IP Helper on Windows) into a [`NetworkSnapshot`]; the event and
/// its fields are built here once. No Wi-Fi identity or signal is ever
/// reported, and the address is never a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkPathChange<'a> {
    /// The session's path when it starts (`NETWORK_PATH_ACTIVE`).
    Active(&'a NetworkSnapshot),
    /// The path changed (`NETWORK_PATH_CHANGED`).
    Changed {
        /// The path before.
        old: &'a NetworkSnapshot,
        /// The path now.
        new: &'a NetworkSnapshot,
    },
    /// The path was lost (`NETWORK_PATH_LOST`).
    Lost(&'a NetworkSnapshot),
    /// A path came back after `gap_ms` without one
    /// (`NETWORK_PATH_RESTORED`): the fields of a lost path plus the gap.
    Restored {
        /// The path that came back.
        snapshot: &'a NetworkSnapshot,
        /// How long the session had no path.
        gap_ms: u64,
    },
}

impl NetworkPathChange<'_> {
    /// The lifecycle event this change is reported as.
    #[must_use]
    pub const fn kind(&self) -> LifecycleEventKind {
        match self {
            Self::Active(_) => LifecycleEventKind::NetworkPathActive,
            Self::Changed { .. } => LifecycleEventKind::NetworkPathChanged,
            Self::Lost(_) => LifecycleEventKind::NetworkPathLost,
            Self::Restored { .. } => LifecycleEventKind::NetworkPathRestored,
        }
    }

    /// The event's structured fields.
    #[must_use]
    pub fn fields(self) -> StructuredFields {
        let mut fields = StructuredFields::default();
        match self {
            Self::Active(snapshot) => {
                insert_token(
                    &mut fields,
                    "interface_kind",
                    snapshot.interface_kind.token(),
                );
                insert_token(&mut fields, "scope", snapshot.scope.token());
                insert_count(&mut fields, "link_mbps", snapshot.link_mbps);
                insert_count(&mut fields, "mtu", snapshot.mtu);
            }
            Self::Changed { old, new } => {
                insert_token(&mut fields, "old_kind", old.interface_kind.token());
                insert_token(&mut fields, "new_kind", new.interface_kind.token());
                insert_token(&mut fields, "reason_class", "adapter_snapshot_changed");
                insert_count(&mut fields, "old_mbps", old.link_mbps);
                insert_count(&mut fields, "new_mbps", new.link_mbps);
            }
            Self::Lost(snapshot) => {
                insert_token(
                    &mut fields,
                    "interface_kind",
                    snapshot.interface_kind.token(),
                );
            }
            Self::Restored { snapshot, gap_ms } => {
                insert_token(
                    &mut fields,
                    "interface_kind",
                    snapshot.interface_kind.token(),
                );
                let _ = fields.insert(
                    "gap_ms",
                    FieldValue::Integer(i64::try_from(gap_ms).unwrap_or(i64::MAX)),
                );
            }
        }
        fields
    }
}

fn insert_token(fields: &mut StructuredFields, key: &str, token: &'static str) {
    let _ = fields.insert(key, FieldValue::String(token.to_owned()));
}

fn insert_count(fields: &mut StructuredFields, key: &str, value: Option<u32>) {
    if let Some(value) = value {
        let _ = fields.insert(key, FieldValue::Integer(i64::from(value)));
    }
}

/// Validated network path snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NetworkSnapshot {
    /// Active interface kind.
    pub interface_kind: InterfaceKind,
    /// Negotiated or reported link rate.
    pub link_mbps: Option<u32>,
    /// Wi-Fi identity, when already permitted by the OS.
    pub ssid: Option<String>,
    /// Wi-Fi signal strength.
    pub rssi_dbm: Option<i32>,
    /// LAN or WAN endpoint scope.
    pub scope: NetworkScope,
    /// Interface MTU.
    pub mtu: Option<u32>,
}

impl NetworkSnapshot {
    /// Creates a bounded network snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error for zero rates, invalid MTUs or RSSI, unsafe identity
    /// text, or Wi-Fi-only facts attached to another interface kind.
    pub fn new(
        interface_kind: InterfaceKind,
        link_mbps: Option<u32>,
        ssid: Option<impl Into<String>>,
        rssi_dbm: Option<i32>,
        scope: NetworkScope,
        mtu: Option<u32>,
    ) -> Result<Self, NetworkValidationError> {
        if link_mbps == Some(0) {
            return Err(NetworkValidationError::InvalidLinkRate);
        }
        if mtu.is_some_and(|value| !(MIN_NETWORK_MTU..=MAX_NETWORK_MTU).contains(&value)) {
            return Err(NetworkValidationError::InvalidMtu);
        }
        if rssi_dbm.is_some_and(|value| !(-127..=0).contains(&value)) {
            return Err(NetworkValidationError::InvalidRssi);
        }
        let ssid = ssid.map(Into::into);
        if ssid.as_ref().is_some_and(|value| {
            value.is_empty()
                || value.len() > MAX_NETWORK_IDENTITY_BYTES
                || value.chars().any(char::is_control)
        }) {
            return Err(NetworkValidationError::InvalidIdentity);
        }
        if interface_kind != InterfaceKind::Wifi && (ssid.is_some() || rssi_dbm.is_some()) {
            return Err(NetworkValidationError::WifiFactsOnOtherInterface);
        }
        Ok(Self {
            interface_kind,
            link_mbps,
            ssid,
            rssi_dbm,
            scope,
            mtu,
        })
    }
}

/// Classifies a parsed endpoint address without probing or resolving.
#[must_use]
pub fn classify_ip(address: IpAddr) -> NetworkScope {
    match address {
        IpAddr::V4(address)
            if address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_unspecified() =>
        {
            NetworkScope::Lan
        }
        IpAddr::V6(address) => {
            let first = address.segments()[0];
            if address.is_loopback()
                || address.is_unspecified()
                || (first & 0xffc0) == 0xfe80
                || (first & 0xfe00) == 0xfc00
            {
                NetworkScope::Lan
            } else {
                NetworkScope::Wan
            }
        }
        IpAddr::V4(_) => NetworkScope::Wan,
    }
}

/// Parses and classifies an IP literal. Hostnames remain unavailable because
/// this pure contract never performs DNS.
#[must_use]
pub fn classify_ip_literal(value: &str) -> Option<NetworkScope> {
    value.parse().ok().map(classify_ip)
}

/// Invalid network snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkValidationError {
    /// Link rate was zero.
    InvalidLinkRate,
    /// MTU was outside the supported network range.
    InvalidMtu,
    /// RSSI was outside the dBm range.
    InvalidRssi,
    /// Identity was empty, oversized, or contained controls.
    InvalidIdentity,
    /// SSID or RSSI was attached to a non-Wi-Fi interface.
    WifiFactsOnOtherInterface,
}

impl Display for NetworkValidationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidLinkRate => "network link rate must be nonzero when available",
            Self::InvalidMtu => "network MTU is outside 576..=65536",
            Self::InvalidRssi => "network RSSI is outside -127..=0 dBm",
            Self::InvalidIdentity => "network identity is empty, oversized, or contains controls",
            Self::WifiFactsOnOtherInterface => {
                "Wi-Fi identity or RSSI was attached to another interface kind"
            }
        })
    }
}

impl Error for NetworkValidationError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(
        kind: InterfaceKind,
        mbps: Option<u32>,
        scope: NetworkScope,
        mtu: Option<u32>,
    ) -> NetworkSnapshot {
        NetworkSnapshot::new(kind, mbps, None::<String>, None, scope, mtu).unwrap()
    }

    fn fields(change: NetworkPathChange<'_>) -> Vec<(String, FieldValue)> {
        change
            .fields()
            .as_map()
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    fn text(value: &str) -> FieldValue {
        FieldValue::String(value.to_owned())
    }

    /// The exact field set of each network-path event, as both Piers
    /// reported it before (#633 F1): optional rates and MTU only when
    /// known, a lost path its kind only, a restored one its kind and the
    /// gap (saturated), never a Wi-Fi identity or signal.
    #[test]
    fn each_network_path_event_reports_exactly_its_fields() {
        let wifi = NetworkSnapshot::new(
            InterfaceKind::Wifi,
            Some(866),
            Some("lab"),
            Some(-50),
            NetworkScope::Lan,
            Some(1_500),
        )
        .unwrap();
        assert_eq!(
            fields(NetworkPathChange::Active(&wifi)),
            vec![
                ("interface_kind".to_owned(), text("wifi")),
                ("link_mbps".to_owned(), FieldValue::Integer(866)),
                ("mtu".to_owned(), FieldValue::Integer(1_500)),
                ("scope".to_owned(), text("lan")),
            ]
        );
        let bare = snapshot(InterfaceKind::Other, None, NetworkScope::Wan, None);
        assert_eq!(
            fields(NetworkPathChange::Active(&bare)),
            vec![
                ("interface_kind".to_owned(), text("other")),
                ("scope".to_owned(), text("wan")),
            ]
        );

        let ethernet = snapshot(
            InterfaceKind::Ethernet,
            Some(1_000),
            NetworkScope::Lan,
            Some(1_500),
        );
        assert_eq!(
            fields(NetworkPathChange::Changed {
                old: &wifi,
                new: &ethernet
            }),
            vec![
                ("new_kind".to_owned(), text("ethernet")),
                ("new_mbps".to_owned(), FieldValue::Integer(1_000)),
                ("old_kind".to_owned(), text("wifi")),
                ("old_mbps".to_owned(), FieldValue::Integer(866)),
                ("reason_class".to_owned(), text("adapter_snapshot_changed")),
            ]
        );
        assert_eq!(
            fields(NetworkPathChange::Changed {
                old: &bare,
                new: &bare
            }),
            vec![
                ("new_kind".to_owned(), text("other")),
                ("old_kind".to_owned(), text("other")),
                ("reason_class".to_owned(), text("adapter_snapshot_changed")),
            ]
        );

        let vpn = snapshot(
            InterfaceKind::Vpn,
            Some(500),
            NetworkScope::Wan,
            Some(1_400),
        );
        assert_eq!(
            fields(NetworkPathChange::Lost(&vpn)),
            vec![("interface_kind".to_owned(), text("vpn"))]
        );
        assert_eq!(
            fields(NetworkPathChange::Restored {
                snapshot: &ethernet,
                gap_ms: 4_200
            }),
            vec![
                ("gap_ms".to_owned(), FieldValue::Integer(4_200)),
                ("interface_kind".to_owned(), text("ethernet")),
            ]
        );
        assert_eq!(
            fields(NetworkPathChange::Restored {
                snapshot: &ethernet,
                gap_ms: u64::MAX
            })[0],
            ("gap_ms".to_owned(), FieldValue::Integer(i64::MAX))
        );
    }

    #[test]
    fn each_change_names_its_event_and_every_token_is_stable() {
        let lan = snapshot(InterfaceKind::Loopback, None, NetworkScope::Lan, None);
        assert_eq!(
            NetworkPathChange::Active(&lan).kind(),
            LifecycleEventKind::NetworkPathActive
        );
        assert_eq!(
            NetworkPathChange::Changed {
                old: &lan,
                new: &lan
            }
            .kind(),
            LifecycleEventKind::NetworkPathChanged
        );
        assert_eq!(
            NetworkPathChange::Lost(&lan).kind(),
            LifecycleEventKind::NetworkPathLost
        );
        assert_eq!(
            NetworkPathChange::Restored {
                snapshot: &lan,
                gap_ms: 0
            }
            .kind(),
            LifecycleEventKind::NetworkPathRestored
        );
        for kind in [
            InterfaceKind::Ethernet,
            InterfaceKind::Wifi,
            InterfaceKind::Cellular,
            InterfaceKind::Vpn,
            InterfaceKind::Loopback,
            InterfaceKind::Other,
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.token());
        }
        for scope in [NetworkScope::Lan, NetworkScope::Wan] {
            assert_eq!(serde_json::to_value(scope).unwrap(), scope.token());
        }
    }

    #[test]
    fn classifier_covers_ipv4_ipv6_and_unresolved_names() {
        assert_eq!(classify_ip_literal("192.168.1.10"), Some(NetworkScope::Lan));
        assert_eq!(classify_ip_literal("10.0.0.5"), Some(NetworkScope::Lan));
        assert_eq!(classify_ip_literal("169.254.1.1"), Some(NetworkScope::Lan));
        assert_eq!(classify_ip_literal("0.0.0.0"), Some(NetworkScope::Lan));
        assert_eq!(classify_ip_literal("8.8.8.8"), Some(NetworkScope::Wan));
        assert_eq!(classify_ip_literal("::1"), Some(NetworkScope::Lan));
        assert_eq!(classify_ip_literal("::"), Some(NetworkScope::Lan));
        assert_eq!(classify_ip_literal("fd00::1"), Some(NetworkScope::Lan));
        assert_eq!(
            classify_ip_literal("2001:4860:4860::8888"),
            Some(NetworkScope::Wan)
        );
        assert_eq!(classify_ip_literal("example.com"), None);
    }

    #[test]
    fn network_snapshot_enforces_bounds_and_interface_semantics() {
        assert!(
            NetworkSnapshot::new(
                InterfaceKind::Wifi,
                Some(866),
                Some("studio"),
                Some(-61),
                NetworkScope::Wan,
                Some(1_500),
            )
            .is_ok()
        );
        assert_eq!(
            NetworkSnapshot::new(
                InterfaceKind::Ethernet,
                Some(1_000),
                Some("not-wifi"),
                None,
                NetworkScope::Lan,
                Some(1_500),
            ),
            Err(NetworkValidationError::WifiFactsOnOtherInterface)
        );
        assert_eq!(
            NetworkSnapshot::new(
                InterfaceKind::Wifi,
                Some(0),
                None::<String>,
                None,
                NetworkScope::Lan,
                Some(1_500),
            ),
            Err(NetworkValidationError::InvalidLinkRate)
        );
        assert!(
            NetworkSnapshot::new(
                InterfaceKind::Loopback,
                None,
                None::<String>,
                None,
                NetworkScope::Lan,
                Some(MAX_NETWORK_MTU),
            )
            .is_ok()
        );
        assert_eq!(
            NetworkSnapshot::new(
                InterfaceKind::Loopback,
                None,
                None::<String>,
                None,
                NetworkScope::Lan,
                Some(MAX_NETWORK_MTU + 1),
            ),
            Err(NetworkValidationError::InvalidMtu)
        );
    }
}
