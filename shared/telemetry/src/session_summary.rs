// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The compact per-session summary a Pier adds to `SESSION_END` and
//! `SESSION_INTERRUPTED`, so a log kept at `logging.level 0` still says who
//! connected with what and how the session went.
//!
//! Only counts, flags and bounded tokens: the Deck's platform and release
//! (from the build identity its `client_hello` advertises),
//! monitors asked for and served, how many committed-text messages arrived
//! (never their text), whether the Deck ever reported Caps Lock on, and the
//! worst health the session committed with its cause. No name, address or
//! typed content can reach these fields: a Deck's free-form strings are
//! reduced to a fixed token set or refused.

use crate::{FieldValue, HealthState, StructuredFields};

/// Longest Deck release string carried (`0.22.3`, `0.23.0-rc.1`).
const DECK_VERSION_MAX_LEN: usize = 32;

/// Deck products and the platform each runs on; any other product is
/// `other`.
const DECK_PRODUCTS: &[(&str, &str)] = &[
    ("arcen-deck-macos", "macos"),
    ("arcen-deck-windows", "windows"),
    ("arcen-deck-linux", "linux"),
];

/// The Deck's platform as a fixed token, from the product its build
/// identity names (`arcen-deck-macos` is `macos`, `arcen-deck-windows` is
/// `windows`), or `other` for any other product. `None` when the Deck did
/// not advertise a build identity.
#[must_use]
pub fn deck_platform_token(product: Option<&str>) -> Option<&'static str> {
    let product = product?;
    Some(
        DECK_PRODUCTS
            .iter()
            .find(|(name, _)| *name == product)
            .map_or("other", |(_, platform)| platform),
    )
}

/// The Deck's release, when it is a version string: at most 32 characters,
/// starting with a digit, of ASCII letters, digits, `.`, `-` and `+`.
/// Anything else is dropped rather than logged.
#[must_use]
pub fn deck_version_token(reported: Option<&str>) -> Option<String> {
    let reported = reported?;
    let valid = !reported.is_empty()
        && reported.len() <= DECK_VERSION_MAX_LEN
        && reported.starts_with(|first: char| first.is_ascii_digit())
        && reported
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || ".-+".contains(character));
    valid.then(|| reported.to_owned())
}

/// One session's summary. Each Pier fills what it knows; a field it cannot
/// tell stays `None` and is left out, never reported as zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSummary {
    /// [`deck_platform_token`] of the Deck's build identity.
    pub deck_platform: Option<&'static str>,
    /// [`deck_version_token`] of the Deck's build identity.
    pub deck_version: Option<String>,
    /// Monitors the Deck asked for: its multi-monitor request's count, or one.
    pub monitors_requested: Option<u32>,
    /// Monitors the Pier streamed.
    pub monitors_served: Option<u32>,
    /// Committed-text messages the Pier received (input-method results,
    /// Characters mode). A count only.
    pub text_commits: Option<u64>,
    /// Whether any key event reported Caps Lock on.
    pub caps_lock_used: Option<bool>,
    /// The worst health state the session committed (a `HEALTH_*` event
    /// reported it), with the cause that event named.
    pub worst_health: Option<(HealthState, Option<&'static str>)>,
}

impl SessionSummary {
    /// Sets the Deck fields from the build identity its `client_hello`
    /// advertised (`BuildIdentityMsg`'s `product` and `version`), normalised.
    #[must_use]
    pub fn with_deck(mut self, product: Option<&str>, version: Option<&str>) -> Self {
        self.deck_platform = deck_platform_token(product);
        self.deck_version = deck_version_token(version);
        self
    }

    /// Adds the summary's fields to a `SESSION_END` or `SESSION_INTERRUPTED`:
    /// `deck` (`windows/0.22.3`, or the platform alone without a release),
    /// `monitors_requested`, `monitors_served`, `text_commits`,
    /// `caps_lock_used`, `worst_health` and `worst_health_cause`. Seven at
    /// most, so `SESSION_INTERRUPTED` with its network facts stays within
    /// `MAX_STRUCTURED_FIELDS`.
    pub fn insert_into(&self, fields: &mut StructuredFields) {
        let mut put = |key: &str, value: FieldValue| {
            let _ = fields.insert(key, value);
        };
        if let Some(platform) = self.deck_platform {
            let deck = match &self.deck_version {
                Some(version) => format!("{platform}/{version}"),
                None => platform.to_owned(),
            };
            put("deck", FieldValue::String(deck));
        }
        if let Some(requested) = self.monitors_requested {
            put(
                "monitors_requested",
                FieldValue::Integer(i64::from(requested)),
            );
        }
        if let Some(served) = self.monitors_served {
            put("monitors_served", FieldValue::Integer(i64::from(served)));
        }
        if let Some(commits) = self.text_commits {
            put(
                "text_commits",
                FieldValue::Integer(i64::try_from(commits).unwrap_or(i64::MAX)),
            );
        }
        if let Some(caps) = self.caps_lock_used {
            put("caps_lock_used", FieldValue::Boolean(caps));
        }
        if let Some((state, cause)) = self.worst_health {
            put(
                "worst_health",
                FieldValue::String(state.as_str().to_owned()),
            );
            if let Some(cause) = cause.filter(|_| state != HealthState::Ok) {
                put("worst_health_cause", FieldValue::String(cause.to_owned()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CorrelationId, LifecycleEventKind, ValidatedLifecycleEvent};

    #[test]
    fn deck_strings_are_reduced_to_tokens_or_dropped() {
        assert_eq!(deck_platform_token(Some("arcen-deck-macos")), Some("macos"));
        assert_eq!(
            deck_platform_token(Some("arcen-deck-windows")),
            Some("windows")
        );
        assert_eq!(deck_platform_token(Some("alice's laptop")), Some("other"));
        assert_eq!(deck_platform_token(None), None);
        assert_eq!(
            deck_version_token(Some("0.22.3")).as_deref(),
            Some("0.22.3")
        );
        assert_eq!(
            deck_version_token(Some("0.23.0-rc.1+build.7")).as_deref(),
            Some("0.23.0-rc.1+build.7")
        );
        for refused in ["", "v0.22.3", "0.22.3 alice", "0.22.3\n", &"9".repeat(33)] {
            assert_eq!(deck_version_token(Some(refused)), None, "{refused:?}");
        }
    }

    #[test]
    fn a_full_summary_is_accepted_on_both_session_end_events() {
        let summary = SessionSummary {
            monitors_requested: Some(2),
            monitors_served: Some(2),
            text_commits: Some(10),
            caps_lock_used: Some(true),
            worst_health: Some((HealthState::Critical, Some("fps"))),
            ..SessionSummary::default()
        }
        .with_deck(Some("arcen-deck-windows"), Some("0.22.3"));
        let correlation = CorrelationId::new("0123456789abcdef").expect("correlation");
        for (kind, required) in [
            (
                LifecycleEventKind::SessionEnd,
                &[("reason_class", "client_closed")][..],
            ),
            (
                LifecycleEventKind::SessionInterrupted,
                &[("reason_class", "host_shutdown"), ("stage", "session")][..],
            ),
        ] {
            let mut fields = StructuredFields::default();
            for (key, value) in required {
                fields
                    .insert(*key, FieldValue::String((*value).to_owned()))
                    .expect("field");
            }
            fields
                .insert("duration_ms", FieldValue::Integer(1_000))
                .expect("field");
            summary.insert_into(&mut fields);
            assert_eq!(fields.as_map().len(), required.len() + 8, "{kind:?}");
            assert_eq!(
                fields.as_map().get("deck"),
                Some(&FieldValue::String("windows/0.22.3".to_owned()))
            );
            ValidatedLifecycleEvent::new(kind, correlation.clone(), fields)
                .unwrap_or_else(|error| panic!("{kind:?} rejected the summary: {error:?}"));
        }
    }

    #[test]
    fn an_unknown_fact_is_left_out_never_zero() {
        let mut fields = StructuredFields::default();
        SessionSummary {
            worst_health: Some((HealthState::Ok, Some("fps"))),
            ..SessionSummary::default()
        }
        .insert_into(&mut fields);
        assert_eq!(
            fields
                .as_map()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["worst_health"]
        );
    }
}
