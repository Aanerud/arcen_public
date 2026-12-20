// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The window menu bar (PARITY §23 Q-1): the shared command model
//! (`arcen_deck_core::screens::menu`) as a Win32 menu, each item showing its
//! chord the PC way. A click queues the item's [`MenuCommand`] and wakes the
//! UI, which applies it on its own pass, like the Mac's `NSMenu` target.
//! At its right end the bar says who has the keyboard ("Keyboard: Z8
//! (Ctrl+Alt+Home to release)"); clicking it gives the keyboard away or
//! back.

use std::sync::{Mutex, OnceLock};

use arcen_deck_core::screens::menu::{MenuCommand, MenuEntry, deck_menus};
use arcen_deck_core::screens::wording::{DeckPlatform, chord};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateMenu, CreatePopupMenu, DeleteMenu, DrawMenuBar, EnableMenuItem,
    GetMenuItemCount, HMENU, InsertMenuW, MF_BYCOMMAND, MF_BYPOSITION, MF_CHECKED, MF_ENABLED,
    MF_GRAYED, MF_POPUP, MF_RIGHTJUSTIFY, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, ModifyMenuW,
    SetMenu, WM_COMMAND,
};
use windows::core::HSTRING;

/// Menu item ids start here (id = `FIRST_ID` + index into the command list).
const FIRST_ID: usize = 0x4100;
/// The keyboard indicator at the bar's right end.
const STATUS_ID: usize = FIRST_ID - 1;
/// Share Display… and the reason line under it (ADR 0037).
const SHARE_ID: usize = FIRST_ID - 2;
const SHARE_NOTE_ID: usize = FIRST_ID - 3;
const SUBCLASS_ID: usize = 0x4152_4d42; // "ARMB"
/// The Devices menu's boxes: id = `FIRST_DEVICE_ID` + the device's id in
/// the session (menu ids are 16 bits).
const FIRST_DEVICE_ID: usize = 0x6000;
const MAX_DEVICE_IDS: usize = 0x1000;
/// The Devices menu's lines that are not boxes.
const DEVICE_LINE_ID: usize = FIRST_DEVICE_ID - 1;

struct Installed {
    commands: Vec<MenuCommand>,
    wake: Box<dyn Fn() + Send + Sync>,
}

static INSTALLED: OnceLock<Installed> = OnceLock::new();
static QUEUE: Mutex<Vec<MenuCommand>> = Mutex::new(Vec::new());
/// Each box of the Devices menu as shown: its device's id and its tick.
static DEVICE_BOXES: Mutex<Vec<(u16, bool)>> = Mutex::new(Vec::new());

/// The window's menu bar.
#[derive(Debug)]
pub(super) struct MenuBar {
    hwnd: HWND,
    menu: HMENU,
    session_active: Option<bool>,
    /// The keyboard indicator's text now.
    status: String,
    /// The keyboard switch's chord the keyboard item shows.
    switch: arcen_input::keyboard::KeyboardSwitchChord,
    /// The Devices menu, and what it shows now.
    devices: HMENU,
    devices_shown: Option<Option<arcen_deck_core::session_devices::DevicesMenu>>,
    /// The Connection menu and the place Share Display… takes in it.
    share_menu: HMENU,
    share_at: u32,
    share_shown: arcen_deck_core::share::ShareButton,
}

fn wide(text: &str) -> HSTRING {
    HSTRING::from(text)
}

impl MenuBar {
    /// Builds the menus on `hwnd` and starts routing their clicks. `wake`
    /// is called (from the window's thread) after a click is queued.
    pub(super) fn install(
        hwnd: HWND,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let mut commands = Vec::new();
        let mut devices = HMENU::default();
        let mut share_menu = HMENU::default();
        let mut share_at = 0;
        // SAFETY: plain Win32 menu construction on the window's thread; the
        // menu handles are owned by the window once `SetMenu` succeeds.
        let menu = unsafe {
            let bar = CreateMenu().map_err(|error| format!("CreateMenu: {error}"))?;
            for menu in deck_menus(DeckPlatform::Pc, false) {
                let popup =
                    CreatePopupMenu().map_err(|error| format!("CreatePopupMenu: {error}"))?;
                for entry in &menu.entries {
                    match entry {
                        MenuEntry::Separator => {
                            AppendMenuW(popup, MF_SEPARATOR, 0, None)
                                .map_err(|error| format!("AppendMenuW: {error}"))?;
                        }
                        MenuEntry::Command(command) => {
                            append_command(popup, *command, &mut commands)?;
                        }
                        // Filled by the session (`set_devices`).
                        MenuEntry::Devices => devices = popup,
                        // Put in, or left out, by the session (`set_share`).
                        MenuEntry::Share => {
                            share_menu = popup;
                            share_at = u32::try_from(GetMenuItemCount(popup)).unwrap_or(0);
                        }
                        MenuEntry::Submenu {
                            title,
                            commands: items,
                        } => {
                            let submenu = CreatePopupMenu()
                                .map_err(|error| format!("CreatePopupMenu: {error}"))?;
                            for command in *items {
                                append_command(submenu, *command, &mut commands)?;
                            }
                            AppendMenuW(popup, MF_POPUP, submenu.0 as usize, &wide(title))
                                .map_err(|error| format!("AppendMenuW: {error}"))?;
                        }
                    }
                }
                AppendMenuW(bar, MF_POPUP, popup.0 as usize, &wide(menu.title))
                    .map_err(|error| format!("AppendMenuW: {error}"))?;
            }
            // The keyboard indicator, empty until a session starts.
            AppendMenuW(
                bar,
                MF_STRING | MF_RIGHTJUSTIFY | MF_GRAYED,
                STATUS_ID,
                &wide(" "),
            )
            .map_err(|error| format!("AppendMenuW: {error}"))?;
            SetMenu(hwnd, bar).map_err(|error| format!("SetMenu: {error}"))?;
            bar
        };
        INSTALLED
            .set(Installed {
                commands,
                wake: Box::new(wake),
            })
            .map_err(|_| "the menu bar is already installed".to_owned())?;
        // SAFETY: `menu_proc` only reads the static command list and the
        // queue; the subclass lives as long as the window.
        if !unsafe { SetWindowSubclass(hwnd, Some(menu_proc), SUBCLASS_ID, 0) }.as_bool() {
            return Err("SetWindowSubclass(menu) failed".to_owned());
        }
        Ok(Self {
            hwnd,
            menu,
            session_active: None,
            status: String::new(),
            switch: arcen_input::keyboard::KeyboardSwitchChord::DEFAULT,
            devices,
            devices_shown: None,
            share_menu,
            share_at,
            share_shown: arcen_deck_core::share::ShareButton::Hidden,
        })
    }

    /// Puts Share Display… in the Connection menu as the session's Pier
    /// allows: left out, greyed with its reason under it, or enabled.
    pub(super) fn set_share(&mut self, button: &arcen_deck_core::share::ShareButton) {
        use arcen_deck_core::share::ShareButton;
        if &self.share_shown == button || self.share_menu.is_invalid() {
            return;
        }
        // SAFETY: the Connection menu belongs to this window, on its thread.
        unsafe {
            let _ = DeleteMenu(self.share_menu, SHARE_ID as u32, MF_BYCOMMAND);
            let _ = DeleteMenu(self.share_menu, SHARE_NOTE_ID as u32, MF_BYCOMMAND);
            let title = wide(MenuCommand::ShareDisplay.title(DeckPlatform::Pc));
            match button {
                ShareButton::Hidden => {}
                ShareButton::Offered => {
                    let _ = InsertMenuW(
                        self.share_menu,
                        self.share_at,
                        MF_BYPOSITION | MF_STRING | MF_ENABLED,
                        SHARE_ID,
                        &title,
                    );
                }
                ShareButton::Blocked { reason } => {
                    let _ = InsertMenuW(
                        self.share_menu,
                        self.share_at,
                        MF_BYPOSITION | MF_STRING | MF_GRAYED,
                        SHARE_ID,
                        &title,
                    );
                    let _ = InsertMenuW(
                        self.share_menu,
                        self.share_at + 1,
                        MF_BYPOSITION | MF_STRING | MF_GRAYED,
                        SHARE_NOTE_ID,
                        &wide(&format!("    {reason}")),
                    );
                }
            }
            let _ = DrawMenuBar(self.hwnd);
        }
        self.share_shown = button.clone();
    }

    /// Fills the Devices menu: the quiet first line, then one box per
    /// device with its short line under it (the shared
    /// `arcen_deck_core::session_devices::DevicesMenu`); `None` outside a
    /// session.
    pub(super) fn set_devices(
        &mut self,
        menu: Option<arcen_deck_core::session_devices::DevicesMenu>,
    ) {
        if self.devices_shown.as_ref() == Some(&menu) || self.devices.is_invalid() {
            return;
        }
        let mut boxes = Vec::new();
        // SAFETY: the Devices menu belongs to this window, on its thread.
        unsafe {
            while GetMenuItemCount(self.devices) > 0 {
                if DeleteMenu(self.devices, 0, MF_BYPOSITION).is_err() {
                    break;
                }
            }
            let lead = menu.as_ref().map_or(
                arcen_deck_core::session_devices::NOT_CONNECTED_LINE,
                |menu| menu.lead.as_str(),
            );
            let _ = AppendMenuW(
                self.devices,
                MF_STRING | MF_GRAYED,
                DEVICE_LINE_ID,
                &wide(lead),
            );
            for device in menu.iter().flat_map(|menu| &menu.devices) {
                let index = usize::from(device.id);
                let id = if index < MAX_DEVICE_IDS {
                    boxes.push((device.id, device.ticked));
                    FIRST_DEVICE_ID + index
                } else {
                    DEVICE_LINE_ID
                };
                let flags = MF_STRING
                    | if device.ticked {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    }
                    | if device.enabled && id != DEVICE_LINE_ID {
                        MF_ENABLED
                    } else {
                        MF_GRAYED
                    };
                let _ = AppendMenuW(self.devices, flags, id, &wide(&device.name));
                if let Some(line) = &device.line {
                    let _ = AppendMenuW(
                        self.devices,
                        MF_STRING | MF_GRAYED,
                        DEVICE_LINE_ID,
                        &wide(&format!("    {line}")),
                    );
                }
            }
            let _ = DrawMenuBar(self.hwnd);
        }
        if let Ok(mut shown) = DEVICE_BOXES.lock() {
            *shown = boxes;
        }
        self.devices_shown = Some(menu);
    }

    /// Shows the keyboard switch's chord beside its item (Settings ▸ Input
    /// ▸ Keyboard switch).
    pub(super) fn set_switch_chord(&mut self, switch: arcen_input::keyboard::KeyboardSwitchChord) {
        if self.switch == switch {
            return;
        }
        self.switch = switch;
        let Some(index) = INSTALLED.get().and_then(|installed| {
            installed
                .commands
                .iter()
                .position(|command| *command == MenuCommand::ToggleKeyboardCapture)
        }) else {
            return;
        };
        let text = format!(
            "{}\t{}",
            MenuCommand::ToggleKeyboardCapture.title(DeckPlatform::Pc),
            switch.pc_text()
        );
        let id = FIRST_ID + index;
        // SAFETY: the menu belongs to this window, on its thread; the item
        // is found by its command id in any submenu.
        unsafe {
            let _ = ModifyMenuW(
                self.menu,
                u32::try_from(id).unwrap_or(0),
                MF_BYCOMMAND | MF_STRING,
                id,
                &wide(&text),
            );
        }
    }

    /// Says who has the keyboard (`""`: no session).
    pub(super) fn set_keyboard_status(&mut self, status: &str) {
        if self.status == status {
            return;
        }
        status.clone_into(&mut self.status);
        let (text, state) = if status.is_empty() {
            (" ", MF_GRAYED)
        } else {
            (status, MF_ENABLED)
        };
        // SAFETY: the menu belongs to this window, on its thread.
        unsafe {
            let _ = ModifyMenuW(
                self.menu,
                u32::try_from(STATUS_ID).unwrap_or(0),
                MF_BYCOMMAND | MF_STRING | MF_RIGHTJUSTIFY | state,
                STATUS_ID,
                &wide(text),
            );
            let _ = DrawMenuBar(self.hwnd);
        }
    }

    /// Shows the bar (windowed) or takes it off the window (fullscreen,
    /// where the connection bar lists the same commands).
    pub(super) fn set_shown(&self, shown: bool) {
        // SAFETY: the menu belongs to this window, on its thread; taking it
        // off does not destroy it.
        let _ = unsafe { SetMenu(self.hwnd, if shown { self.menu } else { HMENU::default() }) };
    }

    /// Greys out what means nothing without a session.
    pub(super) fn set_session_active(&mut self, active: bool) {
        if self.session_active == Some(active) {
            return;
        }
        self.session_active = Some(active);
        let Some(installed) = INSTALLED.get() else {
            return;
        };
        for (index, command) in installed.commands.iter().enumerate() {
            // The health overlay is not drawn on Windows yet: greyed, and its
            // title says so.
            let enabled = !matches!(command, MenuCommand::ToggleHealth)
                && (active || command.available_without_session());
            let flags = MF_BYCOMMAND | if enabled { MF_ENABLED } else { MF_GRAYED };
            // SAFETY: the menu belongs to this window, on its thread.
            unsafe {
                let _ = EnableMenuItem(
                    self.menu,
                    u32::try_from(FIRST_ID + index).unwrap_or(0),
                    flags,
                );
            }
        }
        // SAFETY: as above.
        let _ = unsafe { DrawMenuBar(self.hwnd) };
    }
}

/// Appends one command, with its chord, to `popup`.
///
/// # Safety
///
/// `popup` is a menu this thread created and still owns.
unsafe fn append_command(
    popup: HMENU,
    command: MenuCommand,
    commands: &mut Vec<MenuCommand>,
) -> Result<(), String> {
    let mut text = command.title(DeckPlatform::Pc).to_owned();
    if let Some(shortcut) = command.shortcut() {
        let keys = chord(DeckPlatform::Pc, shortcut);
        if !keys.is_empty() {
            text.push('\t');
            text.push_str(&keys);
        }
    }
    let id = FIRST_ID + commands.len();
    commands.push(command);
    // SAFETY: the caller's menu, on its thread.
    unsafe { AppendMenuW(popup, MF_STRING, id, &wide(&text)) }
        .map_err(|error| format!("AppendMenuW: {error}"))
}

/// The commands clicked since the last call.
pub(super) fn drain() -> Vec<MenuCommand> {
    QUEUE
        .lock()
        .map(|mut queue| std::mem::take(&mut *queue))
        .unwrap_or_default()
}

unsafe extern "system" fn menu_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass: usize,
    _data: usize,
) -> LRESULT {
    // A menu's WM_COMMAND has 0 in the high word of wParam.
    if message == WM_COMMAND && wparam.0 & 0xffff_0000 == 0 {
        let id = wparam.0 & 0xffff;
        if id == SHARE_ID
            && let Some(installed) = INSTALLED.get()
        {
            if let Ok(mut queue) = QUEUE.lock() {
                queue.push(MenuCommand::ShareDisplay);
            }
            (installed.wake)();
            return LRESULT(0);
        }
        if id == STATUS_ID
            && let Some(installed) = INSTALLED.get()
        {
            if let Ok(mut queue) = QUEUE.lock() {
                queue.push(MenuCommand::ToggleKeyboardCapture);
            }
            (installed.wake)();
            return LRESULT(0);
        }
        if let Some(installed) = INSTALLED.get()
            && (FIRST_DEVICE_ID..FIRST_DEVICE_ID + MAX_DEVICE_IDS).contains(&id)
        {
            // The box as shown: a click asks for the other state.
            let clicked = u16::try_from(id - FIRST_DEVICE_ID).ok().and_then(|device| {
                DEVICE_BOXES.lock().ok().and_then(|boxes| {
                    boxes
                        .iter()
                        .find(|(shown, _)| *shown == device)
                        .map(|(_, ticked)| MenuCommand::SetDevice {
                            id: device,
                            on: !ticked,
                        })
                })
            });
            if let Some(command) = clicked
                && let Ok(mut queue) = QUEUE.lock()
            {
                queue.push(command);
            }
            (installed.wake)();
            return LRESULT(0);
        }
        if let Some(installed) = INSTALLED.get()
            && let Some(command) = id
                .checked_sub(FIRST_ID)
                .and_then(|index| installed.commands.get(index))
        {
            let command = match command {
                MenuCommand::Quit { .. } => MenuCommand::Quit {
                    from_keyboard: false,
                },
                other => *other,
            };
            if let Ok(mut queue) = QUEUE.lock() {
                queue.push(command);
            }
            (installed.wake)();
            return LRESULT(0);
        }
    }
    // SAFETY: forwarding the message unchanged down the subclass chain.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}
