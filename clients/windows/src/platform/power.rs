// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows equivalent of the macOS Deck disabling App Nap: a Deck in
//! the background keeps receiving, decoding and playing at full rate, so
//! the process opts out of `EcoQoS` execution-speed throttling and timer
//! coalescing (`SetProcessInformation(ProcessPowerThrottling)`, PARITY
//! SH-07); Windows 10, which has no timer-resolution throttling, is asked
//! for execution speed alone ([`ThrottlingOptOut`]). Display sleep is
//! deliberately not prevented (PARITY Q-14).

use windows::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
};

/// Which background-throttling opt-out Windows accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottlingOptOut {
    /// Execution speed and timer resolution.
    Full,
    /// Execution speed only. Timer-resolution throttling exists from
    /// Windows 11 (`timeBeginPeriod` remarks), and a Windows that does not
    /// know its control bit refuses the whole request, so Windows 10 is
    /// asked again without it.
    ExecutionSpeedOnly,
}

impl ThrottlingOptOut {
    /// What is asked for, in order: the first one Windows accepts stands.
    pub const ATTEMPTS: [Self; 2] = [Self::Full, Self::ExecutionSpeedOnly];

    /// `PROCESS_POWER_THROTTLING_STATE::ControlMask`.
    #[must_use]
    pub const fn control_mask(self) -> u32 {
        match self {
            Self::Full => {
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                    | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION
            }
            Self::ExecutionSpeedOnly => PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        }
    }

    /// For the log.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Full => "execution speed and timer resolution",
            Self::ExecutionSpeedOnly => "execution speed only (no timer-resolution control)",
        }
    }
}

/// Opts this process out of background power throttling. Returns what
/// Windows accepted, or `None` when it refused every request.
#[must_use]
pub fn disable_background_throttling() -> Option<ThrottlingOptOut> {
    first_accepted(set_control_mask)
}

/// The first of [`ThrottlingOptOut::ATTEMPTS`] that `set` accepts.
fn first_accepted(mut set: impl FnMut(u32) -> bool) -> Option<ThrottlingOptOut> {
    ThrottlingOptOut::ATTEMPTS
        .into_iter()
        .find(|opt_out| set(opt_out.control_mask()))
}

fn set_control_mask(control_mask: u32) -> bool {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: control_mask,
        // Controlled and not set: never throttle.
        StateMask: 0,
    };
    // SAFETY: the pseudo-handle of this process and a live structure of the
    // size passed.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(),
            u32::try_from(std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>()).unwrap_or(0),
        )
    }
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_10_is_asked_again_without_the_windows_11_timer_control() {
        let mut asked = Vec::new();
        let windows_10 = first_accepted(|mask| {
            asked.push(mask);
            mask & PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION == 0
        });
        assert_eq!(windows_10, Some(ThrottlingOptOut::ExecutionSpeedOnly));
        assert_eq!(
            asked,
            [
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                    | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            ]
        );
        assert_eq!(first_accepted(|_| true), Some(ThrottlingOptOut::Full));
        assert_eq!(first_accepted(|_| false), None);
    }

    #[test]
    fn this_windows_accepts_an_opt_out() {
        assert!(disable_background_throttling().is_some());
    }
}
