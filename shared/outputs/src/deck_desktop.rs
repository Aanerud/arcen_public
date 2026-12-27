// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Deck's displays are the desktop: the host's own displays never decide
//! what a Deck gets (ADR 0025 §6, ED-0020).
//!
//! Two questions a Pier asks around building the Deck's desktop:
//!
//! - [`made_outputs_ready`]: are the outputs a provider made for the Deck on
//!   the desktop yet? Judged by their identity, never by how many outputs
//!   the host has: a second monitor, a virtual machine's basic display or
//!   one an earlier session left is not the Deck's and is no reason to wait
//!   or to refuse (#1100).
//! - [`displays_left_on`]: which other displays still show the desktop once
//!   the Pier turned them off? Named to the Deck, never hidden.

use std::fmt;
use std::time::Duration;

use crate::windows_topology::{MonitorOutputBinding, PhysicalOutputInventory};

/// Why the outputs made for a Deck are not ready to be planned on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputsNotReady {
    /// The Deck's monitors without exactly one output of their own.
    pub missing: Vec<String>,
    /// Every output on the desktop now, for the log.
    pub present: Vec<String>,
}

impl fmt::Display for OutputsNotReady {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the display made for {} is not on the desktop; the host shows {}",
            self.missing.join(", "),
            if self.present.is_empty() {
                "none".to_owned()
            } else {
                self.present.join(", ")
            }
        )
    }
}

/// Whether every one of `monitors` (client display ids) has exactly one
/// output of `inventory` bound to it. Outputs nothing is bound to are the
/// host's own and are ignored.
///
/// # Errors
///
/// [`OutputsNotReady`] names the monitors still without their output.
pub fn made_outputs_ready<'a>(
    inventory: &PhysicalOutputInventory,
    bindings: &[MonitorOutputBinding],
    monitors: impl IntoIterator<Item = &'a str>,
) -> Result<(), OutputsNotReady> {
    let bound_to = |monitor: &str| {
        bindings
            .iter()
            .filter(|binding| {
                binding.client_display_id == monitor
                    && inventory.outputs().iter().any(|output| {
                        (output.adapter_luid, output.target_id)
                            == (binding.adapter_luid, binding.target_id)
                    })
            })
            .count()
    };
    let missing = monitors
        .into_iter()
        .filter(|monitor| bound_to(monitor) != 1)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    Err(OutputsNotReady {
        missing,
        present: inventory
            .outputs()
            .iter()
            .map(|output| {
                format!(
                    "{}:{}@{}x{}+{}+{} primary={}",
                    output.adapter_name,
                    output.device_name,
                    output.current_width,
                    output.current_height,
                    output.current_x,
                    output.current_y,
                    output.primary
                )
            })
            .collect(),
    })
}

/// What to do with a reading of the outputs made for a Deck.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextReading {
    /// Plan the desktop on this reading.
    Plan(PhysicalOutputInventory),
    /// Pause, then read again.
    Again,
    /// The outputs never were ready; the reason from the last reading.
    GiveUp(String),
}

/// Whether one more reading fits in the time `left`, after a `pause`. A ready
/// reading is confirmed only when a second may take twice as long as it
/// `took`; without one, another only has to start in time, however slow the
/// graphics card is.
#[must_use]
pub fn time_for_another_reading(
    ready: bool,
    took: Duration,
    pause: Duration,
    left: Duration,
) -> bool {
    let reading = if ready { pause.max(2 * took) } else { pause };
    left >= pause + reading
}

/// Waits for the outputs made for a Deck to stop changing: two equal ready
/// readings. A host display that keeps changing never costs the Deck the
/// session: when no time is left, a ready reading is planned on.
#[derive(Debug, Default)]
pub struct MadeOutputsSettle {
    ready: Option<PhysicalOutputInventory>,
}

impl MadeOutputsSettle {
    /// `reading` is an inventory with every output made for the Deck on it
    /// ([`made_outputs_ready`]), or why there is none. `time_for_another`
    /// says whether one more reading still fits.
    pub fn observe(
        &mut self,
        reading: Result<PhysicalOutputInventory, String>,
        time_for_another: bool,
    ) -> NextReading {
        match reading {
            Ok(inventory) if !time_for_another || self.ready.as_ref() == Some(&inventory) => {
                NextReading::Plan(inventory)
            }
            Ok(inventory) => {
                self.ready = Some(inventory);
                NextReading::Again
            }
            Err(error) => {
                self.ready = None;
                if time_for_another {
                    NextReading::Again
                } else {
                    NextReading::GiveUp(error)
                }
            }
        }
    }
}

/// One display the desktop is shown on, as the operating system names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownDisplay {
    /// The system's name for the output (`\\.\DISPLAY3`, `HDMI-0`).
    pub device: String,
    /// The monitor's own name, when it has one.
    pub monitor: Option<String>,
}

impl ShownDisplay {
    /// What a person is told: the monitor's name, else the output's.
    fn label(&self) -> String {
        self.monitor
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.device.trim_start_matches(r"\\.\"))
            .to_owned()
    }
}

/// The displays still on beside the Deck's own `served` outputs, by the name
/// a person knows them by.
#[must_use]
pub fn displays_left_on(shown: &[ShownDisplay], served: &[&str]) -> Vec<String> {
    shown
        .iter()
        .filter(|display| {
            !served
                .iter()
                .any(|own| own.eq_ignore_ascii_case(&display.device))
        })
        .map(ShownDisplay::label)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_multi_monitor::WindowsCcdOutputKind;
    use crate::windows_topology::{AdapterLuid, AvailableOutput, OutputModeCapability};

    fn output(target_id: u32, primary: bool) -> AvailableOutput {
        AvailableOutput {
            adapter_luid: AdapterLuid::default(),
            target_id,
            monitor_path: None,
            adapter_output_index: target_id,
            adapter_name: "NVIDIA RTX".to_owned(),
            global_index: target_id,
            device_name: format!(r"\\.\DISPLAY{target_id}"),
            mode_capability: OutputModeCapability::CustomTimingCapable {
                min_width: 640,
                max_width: 8192,
                min_height: 480,
                max_height: 8192,
                min_refresh_hz: 24,
                max_refresh_hz: 240,
            },
            ccd_output_kind: WindowsCcdOutputKind::PierOwnedTiming,
            supported_rotations: vec![arcen_media::Rotation::Degrees0],
            current_x: 0,
            current_y: 0,
            current_width: 1800,
            current_height: 1130,
            current_refresh_hz: 60,
            primary,
        }
    }

    fn bound(monitor: &str, target_id: u32) -> MonitorOutputBinding {
        MonitorOutputBinding {
            client_display_id: monitor.to_owned(),
            adapter_luid: AdapterLuid::default(),
            target_id,
        }
    }

    // #1100: the Deck's head was up with its exact EDID, beside another
    // active head that was the primary. The old check counted outputs and
    // waited 12 seconds for the other one to go away.
    #[test]
    fn a_host_display_beside_the_decks_is_no_reason_to_wait() {
        let inventory =
            PhysicalOutputInventory::new(vec![output(1, true), output(2, false)]).expect("outputs");
        assert_eq!(
            made_outputs_ready(&inventory, &[bound("laptop", 2)], ["laptop"]),
            Ok(())
        );
    }

    #[test]
    fn a_deck_display_not_on_the_desktop_yet_is_named() {
        let inventory = PhysicalOutputInventory::new(vec![output(1, true)]).expect("outputs");
        for bindings in [
            vec![bound("left", 1)],
            // Bound to an output that is gone from the desktop.
            vec![bound("left", 1), bound("right", 9)],
        ] {
            let error = made_outputs_ready(&inventory, &bindings, ["left", "right"]).unwrap_err();
            assert_eq!(error.missing, ["right"]);
            assert!(error.to_string().contains("DISPLAY1"), "{error}");
        }
    }

    /// A ready reading with the host's own output at `host_target`.
    fn reading(host_target: u32) -> PhysicalOutputInventory {
        PhysicalOutputInventory::new(vec![output(1, true), output(host_target, false)])
            .expect("outputs")
    }

    #[test]
    fn two_equal_readings_are_planned_on() {
        let mut settle = MadeOutputsSettle::default();
        assert_eq!(settle.observe(Ok(reading(2)), true), NextReading::Again);
        assert_eq!(
            settle.observe(Ok(reading(2)), true),
            NextReading::Plan(reading(2))
        );
    }

    #[test]
    fn a_host_display_that_keeps_changing_does_not_refuse_the_deck() {
        let mut settle = MadeOutputsSettle::default();
        assert_eq!(settle.observe(Ok(reading(2)), true), NextReading::Again);
        assert_eq!(settle.observe(Ok(reading(3)), true), NextReading::Again);
        assert_eq!(
            settle.observe(Ok(reading(4)), false),
            NextReading::Plan(reading(4))
        );
    }

    // #1118: a slow card needs 8 to 10 of the 12 seconds for one reading.
    #[test]
    fn a_slow_card_gets_the_layout_after_a_reading_or_two() {
        let left_after = |ready, took| {
            let took = Duration::from_millis(took);
            time_for_another_reading(
                ready,
                took,
                Duration::from_millis(500),
                Duration::from_secs(12).saturating_sub(took),
            )
        };
        // Complete at once: planned on, not read again.
        let mut settle = MadeOutputsSettle::default();
        assert_eq!(
            settle.observe(Ok(reading(2)), left_after(true, 9_000)),
            NextReading::Plan(reading(2))
        );
        // A display still coming up: read again, then planned on.
        for took in [5_400, 9_000] {
            let mut settle = MadeOutputsSettle::default();
            assert_eq!(
                settle.observe(Err("one missing".to_owned()), left_after(false, took)),
                NextReading::Again
            );
            assert_eq!(
                settle.observe(Ok(reading(2)), false),
                NextReading::Plan(reading(2))
            );
        }
        // A quick card still confirms what it read.
        assert!(left_after(true, 300));
        assert!(!left_after(false, 11_500));
    }

    #[test]
    fn running_out_of_time_says_what_is_missing() {
        let mut settle = MadeOutputsSettle::default();
        assert_eq!(
            settle.observe(Err("no output yet".to_owned()), false),
            NextReading::GiveUp("no output yet".to_owned())
        );
    }

    #[test]
    fn displays_left_on_are_named_as_a_person_knows_them() {
        let display = |device: &str, monitor: Option<&str>| ShownDisplay {
            device: device.to_owned(),
            monitor: monitor.map(str::to_owned),
        };
        let shown = [
            display(r"\\.\DISPLAY6", Some("Arcen")),
            display(r"\\.\DISPLAY1", Some("QEMU Monitor")),
            display(r"\\.\DISPLAY2", Some(" ")),
        ];
        assert_eq!(
            displays_left_on(&shown, &[r"\\.\display6"]),
            ["QEMU Monitor", "DISPLAY2"]
        );
    }
}
