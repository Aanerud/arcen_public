// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Counting double- and triple-clicks for a host that has to state them.
//!
//! Most hosts never need this: Linux (uinput, `XTest`, `libei`) and Windows
//! (`SendInput`) derive a click count from the raw button events they are
//! given. A synthetic `CoreGraphics` mouse event carries no derived count, so
//! the macOS Pier must put one on every press and release itself
//! (`kCGMouseEventClickState`); without it every press reads as a single click.
//!
//! The rules are the ones a desktop applies to a physical mouse (macOS:
//! `IOHIDFamily`'s `IOHIDPointerEventTranslation`, which counts the clicks
//! `AppKit` reads). A press continues the sequence when it is the same button
//! as the previous press and arrives within the double-click interval of it;
//! anything else starts again at 1. The sequence also ends, so the next
//! press starts at 1, when:
//!
//! - the pointer moves, at any time, beyond the slop from where the
//!   sequence's first press landed, along either axis (the press itself,
//!   any motion between presses, a drag, a release);
//! - the modifier keys change.
//!
//! A release, and every drag while the button is held, carries the count of
//! its press.
//!
//! The tracker is pure: the caller supplies the interval (the user's own
//! setting where the OS has one), the slop in the caller's coordinate units,
//! a monotonic time for each transition, every pointer position it posts
//! ([`ClickSequence::motion`]) and every modifier state it posts
//! ([`ClickSequence::modifiers`]).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// The double-click interval used when the host cannot read the user's.
pub const DEFAULT_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// When a press continues a click sequence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClickRules {
    /// The longest gap between two presses of one sequence.
    pub interval: Duration,
    /// How far, in the caller's coordinate units and along either axis, the
    /// pointer may move from the sequence's first press and still continue
    /// it.
    pub slop: f64,
}

impl ClickRules {
    /// Rules with this interval and slop.
    #[must_use]
    pub const fn new(interval: Duration, slop: f64) -> Self {
        Self { interval, slop }
    }

    fn within_slop(self, from: (f64, f64), to: (f64, f64)) -> bool {
        // Each axis on its own, as IOHIDFamily measures it. A non-finite
        // position compares false, so it ends the sequence.
        (to.0 - from.0).abs() <= self.slop && (to.1 - from.1).abs() <= self.slop
    }
}

/// The last press, which the next one may continue.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LastPress {
    button: u8,
    /// Where the sequence's first press landed.
    anchor: (f64, f64),
    at: Instant,
    count: u32,
    /// Cleared when the pointer left the slop or the modifiers changed.
    open: bool,
}

/// One pointer's click sequence, across every button.
#[derive(Debug, Clone, PartialEq)]
pub struct ClickSequence {
    rules: ClickRules,
    last: Option<LastPress>,
    /// The count of each button's press while it is held.
    held: BTreeMap<u8, u32>,
    /// The modifier state last reported ([`Self::modifiers`]).
    modifiers: u64,
}

impl ClickSequence {
    /// A tracker that has seen no click, with no modifier held.
    #[must_use]
    pub const fn new(rules: ClickRules) -> Self {
        Self {
            rules,
            last: None,
            held: BTreeMap::new(),
            modifiers: 0,
        }
    }

    /// The rules this tracker applies.
    #[must_use]
    pub const fn rules(&self) -> ClickRules {
        self.rules
    }

    /// Takes a press or release of `button` at `point` and returns the click
    /// count it carries: for a press its place in the sequence (1 for a
    /// single click, 2 for the second press of a double-click, and so on),
    /// for a release the count of the press it ends (1 for a release with no
    /// press seen).
    pub fn transition(&mut self, button: u8, pressed: bool, point: (f64, f64), at: Instant) -> u32 {
        if pressed {
            self.press(button, point, at)
        } else {
            self.release(button, point)
        }
    }

    /// The count a drag of `button` carries: its press's, while it is held.
    #[must_use]
    pub fn held_count(&self, button: u8) -> Option<u32> {
        self.held.get(&button).copied()
    }

    /// Takes a pointer position the caller posts (a move or a drag): beyond
    /// the slop from the sequence's first press, the sequence ends.
    pub fn motion(&mut self, point: (f64, f64)) {
        self.moved_to(point);
    }

    /// Takes the modifier state the caller posts, in any encoding that is
    /// equal exactly when the state is: a change ends the sequence.
    pub fn modifiers(&mut self, modifiers: u64) {
        if modifiers != self.modifiers {
            self.modifiers = modifiers;
            if let Some(last) = self.last.as_mut() {
                last.open = false;
            }
        }
    }

    fn moved_to(&mut self, point: (f64, f64)) {
        if let Some(last) = self.last.as_mut() {
            if !self.rules.within_slop(last.anchor, point) {
                last.open = false;
            }
        }
    }

    fn press(&mut self, button: u8, point: (f64, f64), at: Instant) -> u32 {
        self.moved_to(point);
        let (count, anchor) = match self.last {
            Some(last)
                if last.open
                    && last.button == button
                    && at
                        .checked_duration_since(last.at)
                        .is_some_and(|gap| gap <= self.rules.interval) =>
            {
                (last.count.saturating_add(1), last.anchor)
            }
            _ => (1, point),
        };
        self.last = Some(LastPress {
            button,
            anchor,
            at,
            count,
            open: true,
        });
        self.held.insert(button, count);
        count
    }

    fn release(&mut self, button: u8, point: (f64, f64)) -> u32 {
        self.moved_to(point);
        self.held.remove(&button).unwrap_or(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEFT: u8 = 1;
    const RIGHT: u8 = 3;
    const HERE: (f64, f64) = (100.0, 100.0);

    fn tracker() -> ClickSequence {
        ClickSequence::new(ClickRules::new(Duration::from_millis(500), 4.0))
    }

    /// Presses and releases `button`, returning both counts.
    fn click(clicks: &mut ClickSequence, button: u8, point: (f64, f64), at: Instant) -> (u32, u32) {
        let down = clicks.transition(button, true, point, at);
        let up = clicks.transition(button, false, point, at + Duration::from_millis(40));
        (down, up)
    }

    #[test]
    fn a_second_press_soon_and_close_is_a_double_click() {
        let mut clicks = tracker();
        let start = Instant::now();
        assert_eq!(click(&mut clicks, LEFT, HERE, start), (1, 1));
        let next = start + Duration::from_millis(200);
        assert_eq!(click(&mut clicks, LEFT, (102.0, 101.0), next), (2, 2));
    }

    #[test]
    fn a_third_press_is_a_triple_click() {
        let mut clicks = tracker();
        let start = Instant::now();
        click(&mut clicks, LEFT, HERE, start);
        click(&mut clicks, LEFT, HERE, start + Duration::from_millis(200));
        let third = start + Duration::from_millis(400);
        assert_eq!(click(&mut clicks, LEFT, HERE, third), (3, 3));
    }

    #[test]
    fn a_slow_second_press_starts_again() {
        let mut clicks = tracker();
        let start = Instant::now();
        click(&mut clicks, LEFT, HERE, start);
        let late = start + Duration::from_millis(501);
        assert_eq!(click(&mut clicks, LEFT, HERE, late), (1, 1));
    }

    #[test]
    fn a_second_press_too_far_away_starts_again() {
        let mut clicks = tracker();
        let start = Instant::now();
        click(&mut clicks, LEFT, HERE, start);
        let next = start + Duration::from_millis(100);
        assert_eq!(click(&mut clicks, LEFT, (105.0, 100.0), next), (1, 1));
    }

    #[test]
    fn another_button_in_between_starts_again() {
        let mut clicks = tracker();
        let start = Instant::now();
        click(&mut clicks, LEFT, HERE, start);
        let right = start + Duration::from_millis(100);
        assert_eq!(click(&mut clicks, RIGHT, HERE, right), (1, 1));
        let left = start + Duration::from_millis(200);
        assert_eq!(click(&mut clicks, LEFT, HERE, left), (1, 1));
    }

    #[test]
    fn a_drag_after_a_double_click_keeps_its_count_and_ends_the_sequence() {
        let mut clicks = tracker();
        let start = Instant::now();
        click(&mut clicks, LEFT, HERE, start);
        let second = start + Duration::from_millis(150);
        assert_eq!(clicks.transition(LEFT, true, HERE, second), 2);
        assert_eq!(clicks.held_count(LEFT), Some(2));
        assert_eq!(clicks.held_count(RIGHT), None);
        let dropped = (180.0, 100.0);
        let up = second + Duration::from_millis(200);
        assert_eq!(clicks.transition(LEFT, false, dropped, up), 2);
        assert_eq!(clicks.held_count(LEFT), None);
        // A press where the drag ended, still within the interval of the
        // last press, is a new click, not the third of a sequence.
        let again = second + Duration::from_millis(300);
        assert_eq!(click(&mut clicks, LEFT, dropped, again), (1, 1));
    }

    /// b1 re-review R3-14: the pointer leaving the slop between two
    /// presses ends the sequence even when the second press lands back
    /// where the first did, as `IOHIDFamily` counts it; staying inside it,
    /// measured along each axis from the first press, does not.
    #[test]
    fn moving_away_between_presses_starts_again() {
        let mut clicks = tracker();
        let start = Instant::now();
        click(&mut clicks, LEFT, HERE, start);
        clicks.motion((103.0, 97.0));
        let next = start + Duration::from_millis(150);
        assert_eq!(click(&mut clicks, LEFT, (103.0, 103.0), next), (2, 2));
        clicks.motion((120.0, 100.0));
        clicks.motion(HERE);
        let third = start + Duration::from_millis(300);
        assert_eq!(click(&mut clicks, LEFT, HERE, third), (1, 1));
    }

    /// b1 re-review R3-14: the third press is measured from where the
    /// sequence began, not from the second press.
    #[test]
    fn the_slop_is_measured_from_the_first_press() {
        let mut clicks = tracker();
        let start = Instant::now();
        click(&mut clicks, LEFT, HERE, start);
        let second = start + Duration::from_millis(150);
        assert_eq!(click(&mut clicks, LEFT, (104.0, 100.0), second), (2, 2));
        let third = start + Duration::from_millis(300);
        assert_eq!(click(&mut clicks, LEFT, (108.0, 100.0), third), (1, 1));
    }

    /// b1 re-review R3-14: a change of modifiers between two presses ends
    /// the sequence; the same state reported again does not.
    #[test]
    fn a_modifier_change_starts_again() {
        const SHIFT: u64 = 1 << 17;
        let mut clicks = tracker();
        let start = Instant::now();
        click(&mut clicks, LEFT, HERE, start);
        clicks.modifiers(0);
        let second = start + Duration::from_millis(150);
        assert_eq!(click(&mut clicks, LEFT, HERE, second), (2, 2));
        clicks.modifiers(SHIFT);
        let third = start + Duration::from_millis(300);
        assert_eq!(click(&mut clicks, LEFT, HERE, third), (1, 1));
        clicks.modifiers(SHIFT);
        let fourth = start + Duration::from_millis(450);
        assert_eq!(click(&mut clicks, LEFT, HERE, fourth), (2, 2));
    }

    /// A drag keeps its press's count while it is held, however far it
    /// goes, and the next press starts again.
    #[test]
    fn a_drag_keeps_its_count_beyond_the_slop() {
        let mut clicks = tracker();
        let start = Instant::now();
        click(&mut clicks, LEFT, HERE, start);
        let second = start + Duration::from_millis(150);
        assert_eq!(clicks.transition(LEFT, true, HERE, second), 2);
        clicks.motion((300.0, 300.0));
        assert_eq!(clicks.held_count(LEFT), Some(2));
        clicks.motion(HERE);
        let up = second + Duration::from_millis(100);
        assert_eq!(clicks.transition(LEFT, false, HERE, up), 2);
        assert_eq!(click(&mut clicks, LEFT, HERE, up), (1, 1));
    }

    #[test]
    fn time_running_backwards_starts_again() {
        let mut clicks = tracker();
        let earlier = Instant::now();
        let start = earlier + Duration::from_millis(10);
        click(&mut clicks, LEFT, HERE, start);
        assert_eq!(click(&mut clicks, LEFT, HERE, earlier), (1, 1));
    }
}
