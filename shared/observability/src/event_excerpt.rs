// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The budget of one bounded excerpt of a Pier's native event records (the
//! systemd journal or syslog on Linux, the Windows Event Log), as a support
//! bundle reads it (#633 F2).
//!
//! Only the budget is shared. Each Pier still owns its native source, its
//! query and its privileges.

use std::fmt;

/// The records an excerpt holds by default, and at most.
pub const MAX_EXCERPT_RECORDS: usize = 500;

/// The bytes an excerpt holds by default, and at most.
pub const MAX_EXCERPT_BYTES: usize = 4 * 1024 * 1024;

/// A validated budget for one native-event excerpt: at least one record and
/// one byte, never more than [`MAX_EXCERPT_RECORDS`] and
/// [`MAX_EXCERPT_BYTES`]. The fields are private, so no struct literal can
/// bypass the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventExcerptLimits {
    records: usize,
    bytes: usize,
}

/// A budget outside the bounds [`EventExcerptLimits::new`] admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidExcerptLimits;

impl fmt::Display for InvalidExcerptLimits {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("event excerpt limits are invalid")
    }
}

impl std::error::Error for InvalidExcerptLimits {}

impl EventExcerptLimits {
    /// A budget of `records` records and `bytes` bytes.
    ///
    /// # Errors
    ///
    /// [`InvalidExcerptLimits`] for zero, or more than the maximum, of
    /// either.
    pub const fn new(records: usize, bytes: usize) -> Result<Self, InvalidExcerptLimits> {
        if records == 0 || records > MAX_EXCERPT_RECORDS || bytes == 0 || bytes > MAX_EXCERPT_BYTES
        {
            return Err(InvalidExcerptLimits);
        }
        Ok(Self { records, bytes })
    }

    /// The most records the excerpt may hold.
    #[must_use]
    pub const fn max_records(self) -> usize {
        self.records
    }

    /// The most bytes the excerpt may hold.
    #[must_use]
    pub const fn max_bytes(self) -> usize {
        self.bytes
    }
}

impl Default for EventExcerptLimits {
    fn default() -> Self {
        Self {
            records: MAX_EXCERPT_RECORDS,
            bytes: MAX_EXCERPT_BYTES,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_budget_is_at_least_one_and_at_most_the_cap_of_each() {
        assert_eq!(EventExcerptLimits::new(0, 1024), Err(InvalidExcerptLimits));
        assert_eq!(EventExcerptLimits::new(1, 0), Err(InvalidExcerptLimits));
        assert_eq!(
            EventExcerptLimits::new(MAX_EXCERPT_RECORDS + 1, 1024),
            Err(InvalidExcerptLimits)
        );
        assert_eq!(
            EventExcerptLimits::new(1, MAX_EXCERPT_BYTES + 1),
            Err(InvalidExcerptLimits)
        );
        let smallest = EventExcerptLimits::new(1, 1).unwrap();
        assert_eq!((smallest.max_records(), smallest.max_bytes()), (1, 1));
        let exact = EventExcerptLimits::new(MAX_EXCERPT_RECORDS, MAX_EXCERPT_BYTES).unwrap();
        assert_eq!(exact, EventExcerptLimits::default());
        assert_eq!(
            (exact.max_records(), exact.max_bytes()),
            (500, 4 * 1024 * 1024)
        );
    }
}
