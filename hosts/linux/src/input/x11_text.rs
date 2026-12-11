// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Committed text on an Xorg session: what the Deck's input method, its
//! Characters mode and Paste as Keystrokes send as characters, typed through
//! the session's uinput keyboard.
//!
//! The X server's own keyboard mapping decides, per character, by the
//! shared [`arcen_input::text::route_char`] rule:
//!
//! - **By key** when the active group of the session's layout has the
//!   character at the base, Shift, `AltGr` or Shift+`AltGr` level (and the
//!   layout has an `ISO_Level3_Shift` key for the last two) and no key is
//!   held: exactly as a person would type it, so terminals, consoles and
//!   applications that read keys see ordinary key presses.
//! - **By a borrowed key** otherwise (a character the layout lacks, or keys
//!   are held): one of a few keys no layout uses (the Japanese, Korean and
//!   Yen keys and a few rare keys the stock keymap leaves empty, only while
//!   the server maps nothing to them) is mapped to the
//!   character's keysym for as long as it is needed, then given back. This
//!   is the only way to type an arbitrary character into an X session
//!   without an input method; the borrowed key carries the keysym at both
//!   levels, so a held Shift does not change it.
//!
//! Caps Lock is turned off around a commit that has cased characters and
//! turned back on after, so what is typed is what was sent. Keys the
//! kernel or logind act on (power, sleep, `SysRq`) are never borrowed. The
//! text is never logged.
//!
//! F13–F24 are never borrowed: a Deck presses them as keys, and the
//! connection makes them type their own keysyms (`F13` … `F24`) while it is
//! attached, where a stock keymap has `XF86Tools`, `XF86Launch5`…,
//! `XF86AudioMicMute` or nothing: at attach, again after the session
//! reloads its layout, and before each press. It gives the keys their own
//! symbols back when the session ends.
//!
//! The watcher also samples the X server's Caps Lock and whether the Caps
//! Lock key types `Caps_Lock` ([`CapsSample`]), so key events read them
//! without a round trip to the X server.
//!
//! The same connection tells the Deck what the session's active layout
//! types at each printable key position (`host_keymap`, source
//! [`X11_KEYMAP_SOURCE`]), at attach and whenever the layout changes, so a
//! Deck sends the characters a different host layout would type
//! differently as committed text.

use std::time::{Duration, Instant};

use arcen_input::text::{route_char, CharRoute, LayoutLevel, LayoutProbe};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use crate::session::console::SessionDisplay;

/// `NoSymbol`.
const NO_SYMBOL: u32 = 0;
/// `Shift_L`.
const KEYSYM_SHIFT_L: u32 = 0xffe1;
/// `ISO_Level3_Shift` (`AltGr`).
const KEYSYM_ISO_LEVEL3_SHIFT: u32 = 0xfe03;
/// The core state's Lock (Caps Lock) bit.
const LOCK_MASK: u16 = 0x02;
/// `Caps_Lock`.
const KEYSYM_CAPS_LOCK: u32 = 0xffe5;
/// The Caps Lock key's evdev code.
const KEY_CAPSLOCK: u16 = 58;
/// The Linux evdev codes a character may borrow: the Japanese, Korean and
/// Yen keys (`KEY_ZENKAKUHANKAKU`, `KEY_RO`, `KEY_KATAKANA` …
/// `KEY_KPJPCOMMA`, `KEY_HANGEUL`, `KEY_HANJA`, `KEY_YEN`), and keys the
/// stock evdev keymap leaves without symbols (`KEY_MACRO`, `KEY_SETUP`,
/// `KEY_DELETEFILE`, `KEY_ISO`, `KEY_MOVE`, `KEY_EDIT`, `KEY_BASSBOOST`,
/// `KEY_HP`, `KEY_QUESTION`, `KEY_ALTERASE`). Nothing below the X server
/// acts on them, and a layout that does not use them maps nothing to most
/// of them. Never F13–F24 or Menu: a Deck presses those as keys.
pub const BORROWABLE_EVDEV: [u16; 21] = [
    85, 89, 90, 91, 92, 93, 94, 95, 122, 123, 124, 112, 141, 146, 170, 175, 176, 209, 211, 214, 222,
];
/// `KEY_F13`; `KEY_F24` is 194.
const EVDEV_F13: u16 = 183;
/// The keysym `F13`; `F24` is `0xffd5`.
const KEYSYM_F13: u32 = 0xffca;

/// The keysym a function key above F12 types, by its evdev code.
#[must_use]
pub fn function_keysym(evdev: u16) -> Option<u32> {
    let offset = evdev.checked_sub(EVDEV_F13).filter(|offset| *offset < 12)?;
    Some(KEYSYM_F13 + u32::from(offset))
}
/// How long a borrowed key keeps its keysym after use before it may carry
/// another: an X client fetches a changed mapping lazily, so the mapping
/// must still be there when it reads the key press.
const BORROW_SETTLE: Duration = Duration::from_millis(150);
/// Borrowed keys unused this long are given back, by a watcher, whether or
/// not anything is typed again: typed characters do not linger in the
/// session's keymap. Far longer than [`BORROW_SETTLE`], so the last key-up
/// of a borrowed key has long been read when its keysym goes.
const BORROW_RETURN_AFTER: Duration = Duration::from_secs(2);
/// How often the watcher looks for borrowed keys to give back.
const RETURN_TICK: Duration = Duration::from_millis(500);
/// The watcher reads the layout every this many ticks.
const LAYOUT_TICKS: u32 = 2;
/// `HostKeymapMsg::source` of an Xorg session's layout.
pub const X11_KEYMAP_SOURCE: &str = "x11_core_keymap";
/// The root window property naming the XKB rules, model, layouts, variants
/// and options the server's keymap was built from.
const XKB_RULES_NAMES: &[u8] = b"_XKB_RULES_NAMES";

/// The X keysym naming `character` (`xkb_utf32_to_keysym`'s rule for
/// Latin-1 and Unicode keysyms); `None` for control characters.
#[must_use]
pub fn char_to_keysym(character: char) -> Option<u32> {
    let code = u32::from(character);
    if character.is_control() {
        None
    } else if (0x20..=0x7e).contains(&code) || (0xa0..=0xff).contains(&code) {
        Some(code)
    } else {
        Some(0x0100_0000 | code)
    }
}

/// The character a keysym types, for the keysyms [`char_to_keysym`] names
/// and the legacy Euro sign; `None` for anything else (such a key is never
/// used to type by key, so an unknown keysym is never a wrong guess).
#[must_use]
pub fn keysym_to_char(keysym: u32) -> Option<char> {
    match keysym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(keysym),
        0x20ac => Some('€'),
        0x0100_0100..=0x0110_ffff => char::from_u32(keysym - 0x0100_0000),
        _ => None,
    }
}

/// The server's core keyboard mapping: per keycode, keysyms as the core
/// protocol lists them (group 1 levels 1–2, group 2 levels 1–2, group 1
/// levels 3–4, group 2 levels 3–4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreKeymap {
    min_keycode: u8,
    per_keycode: usize,
    keysyms: Vec<u32>,
}

/// One edge on the uinput keyboard, by evdev code.
pub type KeyEdge = (u16, bool);

impl CoreKeymap {
    /// From a `GetKeyboardMapping` reply for keycodes from `min_keycode`.
    #[must_use]
    pub fn new(min_keycode: u8, per_keycode: u8, keysyms: Vec<u32>) -> Self {
        Self {
            min_keycode,
            per_keycode: usize::from(per_keycode),
            keysyms,
        }
    }

    fn keycodes(&self) -> impl Iterator<Item = (u8, &[u32])> {
        let first = self.min_keycode;
        self.keysyms
            .chunks(self.per_keycode.max(1))
            .enumerate()
            .filter_map(move |(offset, syms)| {
                let keycode = u8::try_from(usize::from(first) + offset).ok()?;
                Some((keycode, syms))
            })
    }

    /// The uinput key (evdev code) for an X keycode, when the session's
    /// keyboard has it. Never `KEY_SYSRQ`, whatever the session's keymap
    /// puts there: the kernel's SysRq filter reads the Arcen keyboard, and
    /// any X client may remap an Alt key to a symbol this path types or
    /// holds (`input/keymap.rs::kernel_safe_key`).
    fn evdev(keycode: u8) -> Option<u16> {
        let code = u16::from(keycode).checked_sub(8)?;
        ((1..=247).contains(&code) && code != super::keymap::KEY_SYSRQ).then_some(code)
    }

    /// The keysym at `group` (0 or 1) and `level` (0–3) of a keycode's list.
    fn sym(syms: &[u32], group: u8, level: u8) -> u32 {
        let index = match (group, level) {
            (0, 0) => 0,
            (0, 1) => 1,
            (1, 0) => 2,
            (1, 1) => 3,
            (0, 2) => 4,
            (0, 3) => 5,
            (1, 2) => 6,
            (1, 3) => 7,
            _ => return NO_SYMBOL,
        };
        syms.get(index).copied().unwrap_or(NO_SYMBOL)
    }

    /// The first key with `keysym` as its own (unshifted, first-group)
    /// symbol that this keyboard may press, as an evdev code (a later key
    /// with it when the first is the SysRq key).
    #[must_use]
    pub fn modifier_key(&self, keysym: u32) -> Option<u16> {
        self.keycodes()
            .filter(|(_, syms)| syms.first() == Some(&keysym))
            .find_map(|(keycode, _)| Self::evdev(keycode))
    }

    /// Where `group` of the layout types `character`: the first key, in
    /// keycode order, at a level this session can produce (`AltGr` levels
    /// only with an `AltGr` key).
    #[must_use]
    pub fn probe(&self, character: char, group: u8, altgr: bool) -> Option<(LayoutProbe, u16)> {
        let keysym = char_to_keysym(character)?;
        let levels: &[u8] = if altgr { &[0, 1, 2, 3] } else { &[0, 1] };
        for (keycode, syms) in self.keycodes() {
            let Some(evdev) = Self::evdev(keycode) else {
                continue;
            };
            if BORROWABLE_EVDEV.contains(&evdev) {
                continue;
            }
            for &level in levels {
                if Self::sym(syms, group, level) == keysym {
                    let level = match level {
                        0 => LayoutLevel::Base,
                        1 => LayoutLevel::Shift,
                        2 => LayoutLevel::AltGr,
                        _ => LayoutLevel::ShiftAltGr,
                    };
                    return Some((
                        LayoutProbe {
                            level,
                            types: keysym_to_char(keysym),
                        },
                        evdev,
                    ));
                }
            }
        }
        None
    }

    /// The borrowable keys the server maps nothing to, as evdev codes.
    #[must_use]
    pub fn free_borrowable(&self) -> Vec<u16> {
        BORROWABLE_EVDEV
            .iter()
            .copied()
            .filter(|evdev| {
                self.keycodes().any(|(keycode, syms)| {
                    Self::evdev(keycode) == Some(*evdev) && syms.iter().all(|sym| *sym == NO_SYMBOL)
                })
            })
            .collect()
    }

    /// Whether the Caps Lock key (`KEY_CAPSLOCK`) types `Caps_Lock`: not on
    /// a layout or option that moves or replaces it (Colemak, `caps:escape`,
    /// `caps:swapescape`, `ctrl:nocaps`, `caps:backspace`).
    #[must_use]
    pub fn caps_key_is_caps_lock(&self) -> bool {
        self.syms_of_evdev(KEY_CAPSLOCK)
            .and_then(|syms| syms.first())
            == Some(&KEYSYM_CAPS_LOCK)
    }

    /// The keysyms of the key with this evdev code.
    fn syms_of_evdev(&self, evdev: u16) -> Option<&[u32]> {
        self.keycodes()
            .find(|(keycode, _)| Self::evdev(*keycode) == Some(evdev))
            .map(|(_, syms)| syms)
    }

    /// The keysyms per keycode the server uses.
    #[must_use]
    pub const fn per_keycode(&self) -> usize {
        self.per_keycode
    }

    /// What the key with evdev code `evdev` types in `group` (0 or 1),
    /// unmodified and with Shift, by the core protocol's rules: a second
    /// group without symbols repeats the first, and a level without a
    /// symbol repeats the one before it (a letter's upper case for Shift).
    /// A dead key or a symbol without a character types `None`; a key the
    /// group maps nothing to is not described.
    #[must_use]
    pub fn chars_at(&self, evdev: u16, group: u8) -> Option<(Option<String>, Option<String>)> {
        let syms = self.syms_of_evdev(evdev)?;
        let group = if group == 1
            && Self::sym(syms, 1, 0) == NO_SYMBOL
            && Self::sym(syms, 1, 1) == NO_SYMBOL
        {
            0
        } else {
            group
        };
        let base = Self::sym(syms, group, 0);
        if base == NO_SYMBOL {
            return None;
        }
        let base = keysym_to_char(base);
        let shift = match Self::sym(syms, group, 1) {
            NO_SYMBOL => base.map(|character| {
                let mut upper = character.to_uppercase();
                match (upper.next(), upper.next()) {
                    (Some(single), None) => single,
                    _ => character,
                }
            }),
            shifted => keysym_to_char(shifted),
        };
        Some((base.map(String::from), shift.map(String::from)))
    }
}

/// The layouts an `_XKB_RULES_NAMES` value names, in group order
/// (`layout(variant)` when a variant is set).
#[must_use]
pub fn xkb_rules_layouts(value: &[u8]) -> Vec<String> {
    let fields: Vec<&[u8]> = value.split(|byte| *byte == 0).collect();
    let text = |index: usize| {
        fields
            .get(index)
            .map(|field| String::from_utf8_lossy(field).into_owned())
            .unwrap_or_default()
    };
    let (layouts, variants) = (text(2), text(3));
    let variants: Vec<&str> = variants.split(',').collect();
    layouts
        .split(',')
        .enumerate()
        .filter(|(_, layout)| !layout.is_empty())
        .map(
            |(index, layout)| match variants.get(index).map(|v| v.trim()) {
                Some(variant) if !variant.is_empty() => format!("{}({variant})", layout.trim()),
                _ => layout.trim().to_owned(),
            },
        )
        .collect()
}

/// The Deck's view of an Xorg session's layout: the active group's
/// characters per position. The core mapping describes two groups; a third
/// or fourth active group is named but not described.
#[must_use]
pub fn host_keymap(
    keymap: &CoreKeymap,
    layouts: Vec<String>,
    group: u8,
    generation: u64,
) -> arcen_protocol::messages::HostKeymapMsg {
    let active_layout = layouts.get(usize::from(group)).cloned();
    super::keymap::host_keymap_msg(
        X11_KEYMAP_SOURCE,
        generation,
        layouts,
        active_layout,
        |evdev| {
            if group > 1 {
                return None;
            }
            keymap.chars_at(evdev, group)
        },
    )
}

/// Sends `host_keymap` notices: once at attach and whenever what the
/// session's layout types changes.
struct LayoutNotices {
    sender: tokio::sync::mpsc::Sender<String>,
    notices: arcen_input::text::host_layout::HostKeymapNotices,
}

impl LayoutNotices {
    /// Sends `notice` (its generation set here) when it differs from the
    /// last one offered. A notice nobody reads (a Deck that types no
    /// committed text never takes the receiver) is dropped, not retried.
    fn offer(&mut self, notice: arcen_protocol::messages::HostKeymapMsg) {
        let Some(notice) = self.notices.offer(notice) else {
            return;
        };
        let Ok(json) = serde_json::to_string(&notice) else {
            return;
        };
        if self.sender.try_send(json).is_ok() {
            tracing::info!(
                target: "input",
                generation = notice.generation,
                layouts = ?notice.layouts,
                active_layout = ?notice.active_layout,
                positions = notice.keys.len(),
                "session keyboard layout read"
            );
        } else {
            tracing::debug!(
                target: "input",
                generation = notice.generation,
                "layout notice dropped: nobody reads it"
            );
        }
    }
}

/// How one character is typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CharPlan {
    /// These key edges, on the session's own layout.
    Keys(Vec<KeyEdge>),
    /// A borrowed key carrying this keysym.
    Borrow(u32),
    /// Not typeable (a control character).
    Refuse,
}

/// The session layout's modifier keys, as evdev codes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayoutModifiers {
    /// A `Shift_L` key.
    pub shift: Option<u16>,
    /// An `ISO_Level3_Shift` key.
    pub altgr: Option<u16>,
}

/// Plans `character` on `keymap`'s `group`, by the shared route rule.
#[must_use]
pub fn plan_char(
    keymap: &CoreKeymap,
    modifiers: LayoutModifiers,
    character: char,
    group: u8,
    keys_held: bool,
) -> CharPlan {
    let Some(keysym) = char_to_keysym(character) else {
        return CharPlan::Refuse;
    };
    let probe = keymap.probe(character, group, modifiers.altgr.is_some());
    match route_char(character, probe.map(|(probe, _)| probe), keys_held, false) {
        CharRoute::Key { shift, altgr } => {
            let Some((_, key)) = probe else {
                return CharPlan::Borrow(keysym);
            };
            let mut held = Vec::new();
            if shift {
                match modifiers.shift {
                    Some(code) => held.push(code),
                    None => return CharPlan::Borrow(keysym),
                }
            }
            if altgr {
                match modifiers.altgr {
                    Some(code) => held.push(code),
                    None => return CharPlan::Borrow(keysym),
                }
            }
            let mut edges: Vec<KeyEdge> = held.iter().map(|code| (*code, true)).collect();
            edges.push((key, true));
            edges.push((key, false));
            edges.extend(held.iter().rev().map(|code| (*code, false)));
            CharPlan::Keys(edges)
        }
        CharRoute::Text => CharPlan::Borrow(keysym),
    }
}

/// A borrowed key.
#[derive(Debug, Clone, Copy)]
struct Borrowed {
    evdev: u16,
    keysym: Option<u32>,
    used: Option<Instant>,
}

/// What became of a commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct X11TextReport {
    /// Characters typed by their key.
    pub by_key: u32,
    /// Characters typed by a borrowed key.
    pub borrowed: u32,
    /// Characters not typed.
    pub refused: u32,
}

/// The borrowed keys due back at `now`: every carrying key with `all`, else
/// those unused for [`BORROW_RETURN_AFTER`].
fn due_for_return(borrowed: &[Borrowed], now: Instant, all: bool) -> Vec<u16> {
    borrowed
        .iter()
        .filter(|key| {
            key.keysym.is_some()
                && (all
                    || key
                        .used
                        .is_none_or(|used| now.duration_since(used) >= BORROW_RETURN_AFTER))
        })
        .map(|key| key.evdev)
        .collect()
}

/// Turns off, in the X server at `display` (authenticated from
/// `xauthority`), the input devices whose `Device Node` is one of `nodes`,
/// over a short-lived connection of its own that shares no lock with
/// committed text; returns how many it turned off. Waits at most `budget`;
/// a worker still running then changes nothing more, so it never touches a
/// device that later takes a freed node.
///
/// # Errors
///
/// When the server cannot be reached, refuses, or does not answer within
/// `budget`.
pub(crate) fn turn_off_devices(
    target: &SessionDisplay,
    nodes: Vec<String>,
    budget: std::time::Duration,
) -> Result<usize, String> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let target = target.clone();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let (sender, receiver) = std::sync::mpsc::channel();
    let worker_stop = std::sync::Arc::clone(&stop);
    std::thread::Builder::new()
        .name("arcen-x11-input-off".into())
        .spawn(move || {
            let off = |connection: &RustConnection| {
                if worker_stop.load(Ordering::SeqCst) {
                    return Err("stopped".to_owned());
                }
                crate::session::console::set_x_devices_enabled_unless(
                    connection,
                    &nodes,
                    false,
                    &worker_stop,
                )
            };
            let result = Session::connect(&target).and_then(|session| off(&session.connection));
            let _ = sender.send(result);
        })
        .map_err(|error| format!("X input teardown: {error}"))?;
    let answer = receiver.recv_timeout(budget);
    stop.store(true, Ordering::SeqCst);
    answer
        .map_err(|_| "the X server did not answer in time".to_owned())?
        .map(|changed| changed.len())
}

/// The session's connection to its X server for committed text, with a
/// watcher that gives borrowed keys back once they have been idle.
pub struct X11Text {
    session: std::sync::Arc<std::sync::Mutex<Session>>,
    caps: std::sync::Arc<std::sync::Mutex<Option<CapsSample>>>,
    stop: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

/// The X server's Caps Lock as the watcher last read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsSample {
    /// The core Lock modifier was on.
    pub lock_on: bool,
    /// The Caps Lock key typed `Caps_Lock` ([`CoreKeymap::caps_key_is_caps_lock`]).
    pub caps_key: bool,
    /// When the X server answered.
    pub at: Instant,
}

impl std::fmt::Debug for X11Text {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("X11Text").finish_non_exhaustive()
    }
}

impl X11Text {
    /// Connects to `target` (see [`Session::connect`]) and starts the
    /// watcher, which also sends the session's layout to `notices` now and
    /// whenever it changes.
    ///
    /// # Errors
    ///
    /// When the display cannot be reached or refuses the connection.
    pub(crate) fn connect(
        target: &SessionDisplay,
        notices: tokio::sync::mpsc::Sender<String>,
    ) -> Result<Self, String> {
        use std::sync::{Arc, Condvar, Mutex};
        let session = Arc::new(Mutex::new(Session::connect(target)?));
        let mut layout = LayoutNotices {
            sender: notices,
            notices: arcen_input::text::host_layout::HostKeymapNotices::default(),
        };
        let caps = Arc::new(Mutex::new(None));
        if let Ok(mut session) = session.lock() {
            session.offer_layout(&mut layout);
            session.pin_function_keys();
            let caps_key = session.caps_key_is_caps_lock();
            session.sample_caps(&caps, caps_key);
        }
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let watcher = {
            let session = Arc::clone(&session);
            let caps = Arc::clone(&caps);
            let stop = Arc::clone(&stop);
            let mut ticks = 0_u32;
            let mut caps_key = caps
                .lock()
                .ok()
                .and_then(|sample| *sample)
                .is_some_and(|sample: CapsSample| sample.caps_key);
            std::thread::Builder::new()
                .name("arcen-x11-text-return".into())
                .spawn(move || loop {
                    let (stopped, wake) = &*stop;
                    let Ok(guard) = stopped.lock() else { return };
                    let Ok((guard, _)) = wake.wait_timeout_while(guard, RETURN_TICK, |stop| !*stop)
                    else {
                        return;
                    };
                    if *guard {
                        return;
                    }
                    drop(guard);
                    // The commit in progress, if any, holds the session:
                    // keys are never given back in the middle of one.
                    if let Ok(mut session) = session.lock() {
                        session.return_borrowed(Instant::now(), false);
                        ticks = ticks.wrapping_add(1);
                        if ticks % LAYOUT_TICKS == 0 {
                            session.offer_layout(&mut layout);
                            session.pin_function_keys();
                            caps_key = session.caps_key_is_caps_lock();
                        }
                        session.sample_caps(&caps, caps_key);
                    }
                })
                .map_err(|error| format!("committed-text watcher: {error}"))?
        };
        Ok(Self {
            session,
            caps,
            stop,
            watcher: Some(watcher),
        })
    }

    /// The X server's Caps Lock as the watcher last read it (at connect,
    /// then every [`RETURN_TICK`]); never waits for the X server.
    #[must_use]
    pub fn caps_sample(&self) -> Option<CapsSample> {
        self.caps.lock().ok().and_then(|sample| *sample)
    }

    /// Makes the function key above F12 with evdev code `evdev` type its
    /// own keysym (`F13` … `F24`) before it is pressed, should the session
    /// have reloaded its layout since attach; nothing for any other key.
    /// Given back when the session ends.
    ///
    /// # Errors
    ///
    /// When the X server stops answering.
    pub fn pin_function_key(&mut self, evdev: u16) -> Result<(), String> {
        // Every other key goes on without the session's lock, which the
        // watcher holds while it waits for the X server.
        if function_keysym(evdev).is_none() {
            return Ok(());
        }
        self.session
            .lock()
            .map_err(|_| "committed-text session poisoned".to_owned())?
            .pin_function_key(evdev)
    }

    /// Types `text`; see [`Session::type_text`].
    ///
    /// # Errors
    ///
    /// When the X server stops answering.
    pub fn type_text(
        &mut self,
        text: &str,
        keys_held: bool,
        emit: &mut dyn FnMut(KeyEdge) -> Result<(), String>,
    ) -> Result<X11TextReport, String> {
        self.session
            .lock()
            .map_err(|_| "committed-text session poisoned".to_owned())?
            .type_text(text, keys_held, emit)
    }
}

impl Drop for X11Text {
    fn drop(&mut self) {
        let (stopped, wake) = &*self.stop;
        if let Ok(mut stopped) = stopped.lock() {
            *stopped = true;
        }
        wake.notify_all();
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        if let Ok(mut session) = self.session.lock() {
            session.return_borrowed(Instant::now(), true);
            session.unpin_function_keys();
            let _ = session.connection.flush();
        }
    }
}

/// A function key above F12 made to type its own keysym, and the symbols it
/// had.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PinnedKey {
    evdev: u16,
    original: Vec<u32>,
}

/// What pressing a function key above F12 needs first.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PinPlan {
    /// The key already types its keysym, or is not a function key.
    Nothing,
    /// The key must be given its keysym; these are its symbols now.
    Pin { keysym: u32, original: Vec<u32> },
}

impl CoreKeymap {
    fn pin_plan(&self, evdev: u16) -> PinPlan {
        let (Some(keysym), Some(syms)) = (function_keysym(evdev), self.syms_of_evdev(evdev)) else {
            return PinPlan::Nothing;
        };
        if syms.first() == Some(&keysym) {
            return PinPlan::Nothing;
        }
        PinPlan::Pin {
            keysym,
            original: syms.to_vec(),
        }
    }
}

/// The X connection, the keys it has borrowed and the function keys it
/// made type their own keysyms.
struct Session {
    connection: RustConnection,
    root: u32,
    borrowed: Vec<Borrowed>,
    pinned: Vec<PinnedKey>,
    per_keycode: u8,
}

impl Session {
    /// Connects to the session's X server as root with the session's own
    /// cookie, through the one Linux connector
    /// ([`crate::session::console::connect`]): the authority file is opened
    /// without following a link, proved on the opened file and read within
    /// a bound, and the cookie goes only to an X server the socket's peer
    /// credentials prove. Nothing is read from the environment.
    fn connect(target: &SessionDisplay) -> Result<Self, String> {
        let connection = crate::session::console::connect(target)?;
        let root = connection
            .setup()
            .roots
            .first()
            .ok_or("X screen missing")?
            .root;
        Ok(Self {
            connection,
            root,
            borrowed: Vec::new(),
            pinned: Vec::new(),
            per_keycode: 2,
        })
    }

    fn keymap(&self) -> Result<CoreKeymap, String> {
        let setup = self.connection.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let reply = self
            .connection
            .get_keyboard_mapping(min, max - min + 1)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        Ok(CoreKeymap::new(
            min,
            reply.keysyms_per_keycode,
            reply.keysyms,
        ))
    }

    /// The layouts the server's keymap was built from (`_XKB_RULES_NAMES`);
    /// empty when the server does not say.
    fn layouts(&self) -> Vec<String> {
        use x11rb::protocol::xproto::AtomEnum;
        let Ok(Ok(atom)) = self
            .connection
            .intern_atom(true, XKB_RULES_NAMES)
            .map(|cookie| cookie.reply())
        else {
            return Vec::new();
        };
        if atom.atom == x11rb::NONE {
            return Vec::new();
        }
        self.connection
            .get_property(false, self.root, atom.atom, AtomEnum::STRING, 0, 1024)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| xkb_rules_layouts(&reply.value))
            .unwrap_or_default()
    }

    /// Reads the session's layout and offers it to `notices`.
    fn offer_layout(&self, notices: &mut LayoutNotices) {
        let read = self.keymap().and_then(|keymap| {
            let (group, _) = self.state()?;
            Ok(host_keymap(&keymap, self.layouts(), group, 0))
        });
        match read {
            Ok(notice) => notices.offer(notice),
            Err(error) => {
                tracing::debug!(target: "input", %error, "session keyboard layout not read");
            }
        }
    }

    /// The core state: the active group and whether Caps Lock is on.
    fn state(&self) -> Result<(u8, bool), String> {
        let reply = self
            .connection
            .query_pointer(self.root)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        let mask = u16::from(reply.mask);
        let group = u8::try_from((mask >> 13) & 0x3).unwrap_or(0);
        Ok((group, mask & LOCK_MASK != 0))
    }

    /// Whether the session's keymap types `Caps_Lock` on the Caps Lock key;
    /// `false` when the X server does not answer.
    fn caps_key_is_caps_lock(&self) -> bool {
        self.keymap()
            .is_ok_and(|keymap| keymap.caps_key_is_caps_lock())
    }

    /// Reads the Lock modifier into `caps` (unchanged when the X server does
    /// not answer). The cache's lock is held only to store the sample.
    fn sample_caps(&self, caps: &std::sync::Mutex<Option<CapsSample>>, caps_key: bool) {
        if let Ok((_, lock_on)) = self.state() {
            let sample = CapsSample {
                lock_on,
                caps_key,
                at: Instant::now(),
            };
            if let Ok(mut cached) = caps.lock() {
                *cached = Some(sample);
            }
        }
    }

    fn sync(&self) -> Result<(), String> {
        self.connection
            .get_input_focus()
            .map_err(|error| error.to_string())?
            .reply()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn map_key(&self, evdev: u16, keysym: u32) -> Result<(), String> {
        let keycode = u8::try_from(evdev + 8).map_err(|_| "keycode out of range")?;
        let keysyms = vec![keysym; usize::from(self.per_keycode)];
        self.connection
            .change_keyboard_mapping(1, keycode, self.per_keycode, &keysyms)
            .map_err(|error| error.to_string())?;
        self.sync()
    }

    /// Makes a function key above F12 type its own keysym before the Deck
    /// presses it (evdev `evdev`); nothing for any other key.
    fn pin_function_key(&mut self, evdev: u16) -> Result<(), String> {
        if function_keysym(evdev).is_none() {
            return Ok(());
        }
        let keymap = self.keymap()?;
        self.pin_on(&keymap, evdev)
    }

    /// Makes F13–F24 type their own keysyms: at attach and again whenever
    /// the session reloads its layout. Done ahead of any press, because a
    /// desktop grabs keys by keycode (GNOME's `XF86Tools`, mic-mute and
    /// touchpad keys) and moves its grabs only once it has read the new
    /// mapping; a key changed at its own press would reach the old grab.
    fn pin_function_keys(&mut self) {
        let Ok(keymap) = self.keymap() else {
            return;
        };
        for evdev in EVDEV_F13..EVDEV_F13 + 12 {
            if let Err(error) = self.pin_on(&keymap, evdev) {
                tracing::debug!(target: "input", %error, evdev, "function key keysym not set");
                return;
            }
        }
    }

    fn pin_on(&mut self, keymap: &CoreKeymap, evdev: u16) -> Result<(), String> {
        let PinPlan::Pin { keysym, original } = keymap.pin_plan(evdev) else {
            return Ok(());
        };
        if !self.pinned.iter().any(|key| key.evdev == evdev) {
            self.pinned.push(PinnedKey { evdev, original });
        }
        self.per_keycode = u8::try_from(keymap.per_keycode().clamp(1, 8)).unwrap_or(2);
        self.map_key(evdev, keysym)
    }

    /// Gives every pinned function key the symbols it had, unless the
    /// session changed it since.
    fn unpin_function_keys(&mut self) {
        if self.pinned.is_empty() {
            return;
        }
        let Ok(keymap) = self.keymap() else {
            return;
        };
        for key in std::mem::take(&mut self.pinned) {
            let current = keymap
                .syms_of_evdev(key.evdev)
                .and_then(|syms| syms.first())
                .copied();
            if current != function_keysym(key.evdev) {
                continue;
            }
            let (Ok(keycode), Ok(per)) = (
                u8::try_from(key.evdev + 8),
                u8::try_from(key.original.len()),
            ) else {
                continue;
            };
            if per > 0 {
                let _ = self
                    .connection
                    .change_keyboard_mapping(1, keycode, per, &key.original);
            }
        }
        let _ = self.sync();
    }

    /// Gives back borrowed keys unused for a while (all of them with
    /// `all`).
    fn return_borrowed(&mut self, now: Instant, all: bool) {
        let returning = due_for_return(&self.borrowed, now, all);
        for evdev in returning {
            if self.map_key(evdev, NO_SYMBOL).is_ok() {
                if let Some(key) = self.borrowed.iter_mut().find(|key| key.evdev == evdev) {
                    key.keysym = None;
                    key.used = None;
                }
            }
        }
    }

    /// Forgets what the server no longer holds: a desktop that reloads its
    /// layout drops borrowed keysyms, and a key it now maps is no longer
    /// free to borrow.
    fn reconcile(&mut self, keymap: &CoreKeymap) {
        self.borrowed.retain_mut(|key| {
            let Some(syms) = keymap.syms_of_evdev(key.evdev) else {
                return false;
            };
            if syms.iter().all(|sym| *sym == NO_SYMBOL) {
                key.keysym = None;
                return true;
            }
            key.keysym
                .is_some_and(|keysym| syms.first() == Some(&keysym))
        });
    }

    /// A key carrying `keysym`, borrowing one if needed; when every key was
    /// used too recently to change, waits (at most [`BORROW_SETTLE`]) for
    /// the longest unused one. `None` when there is no key to borrow.
    fn borrow_settled(&mut self, keysym: u32) -> Result<Option<u16>, String> {
        if let Some(evdev) = self.borrow(keysym, Instant::now())? {
            return Ok(Some(evdev));
        }
        let now = Instant::now();
        let Some(oldest) = self.borrowed.iter().filter_map(|key| key.used).min() else {
            return Ok(None);
        };
        std::thread::sleep(BORROW_SETTLE.saturating_sub(now.duration_since(oldest)));
        self.borrow(keysym, Instant::now())
    }

    /// A key carrying `keysym`: one already carrying it, else a free one,
    /// else the one longest unused once it has settled. `None` when none is
    /// free now.
    fn borrow(&mut self, keysym: u32, now: Instant) -> Result<Option<u16>, String> {
        if let Some(key) = self
            .borrowed
            .iter_mut()
            .find(|key| key.keysym == Some(keysym))
        {
            key.used = Some(now);
            return Ok(Some(key.evdev));
        }
        let candidate = self
            .borrowed
            .iter()
            .enumerate()
            .filter(|(_, key)| {
                key.used
                    .is_none_or(|used| now.duration_since(used) >= BORROW_SETTLE)
            })
            .min_by_key(|(_, key)| key.used)
            .map(|(index, _)| index);
        let Some(index) = candidate else {
            return Ok(None);
        };
        let evdev = self.borrowed[index].evdev;
        self.map_key(evdev, keysym)?;
        self.borrowed[index].keysym = Some(keysym);
        self.borrowed[index].used = Some(now);
        Ok(Some(evdev))
    }

    /// Types `text`, emitting key edges through `emit` one at a time.
    /// `keys_held`: the session holds keys the user pressed, so nothing is
    /// typed by its own key.
    ///
    /// # Errors
    ///
    /// When the X server stops answering; what was typed until then stays
    /// typed.
    fn type_text(
        &mut self,
        text: &str,
        keys_held: bool,
        emit: &mut dyn FnMut(KeyEdge) -> Result<(), String>,
    ) -> Result<X11TextReport, String> {
        let now = Instant::now();
        self.return_borrowed(now, false);
        let keymap = self.keymap()?;
        self.per_keycode = u8::try_from(keymap.per_keycode().clamp(1, 8)).unwrap_or(2);
        if self.borrowed.is_empty() {
            self.borrowed = keymap
                .free_borrowable()
                .into_iter()
                .map(|evdev| Borrowed {
                    evdev,
                    keysym: None,
                    used: None,
                })
                .collect();
        }
        let modifiers = LayoutModifiers {
            shift: keymap.modifier_key(KEYSYM_SHIFT_L),
            altgr: keymap.modifier_key(KEYSYM_ISO_LEVEL3_SHIFT),
        };
        self.reconcile(&keymap);
        let (group, caps) = self.state()?;
        // Caps Lock would change cased characters, typed by key or not: it
        // is turned off around them by the layout's own Caps Lock key.
        let caps_key = keymap.modifier_key(KEYSYM_CAPS_LOCK).filter(|_| {
            caps && text
                .chars()
                .any(|character| character.is_lowercase() || character.is_uppercase())
        });
        if let Some(key) = caps_key {
            emit((key, true))?;
            emit((key, false))?;
        }
        let mut report = X11TextReport::default();
        let result = (|| {
            for character in text.chars() {
                match plan_char(&keymap, modifiers, character, group, keys_held) {
                    CharPlan::Keys(edges) => {
                        for edge in edges {
                            emit(edge)?;
                        }
                        report.by_key += 1;
                    }
                    CharPlan::Borrow(keysym) => match self.borrow_settled(keysym)? {
                        Some(evdev) => {
                            emit((evdev, true))?;
                            emit((evdev, false))?;
                            report.borrowed += 1;
                        }
                        None => report.refused += 1,
                    },
                    CharPlan::Refuse => report.refused += 1,
                }
            }
            Ok::<(), String>(())
        })();
        if let Some(key) = caps_key {
            emit((key, true))?;
            emit((key, false))?;
        }
        result.map(|()| report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PER: u8 = 4;

    /// An X server stand-in on a display number of its own, and an
    /// authority file holding `COOKIE` for it.
    struct StandIn {
        number: u32,
        socket: std::path::PathBuf,
        listener: std::os::unix::net::UnixListener,
        dir: std::path::PathBuf,
    }

    const COOKIE: [u8; 16] = *b"r3-01-test-bytes";

    impl StandIn {
        fn new(tag: u32) -> Self {
            let number = 9_000 + std::process::id() % 800 + tag;
            let socket = std::path::PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
            let _ = std::fs::create_dir_all("/tmp/.X11-unix");
            let _ = std::fs::remove_file(&socket);
            let listener = std::os::unix::net::UnixListener::bind(&socket).expect("listen");
            listener.set_nonblocking(true).expect("non-blocking");
            let dir = std::env::temp_dir().join(format!("arcen-x11-text-{number}"));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("scratch");
            Self {
                number,
                socket,
                listener,
                dir,
            }
        }

        /// Writes the authority file with `mode` and returns the target
        /// naming `path` (the file itself, or a link to it).
        fn target(&self, mode: u32, link: bool) -> SessionDisplay {
            use std::os::unix::fs::PermissionsExt as _;
            let mut entry = 256_u16.to_be_bytes().to_vec();
            let number = self.number.to_string();
            for field in [
                b"pier".as_slice(),
                number.as_bytes(),
                b"MIT-MAGIC-COOKIE-1",
                &COOKIE,
            ] {
                entry.extend(u16::try_from(field.len()).unwrap().to_be_bytes());
                entry.extend(field);
            }
            let file = self.dir.join("Xauthority");
            std::fs::write(&file, entry).expect("authority");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).expect("mode");
            let named = if link {
                let link = self.dir.join("Xauthority.link");
                let _ = std::fs::remove_file(&link);
                std::os::unix::fs::symlink(&file, &link).expect("link");
                link
            } else {
                file
            };
            SessionDisplay {
                display: format!(":{}", self.number),
                number: self.number,
                xauthority: named,
                uid: Some(nix::unistd::geteuid().as_raw()),
            }
        }

        /// Runs `attempt` against this stand-in and returns the cookie the
        /// stand-in was presented, if a connection reached it at all; the
        /// stand-in then hangs up, so an attempt never waits for an answer.
        fn presented(
            &self,
            attempt: impl FnOnce() -> Result<(), String> + Send + 'static,
        ) -> Option<Vec<u8>> {
            let client = std::thread::spawn(attempt);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let presented = loop {
                match self.listener.accept() {
                    Ok((mut server, _)) => {
                        server.set_nonblocking(false).expect("blocking");
                        server
                            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                            .expect("timeout");
                        // The setup request: a 12-byte header, the padded
                        // authorization name, then its data.
                        let mut request = vec![0_u8; 12 + 20 + 16];
                        let read = std::io::Read::read_exact(&mut server, &mut request);
                        break Some(
                            read.map_or_else(|_| Vec::new(), |()| request[32..48].to_vec()),
                        );
                    }
                    Err(_) if client.is_finished() => break None,
                    Err(_) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break None,
                }
            };
            assert!(
                client.join().expect("attempt").is_err(),
                "the stand-in never answers"
            );
            presented
        }
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// R3-01 (#713): committed text and input teardown open the session's
    /// X server through the proving connector. An authority file anyone
    /// may write, or a link put where the file was, is refused before any
    /// connection is made, so its cookie reaches no listener; a proved file
    /// presents its cookie to the proved server.
    #[test]
    fn committed_text_sends_a_cookie_only_from_a_proved_file() {
        let budget = std::time::Duration::from_secs(5);
        let stand_in = StandIn::new(0);
        let target = stand_in.target(0o666, false);
        assert_eq!(
            stand_in.presented(move || Session::connect(&target).map(|_| ())),
            None,
            "committed text sent a world-writable file's cookie"
        );
        let target = stand_in.target(0o666, false);
        assert_eq!(
            stand_in.presented(move || turn_off_devices(&target, Vec::new(), budget).map(|_| ())),
            None,
            "teardown sent a world-writable file's cookie"
        );
        let target = stand_in.target(0o600, true);
        assert_eq!(
            stand_in.presented(move || Session::connect(&target).map(|_| ())),
            None,
            "committed text followed a link to the authority file"
        );
        // The proved file reaches the proved server (this test's own user
        // listens, as the session's own X server would) with its cookie.
        let target = stand_in.target(0o600, false);
        assert_eq!(
            stand_in.presented(move || Session::connect(&target).map(|_| ())),
            Some(COOKIE.to_vec())
        );
    }

    fn set(keysyms: &mut [u32], per: u8, keycode: usize, syms: &[u32]) {
        for (index, sym) in syms.iter().enumerate() {
            keysyms[(keycode - 8) * usize::from(per) + index] = *sym;
        }
    }

    /// A small US-like map with Norwegian-like AltGr keys: keycodes from 8.
    fn keymap(altgr_key: bool) -> CoreKeymap {
        let mut keysyms = vec![NO_SYMBOL; 248 * usize::from(PER)];
        let k = &mut keysyms;
        set(k, PER, 38, &[0x61, 0x41, 0x61, 0x41]);
        set(k, PER, 11, &[0x32, 0x22, 0x32, 0x22]);
        set(k, PER, 50, &[KEYSYM_SHIFT_L, NO_SYMBOL, KEYSYM_SHIFT_L]);
        set(k, PER, 65, &[0x20, NO_SYMBOL, 0x20]);
        set(k, PER, 47, &[0xf8, 0xd8, 0xf8, 0xd8]); // ø Ø
        set(k, PER, 66, &[KEYSYM_CAPS_LOCK]);
        if altgr_key {
            set(k, PER, 108, &[KEYSYM_ISO_LEVEL3_SHIFT]);
        }
        // F13 (evdev 183, keycode 191) is mapped to XF86Tools; F19 is free.
        set(k, PER, 191, &[0x1008_ff81, NO_SYMBOL, 0x1008_ff81]);
        CoreKeymap::new(8, PER, keysyms)
    }

    fn modifiers(map: &CoreKeymap) -> LayoutModifiers {
        LayoutModifiers {
            shift: map.modifier_key(KEYSYM_SHIFT_L),
            altgr: map.modifier_key(KEYSYM_ISO_LEVEL3_SHIFT),
        }
    }

    /// A keymap that puts a typed character or a modifier on the SysRq key
    /// (X keycode 107) never makes the text path press `KEY_SYSRQ`.
    #[test]
    fn the_caps_lock_key_counts_only_while_it_types_caps_lock() {
        assert!(keymap(false).caps_key_is_caps_lock());
        // `caps:escape`, `ctrl:nocaps`, Colemak (BackSpace) on keycode 66.
        for replaced in [0xff1b, 0xffe3, 0xff08] {
            let mut map = keymap(false);
            let per = usize::from(PER);
            map.keysyms[(66 - 8) * per..(66 - 8) * per + per]
                .copy_from_slice(&[replaced, NO_SYMBOL, replaced, NO_SYMBOL]);
            assert!(!map.caps_key_is_caps_lock(), "{replaced:#x}");
        }
        // `caps:swapescape`: Caps_Lock moved to the Escape key.
        let mut map = keymap(false);
        let per = usize::from(PER);
        map.keysyms[(66 - 8) * per] = 0xff1b;
        map.keysyms[per] = KEYSYM_CAPS_LOCK; // keycode 9, Escape
        assert!(!map.caps_key_is_caps_lock());
        assert_eq!(map.modifier_key(KEYSYM_CAPS_LOCK), Some(1));
    }

    #[test]
    fn the_text_path_never_types_or_holds_the_sysrq_key() {
        let mut keysyms = vec![NO_SYMBOL; 248 * usize::from(PER)];
        set(&mut keysyms, PER, 107, &[0x78, 0x58, 0x78, 0x58]);
        set(&mut keysyms, PER, 64, &[KEYSYM_SHIFT_L]);
        let map = CoreKeymap::new(8, PER, keysyms.clone());
        assert!(map.probe('x', 0, true).is_none());
        assert_eq!(map.modifier_key(KEYSYM_SHIFT_L), Some(56));
        set(&mut keysyms, PER, 64, &[NO_SYMBOL]);
        set(&mut keysyms, PER, 107, &[KEYSYM_ISO_LEVEL3_SHIFT]);
        let map = CoreKeymap::new(8, PER, keysyms.clone());
        assert_eq!(map.modifier_key(KEYSYM_ISO_LEVEL3_SHIFT), None);
        // A later key with the modifier is used instead.
        set(&mut keysyms, PER, 108, &[KEYSYM_ISO_LEVEL3_SHIFT]);
        let map = CoreKeymap::new(8, PER, keysyms);
        assert_eq!(map.modifier_key(KEYSYM_ISO_LEVEL3_SHIFT), Some(100));
    }

    #[test]
    fn the_layout_notice_describes_the_active_groups_printable_keys() {
        let mut keysyms = vec![NO_SYMBOL; 248 * usize::from(PER)];
        let k = &mut keysyms;
        // A: a/A in both groups. Apostrophe (keycode 48): ' " in group 1
        // (us), æ Æ in group 2 (no). 2 (keycode 11): no second group.
        // Grave (49): a dead key in group 2. Q (24): only a lower case.
        set(k, PER, 38, &[0x61, 0x41, 0x61, 0x41]);
        set(k, PER, 48, &[0x27, 0x22, 0xe6, 0xc6]);
        set(k, PER, 11, &[0x32, 0x40]);
        set(k, PER, 49, &[0x60, 0x7e, 0xfe50, 0x7e]);
        set(k, PER, 24, &[0x71]);
        let map = CoreKeymap::new(8, PER, keysyms);
        let layouts =
            xkb_rules_layouts(b"evdev\0pc105\0us,no\0,nodeadkeys\0grp:alt_shift_toggle\0");
        assert_eq!(layouts, ["us", "no(nodeadkeys)"]);

        let chars = |notice: &arcen_protocol::messages::HostKeymapMsg, qt_key: u32| {
            notice
                .keys
                .iter()
                .find(|key| key.qt_key == qt_key)
                .map(|key| (key.base.clone(), key.shift.clone()))
        };
        let pair = |base: &str, shift: &str| Some((Some(base.to_owned()), Some(shift.to_owned())));

        let us = host_keymap(&map, layouts.clone(), 0, 3);
        assert_eq!(us.source, X11_KEYMAP_SOURCE);
        assert_eq!(us.generation, 3);
        assert_eq!(us.active_layout.as_deref(), Some("us"));
        assert_eq!(chars(&us, 0x27), pair("'", "\""));
        assert_eq!(chars(&us, 0x41), pair("a", "A"));
        assert_eq!(chars(&us, 0x51), pair("q", "Q"));
        assert_eq!(chars(&us, 0x32), pair("2", "@"));
        // A key the layout maps nothing to is not described.
        assert_eq!(chars(&us, 0x5A), None);

        let no = host_keymap(&map, layouts, 1, 4);
        assert_eq!(no.active_layout.as_deref(), Some("no(nodeadkeys)"));
        assert_eq!(chars(&no, 0x27), pair("æ", "Æ"));
        // No second group on that key: the first group's symbols.
        assert_eq!(chars(&no, 0x32), pair("2", "@"));
        // A dead key types no character.
        assert_eq!(chars(&no, 0x60), Some((None, Some("~".to_owned()))));

        // A third group is named but not described by the core mapping.
        let third = host_keymap(&map, vec!["us".into(), "no".into(), "de".into()], 2, 5);
        assert_eq!(third.active_layout.as_deref(), Some("de"));
        assert!(third.keys.is_empty());
    }

    #[test]
    fn a_layout_notice_is_sent_only_when_the_layout_changes() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        let mut notices = LayoutNotices {
            sender,
            notices: arcen_input::text::host_layout::HostKeymapNotices::default(),
        };
        let map = keymap(false);
        notices.offer(host_keymap(&map, vec!["us".into()], 0, 0));
        notices.offer(host_keymap(&map, vec!["us".into()], 0, 0));
        notices.offer(host_keymap(&map, vec!["gb".into()], 0, 0));
        let generations: Vec<u64> = std::iter::from_fn(|| receiver.try_recv().ok())
            .map(|json| {
                serde_json::from_str::<arcen_protocol::messages::HostKeymapMsg>(&json)
                    .unwrap()
                    .generation
            })
            .collect();
        assert_eq!(generations, [1, 2]);

        // Nobody reads: the full channel is not retried every look.
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let mut unread = LayoutNotices {
            sender,
            notices: arcen_input::text::host_layout::HostKeymapNotices::default(),
        };
        unread.offer(host_keymap(&map, vec!["us".into()], 0, 0));
        unread.offer(host_keymap(&map, vec!["gb".into()], 0, 0));
        for _ in 0..3 {
            unread.offer(host_keymap(&map, vec!["gb".into()], 0, 0));
        }
        assert_eq!(unread.notices.generation(), 2);
    }

    #[test]
    fn keysyms_and_characters_convert_both_ways() {
        assert_eq!(char_to_keysym('a'), Some(0x61));
        assert_eq!(char_to_keysym('ø'), Some(0xf8));
        assert_eq!(char_to_keysym('€'), Some(0x0100_20ac));
        assert_eq!(char_to_keysym('😀'), Some(0x0101_f600));
        assert_eq!(char_to_keysym('\n'), None);
        for character in ['a', 'ø', '€', '😀', 'Ж'] {
            assert_eq!(
                keysym_to_char(char_to_keysym(character).unwrap()),
                Some(character)
            );
        }
        assert_eq!(keysym_to_char(0x20ac), Some('€'));
        // Keysyms with no known character are never matched.
        assert_eq!(keysym_to_char(KEYSYM_SHIFT_L), None);
        assert_eq!(keysym_to_char(0x6c1), None);
    }

    #[test]
    fn layout_characters_are_typed_by_key_with_shift() {
        let map = keymap(false);
        let modifiers = modifiers(&map);
        assert_eq!(modifiers.shift, Some(42));
        assert_eq!(
            plan_char(&map, modifiers, 'a', 0, false),
            CharPlan::Keys(vec![(30, true), (30, false)])
        );
        assert_eq!(
            plan_char(&map, modifiers, 'Ø', 0, false),
            CharPlan::Keys(vec![(42, true), (39, true), (39, false), (42, false)])
        );
        assert_eq!(
            plan_char(&map, modifiers, ' ', 0, false),
            CharPlan::Keys(vec![(57, true), (57, false)])
        );
    }

    #[test]
    fn missing_characters_and_held_keys_borrow_a_key() {
        let map = keymap(false);
        let modifiers = modifiers(&map);
        assert_eq!(
            plan_char(&map, modifiers, 'æ', 0, false),
            CharPlan::Borrow(0xe6)
        );
        assert_eq!(
            plan_char(&map, modifiers, '😀', 0, false),
            CharPlan::Borrow(0x0101_f600)
        );
        // Keys held by the user: nothing by its own key.
        assert_eq!(
            plan_char(&map, modifiers, 'a', 0, true),
            CharPlan::Borrow(0x61)
        );
        assert_eq!(plan_char(&map, modifiers, '\t', 0, false), CharPlan::Refuse);
    }

    #[test]
    fn altgr_levels_need_an_altgr_key() {
        let mut wide = vec![NO_SYMBOL; 248 * 6];
        set(&mut wide, 6, 11, &[0x32, 0x22, 0x32, 0x22, 0x40, NO_SYMBOL]);
        set(&mut wide, 6, 50, &[KEYSYM_SHIFT_L]);
        let without = CoreKeymap::new(8, 6, wide.clone());
        assert_eq!(
            plan_char(&without, modifiers(&without), '@', 0, false),
            CharPlan::Borrow(0x40)
        );
        set(&mut wide, 6, 108, &[KEYSYM_ISO_LEVEL3_SHIFT]);
        let with = CoreKeymap::new(8, 6, wide);
        assert_eq!(
            plan_char(&with, modifiers(&with), '@', 0, false),
            CharPlan::Keys(vec![(100, true), (3, true), (3, false), (100, false)])
        );
    }

    #[test]
    fn the_second_group_is_read_from_its_own_columns() {
        let map = keymap(false);
        let mut keysyms = map.keysyms.clone();
        // Group 2 types 'æ' where group 1 types 'a'.
        keysyms[(38 - 8) * usize::from(PER) + 2] = 0xe6;
        keysyms[(38 - 8) * usize::from(PER) + 3] = 0xc6;
        let map = CoreKeymap::new(8, PER, keysyms);
        let modifiers = modifiers(&map);
        assert_eq!(
            plan_char(&map, modifiers, 'æ', 1, false),
            CharPlan::Keys(vec![(30, true), (30, false)])
        );
        assert_eq!(
            plan_char(&map, modifiers, 'æ', 0, false),
            CharPlan::Borrow(0xe6)
        );
    }

    #[test]
    fn borrowed_keys_go_back_once_idle_and_never_while_recently_used() {
        let now = Instant::now();
        let key = |evdev, keysym, idle: Option<u64>| Borrowed {
            evdev,
            keysym,
            used: idle.map(|ms| now - Duration::from_millis(ms)),
        };
        let borrowed = [
            key(189, Some(0xe6), Some(100)), // just typed (key-up in flight)
            key(190, Some(0xf8), Some(1_999)),
            key(191, Some(0xe5), Some(2_000)), // idle long enough
            key(192, None, Some(5_000)),       // carries nothing
        ];
        assert_eq!(due_for_return(&borrowed, now, false), vec![191]);
        assert_eq!(due_for_return(&borrowed, now, true), vec![189, 190, 191]);
    }

    #[test]
    fn only_free_borrowable_keys_are_borrowed() {
        let map = keymap(false);
        let free = map.free_borrowable();
        assert_eq!(map.modifier_key(KEYSYM_CAPS_LOCK), Some(58));
        assert!(free.contains(&112) && free.contains(&85) && free.contains(&222));
        // F19 is free in this keymap, but a Deck presses it as F19.
        assert!(!free.contains(&189));
        for evdev in free {
            // Never a key the kernel or logind acts on.
            assert!(![99, 116, 142, 143, 205, 247].contains(&evdev));
        }
    }

    /// A Deck's F13–F24 and Menu are keys of their own: the text path never
    /// borrows them, so a held F13 is never remapped under the user.
    #[test]
    fn keys_a_deck_presses_are_never_borrowed() {
        for key in arcen_input::keyboard::host_keys::PC_HOST_KEYS {
            assert!(
                !BORROWABLE_EVDEV.contains(&key.evdev),
                "{} is borrowable",
                key.name
            );
        }
        for evdev in BORROWABLE_EVDEV {
            assert!(function_keysym(evdev).is_none());
            assert!(CoreKeymap::evdev(u8::try_from(evdev + 8).unwrap()).is_some());
        }
    }

    #[test]
    fn function_keys_above_f12_are_pinned_to_their_own_keysyms() {
        assert_eq!(function_keysym(183), Some(0xffca));
        assert_eq!(function_keysym(194), Some(0xffd5));
        assert_eq!(function_keysym(182), None);
        assert_eq!(function_keysym(195), None);
        let map = keymap(false);
        // F13 carries XF86Tools: pinned, and its symbols kept for later.
        assert_eq!(
            map.pin_plan(183),
            PinPlan::Pin {
                keysym: 0xffca,
                original: vec![0x1008_ff81, NO_SYMBOL, 0x1008_ff81, NO_SYMBOL],
            }
        );
        // F19 carries nothing: pinned too.
        assert!(matches!(
            map.pin_plan(189),
            PinPlan::Pin { keysym: 0xffd0, .. }
        ));
        // A key that already types F13, and keys that are no F13–F24.
        let mut keysyms = map.keysyms.clone();
        set(&mut keysyms, PER, 191, &[0xffca, 0xffca]);
        let pinned = CoreKeymap::new(8, PER, keysyms);
        assert_eq!(pinned.pin_plan(183), PinPlan::Nothing);
        assert_eq!(map.pin_plan(30), PinPlan::Nothing);
        assert_eq!(map.pin_plan(127), PinPlan::Nothing);
    }
}
