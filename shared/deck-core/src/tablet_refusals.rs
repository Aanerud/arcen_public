// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Native tablet refusals this Deck remembers (#461).
//!
//! A Pier that cannot read a tablet's pen refuses it on every connect, and
//! each time the Deck took the tablet from this computer, offered it, got it
//! back, and fell back to Tablet support. A refusal the Pier gives about the
//! tablet itself (its answer names the tablet's ids, as a Pier without a
//! reader for its pen does) is remembered for that host and Pier version: the
//! next connection keeps the tablet here and asks for Tablet support at once,
//! so the Pier reports the pen path that is really in use. The Deck asks
//! again when the Pier's version changes (an update may bring a reader),
//! when its own version changes (the refusal may have come from what this
//! Deck sent, such as a descriptor it read wrongly), and after
//! [`REMEMBERED_FOR`].
//!
//! A refusal that does not name the tablet (the host's own state, a
//! descriptor the Deck sent wrongly) and a Native tablet that ends during a
//! session are never remembered.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arcen_protocol::messages::{TabletModeMsg, TabletModeResultMsg};
use serde::{Deserialize, Serialize};

/// The file, in the Deck's configuration folder.
pub const REFUSALS_FILE: &str = "native-tablet-refusals.json";
/// How long a refusal is remembered when the Pier's version does not change.
pub const REMEMBERED_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Refusals kept at most, newest first.
const KEPT: usize = 16;
/// This Deck's version: a refusal holds only for the version that was refused.
pub const DECK_VERSION: &str = env!("CARGO_PKG_VERSION");

/// One remembered refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabletRefusal {
    /// The host as this Deck connects to it (`address:port`).
    pub host: String,
    /// The Pier's version from its hello.
    pub pier_version: String,
    /// This Deck's version when it was refused ([`DECK_VERSION`]); empty in
    /// a refusal saved before it was recorded, which then no longer holds.
    #[serde(default)]
    pub deck_version: String,
    pub vendor_id: u16,
    pub product_id: u16,
    /// The Pier's reason, for the Deck to show again.
    pub reason: String,
    /// When it was refused, in seconds since the Unix epoch.
    pub refused_at: u64,
}

impl TabletRefusal {
    /// The refusal `result` is, when it is one to remember: the Pier refused
    /// the Native tablet this connection offered (`vendor_id:product_id`) and
    /// named that tablet in its reason. `None` for any other result.
    #[must_use]
    pub fn from_result(
        result: &TabletModeResultMsg,
        host: &str,
        pier_version: &str,
        vendor_id: u16,
        product_id: u16,
        now: SystemTime,
    ) -> Option<Self> {
        let reason = result.reason.as_str();
        let names_the_tablet = reason
            .to_ascii_lowercase()
            .contains(&format!("{vendor_id:04x}:{product_id:04x}"));
        (result.requested == TabletModeMsg::UsbTabletBridge
            && !result.accepted
            && names_the_tablet
            && !pier_version.is_empty())
        .then(|| Self {
            host: host.to_owned(),
            pier_version: pier_version.to_owned(),
            deck_version: DECK_VERSION.to_owned(),
            vendor_id,
            product_id,
            reason: reason.to_owned(),
            refused_at: unix_seconds(now),
        })
    }

    fn same_device(&self, other: &Self) -> bool {
        self.host == other.host
            && self.vendor_id == other.vendor_id
            && self.product_id == other.product_id
    }
}

/// Every remembered refusal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabletRefusals {
    #[serde(default)]
    refusals: Vec<TabletRefusal>,
}

impl TabletRefusals {
    /// The refusals saved in `config` (the Deck's configuration folder).
    /// Nothing when there is no folder, no file, or the file cannot be read:
    /// the Deck then asks as before.
    #[must_use]
    pub fn load(config: Option<&Path>) -> Self {
        config
            .and_then(|folder| std::fs::read(folder.join(REFUSALS_FILE)).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Writes the refusals to `config`; nothing without a folder.
    ///
    /// # Errors
    ///
    /// The file could not be written.
    pub fn save(&self, config: Option<&Path>) -> std::io::Result<()> {
        let Some(folder) = config else {
            return Ok(());
        };
        std::fs::create_dir_all(folder)?;
        let path = folder.join(REFUSALS_FILE);
        let partial = folder.join(format!("{REFUSALS_FILE}.partial"));
        std::fs::write(&partial, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(partial, path)
    }

    /// The refusal that still holds for this tablet on `host` running
    /// `pier_version`, at `now`, given to this Deck version.
    #[must_use]
    pub fn find(
        &self,
        host: &str,
        pier_version: &str,
        vendor_id: u16,
        product_id: u16,
        now: SystemTime,
    ) -> Option<&TabletRefusal> {
        let now = unix_seconds(now);
        self.refusals.iter().find(|refusal| {
            refusal.host == host
                && refusal.pier_version == pier_version
                && refusal.deck_version == DECK_VERSION
                && refusal.vendor_id == vendor_id
                && refusal.product_id == product_id
                && now.saturating_sub(refusal.refused_at) < REMEMBERED_FOR.as_secs()
        })
    }

    /// Remembers `refusal` in place of an older one for the same tablet on
    /// the same host.
    pub fn remember(&mut self, refusal: TabletRefusal) {
        self.refusals.retain(|kept| !kept.same_device(&refusal));
        self.refusals.insert(0, refusal);
        self.refusals.truncate(KEPT);
    }

    /// Every remembered refusal, newest first.
    #[must_use]
    pub fn refusals(&self) -> &[TabletRefusal] {
        &self.refusals
    }
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_protocol::messages::TabletModeReason;

    const HOST: &str = "203.0.113.10:18444";

    fn refused(reason: &str) -> TabletModeResultMsg {
        TabletModeResultMsg {
            requested: TabletModeMsg::UsbTabletBridge,
            active: TabletModeMsg::DisabledMouseCompat,
            accepted: false,
            reason: TabletModeReason::try_from(reason.to_owned()).unwrap(),
            reconnect_required: true,
            ..TabletModeResultMsg::default()
        }
    }

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    /// The Pier's words in the customer's sessions (#461).
    const NO_READER: &str = "Native tablet (USB bridged) refused: this tablet (056a:0315) sends \
                             its pen in a vendor format this Pier has no reader for yet; use \
                             Tablet support. Use Tablet support instead.";

    #[test]
    fn only_a_refusal_that_names_the_offered_tablet_is_remembered() {
        let now = at(1_000_000);
        let remembered =
            TabletRefusal::from_result(&refused(NO_READER), HOST, "0.22.2", 0x056a, 0x0315, now)
                .unwrap();
        assert_eq!(remembered.reason, NO_READER);
        assert_eq!(remembered.refused_at, 1_000_000);
        // Another tablet, the host's own state, an accepted bridge, Tablet
        // support, and a Pier without a version are not.
        for (result, product_id, version) in [
            (refused(NO_READER), 0x0317, "0.22.2"),
            (
                refused(
                    "Native tablet (USB bridged) unavailable: this Windows desktop has no \
                     Windows Ink pen device. Use Tablet support instead.",
                ),
                0x0315,
                "0.22.2",
            ),
            (
                TabletModeResultMsg {
                    accepted: true,
                    active: TabletModeMsg::UsbTabletBridge,
                    ..refused(NO_READER)
                },
                0x0315,
                "0.22.2",
            ),
            (
                TabletModeResultMsg {
                    requested: TabletModeMsg::LocalTermination,
                    ..refused(NO_READER)
                },
                0x0315,
                "0.22.2",
            ),
            (refused(NO_READER), 0x0315, ""),
        ] {
            assert_eq!(
                TabletRefusal::from_result(&result, HOST, version, 0x056a, product_id, now),
                None,
                "{result:?} {product_id:04x} {version:?}"
            );
        }
    }

    #[test]
    fn a_refusal_holds_for_its_host_and_pier_version_for_a_week() {
        let mut refusals = TabletRefusals::default();
        let first =
            TabletRefusal::from_result(&refused(NO_READER), HOST, "0.22.2", 0x056a, 0x0315, at(0))
                .unwrap();
        refusals.remember(first);
        let week = REMEMBERED_FOR.as_secs();
        assert!(
            refusals
                .find(HOST, "0.22.2", 0x056a, 0x0315, at(week - 1))
                .is_some()
        );
        assert!(
            refusals
                .find(HOST, "0.22.2", 0x056a, 0x0315, at(week))
                .is_none()
        );
        // An updated Pier, another host, another tablet: asked again.
        assert!(
            refusals
                .find(HOST, "0.22.3", 0x056a, 0x0315, at(1))
                .is_none()
        );
        assert!(
            refusals
                .find("203.0.113.11:18444", "0.22.2", 0x056a, 0x0315, at(1))
                .is_none()
        );
        assert!(
            refusals
                .find(HOST, "0.22.2", 0x056a, 0x0317, at(1))
                .is_none()
        );
        // A newer refusal of the same tablet replaces the older one.
        let again =
            TabletRefusal::from_result(&refused(NO_READER), HOST, "0.22.3", 0x056a, 0x0315, at(5))
                .unwrap();
        refusals.remember(again);
        assert_eq!(refusals.refusals().len(), 1);
        assert!(
            refusals
                .find(HOST, "0.22.3", 0x056a, 0x0315, at(6))
                .is_some()
        );
    }

    /// #461 follow-up: a Deck update asks again, since the refusal may have
    /// come from what the older Deck sent; so does a refusal saved before
    /// the Deck's version was recorded.
    #[test]
    fn a_refusal_holds_only_for_the_deck_version_it_was_given_to() {
        let mut refusals = TabletRefusals::default();
        let mut older =
            TabletRefusal::from_result(&refused(NO_READER), HOST, "0.22.2", 0x056a, 0x0315, at(0))
                .unwrap();
        assert_eq!(older.deck_version, DECK_VERSION);
        "0.0.1".clone_into(&mut older.deck_version);
        refusals.remember(older);
        assert!(
            refusals
                .find(HOST, "0.22.2", 0x056a, 0x0315, at(1))
                .is_none()
        );
        let saved: TabletRefusals = serde_json::from_value(serde_json::json!({
            "refusals": [{
                "host": HOST,
                "pier_version": "0.22.2",
                "vendor_id": 0x056a,
                "product_id": 0x0315,
                "reason": NO_READER,
                "refused_at": 0
            }]
        }))
        .unwrap();
        assert_eq!(saved.refusals()[0].deck_version, "");
        assert!(saved.find(HOST, "0.22.2", 0x056a, 0x0315, at(1)).is_none());
    }

    #[test]
    fn refusals_survive_a_restart_and_a_bad_file_is_ignored() {
        let folder = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("arcen-tablet-refusals-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(
            TabletRefusals::load(Some(&folder)),
            TabletRefusals::default()
        );
        let mut refusals = TabletRefusals::default();
        for product_id in 0..20_u16 {
            refusals.remember(TabletRefusal {
                host: HOST.to_owned(),
                pier_version: "0.22.2".to_owned(),
                deck_version: DECK_VERSION.to_owned(),
                vendor_id: 0x056a,
                product_id,
                reason: format!("(056a:{product_id:04x})"),
                refused_at: 1,
            });
        }
        assert_eq!(refusals.refusals().len(), KEPT);
        refusals.save(Some(&folder)).unwrap();
        let loaded = TabletRefusals::load(Some(&folder));
        assert_eq!(loaded, refusals);
        assert_eq!(loaded.refusals()[0].product_id, 19);
        std::fs::write(folder.join(REFUSALS_FILE), b"{not json").unwrap();
        assert_eq!(
            TabletRefusals::load(Some(&folder)),
            TabletRefusals::default()
        );
        assert!(TabletRefusals::default().save(None).is_ok());
        let _ = std::fs::remove_dir_all(&folder);
    }
}
