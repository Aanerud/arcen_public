// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! What Windows states about the output a session window is on: for the
//! depth verdict ([`crate::present::depth`]) the output's bits per colour
//! and whether advanced colour is on, and for the Colour check the
//! display's name, size, scale and support for advanced colour. Read on the
//! UI thread, at most once every [`REFRESH`], and only for the display the
//! window is on: an output that cannot be matched stays unknown, which the
//! verdict never reads as proof.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a reading is reused.
const REFRESH: Duration = Duration::from_secs(2);

/// The window's output, as Windows states it. Both fields are `None` when
/// Windows said nothing.
#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct WindowOutput {
    /// `IDXGIOutput6::GetDesc1().BitsPerColor`; zero is "unknown".
    pub bits_per_color: Option<u32>,
    /// Advanced colour (HDR or Auto Color Management) is on.
    pub advanced_color: Option<bool>,
    /// The display supports advanced colour (HDR or wide colour).
    pub advanced_color_supported: Option<bool>,
    /// The display's own name.
    pub name: Option<String>,
    /// The display's size in physical pixels.
    pub pixels: Option<(u32, u32)>,
    pub refresh_hz: Option<f64>,
    /// Windows' scale for it, in percent.
    pub scale_percent: Option<u32>,
}

/// A cached reading of the display the window is on.
#[derive(Debug, Default)]
pub(super) struct OutputWatch {
    read: Mutex<Option<(Instant, Option<u32>, WindowOutput)>>,
}

impl OutputWatch {
    /// The output of display `display` (the roster id of the window's
    /// display), read again when it changed or the reading is old.
    pub(super) fn current(&self, display: Option<u32>, now: Instant) -> WindowOutput {
        let mut cached = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, shown_on, output)) = &*cached
            && *shown_on == display
            && now.duration_since(*at) < REFRESH
        {
            return output.clone();
        }
        let output = display.map_or_else(WindowOutput::default, read);
        *cached = Some((now, display, output.clone()));
        output
    }
}

fn read(display: u32) -> WindowOutput {
    let facts = crate::display::facts();
    let Some(facts) = facts.iter().find(|facts| facts.id == display) else {
        return WindowOutput::default();
    };
    WindowOutput {
        bits_per_color: facts
            .dxgi
            .as_ref()
            .map(|dxgi| dxgi.bits_per_color)
            .filter(|bits| *bits > 0),
        advanced_color: facts.advanced_color_enabled,
        advanced_color_supported: facts.advanced_color_supported,
        name: facts.friendly_name.clone(),
        pixels: Some((facts.width_px, facts.height_px)),
        refresh_hz: facts.refresh_hz,
        scale_percent: (facts.dpi > 0).then(|| facts.dpi * 100 / 96),
    }
}
