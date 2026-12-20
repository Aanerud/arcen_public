// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use std::sync::{Mutex, OnceLock};

/// Actions the native macOS menu bar dispatches back into the egui app: the
/// shared command model (`arcen_deck_core::screens::menu`).
///
/// The menu items live in AppKit and fire on the main thread; each one queues
/// a command here that `ArcenApp` drains once per frame in `logic()`. This
/// is what lets the single native menu drive the session (there is no longer a
/// duplicate in-app menu bar in the viewer).
pub use arcen_deck_core::screens::menu::MenuCommand;

static MENU_COMMANDS: Mutex<Vec<MenuCommand>> = Mutex::new(Vec::new());

/// The egui context whose root viewport drains `MENU_COMMANDS`. A menu item
/// can fire while the Deck is idle (no session polling, no pending repaint);
/// without a wake the command would wait for the next unrelated UI event.
static MENU_WAKER: OnceLock<egui::Context> = OnceLock::new();

/// Registers the context that menu commands wake. The first registration
/// wins: eframe gives the app one context for its lifetime.
pub fn set_waker(ctx: &egui::Context) {
    let _ = MENU_WAKER.set(ctx.clone());
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn push_menu_command(command: MenuCommand) {
    if let Ok(mut queue) = MENU_COMMANDS.lock() {
        queue.push(command);
    }
    if let Some(ctx) = MENU_WAKER.get() {
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }
}

/// Drain the menu commands queued since the previous frame. Called from the
/// egui app's `logic()` so menu clicks are applied on the UI thread.
pub fn drain_menu_commands() -> Vec<MenuCommand> {
    MENU_COMMANDS
        .lock()
        .map(|mut queue| std::mem::take(&mut *queue))
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{push_menu_command, MenuCommand};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, Sel};
    use objc2::sel;
    use objc2::{define_class, msg_send, AnyThread, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSEventModifierFlags, NSEventType, NSMenu,
        NSMenuItem,
    };
    use objc2_foundation::{MainThreadMarker, NSActivityOptions, NSProcessInfo, NSString};

    const APP_NAME: &str = "Arcen Deck";

    /// A command's title in the shared command model, as this Mac shows it.
    fn title(command: MenuCommand) -> &'static str {
        command.title(arcen_deck_core::screens::wording::DeckPlatform::Mac)
    }
    const VIEW_MENU_TITLE: &str = "View\u{200B}";

    define_class!(
        // Stateless AppKit target for the native menu items. Each action
        // method queues a `MenuCommand`; the egui app drains the queue. The
        // instance is leaked in `install()` because NSMenuItem holds its
        // target unretained and it must outlive the menu.
        #[unsafe(super(NSObject))]
        #[name = "ArcenMenuTarget"]
        struct MenuTarget;

        impl MenuTarget {
            #[unsafe(method(arcenQuit:))]
            fn quit(&self, _sender: *mut AnyObject) {
                // Asked here, while the event that fired the item is still
                // current: by the next frame a quick tap is already let go.
                let from_keyboard = MainThreadMarker::new().is_some_and(|mtm| {
                    NSApplication::sharedApplication(mtm)
                        .currentEvent()
                        .is_some_and(|event| event.r#type() == NSEventType::KeyDown)
                });
                push_menu_command(MenuCommand::Quit { from_keyboard });
            }

            #[unsafe(method(arcenToggleHealth:))]
            fn toggle_health(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::ToggleHealth);
            }

            #[unsafe(method(arcenToggleStreamStats:))]
            fn toggle_stream_stats(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::ToggleStreamStats);
            }

            #[unsafe(method(arcenToggleLosslessTiles:))]
            fn toggle_lossless_tiles(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::ToggleLosslessTiles);
            }

            #[unsafe(method(arcenDisconnect:))]
            fn disconnect(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::Disconnect);
            }

            #[unsafe(method(arcenShareDisplay:))]
            fn share_display(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::ShareDisplay);
            }

            #[unsafe(method(arcenReleaseModifiers:))]
            fn release_modifiers(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::ReleaseModifiers);
            }

            #[unsafe(method(arcenToggleFullscreen:))]
            fn toggle_fullscreen(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::ToggleFullscreen);
            }

            #[unsafe(method(arcenPasteAsKeystrokes:))]
            fn paste_as_keystrokes(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::PasteAsKeystrokes);
            }

            #[unsafe(method(arcenStopTyping:))]
            fn stop_typing(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::StopTyping);
            }

            #[unsafe(method(arcenKeyboardPhysical:))]
            fn keyboard_physical(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::KeyboardPhysical);
            }

            #[unsafe(method(arcenKeyboardCharacters:))]
            fn keyboard_characters(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::KeyboardCharacters);
            }

            #[unsafe(method(arcenToggleKeyboardCapture:))]
            fn toggle_keyboard_capture(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::ToggleKeyboardCapture);
            }

            #[unsafe(method(arcenSendKey:))]
            fn send_key(&self, sender: *mut AnyObject) {
                // The item's tag is its index in the shared Send Key list.
                let tag: isize = if sender.is_null() {
                    -1
                } else {
                    unsafe { msg_send![sender, tag] }
                };
                if let Some(key) = usize::try_from(tag)
                    .ok()
                    .and_then(|index| arcen_input::keyboard::SendKey::ALL.get(index))
                {
                    push_menu_command(MenuCommand::SendKey(*key));
                }
            }

            #[unsafe(method(arcenKeyboardShortcuts:))]
            fn keyboard_shortcuts(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::KeyboardShortcuts);
            }

            #[unsafe(method(arcenTogglePointerLock:))]
            fn toggle_pointer_lock(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::TogglePointerLock);
            }

            #[unsafe(method(arcenToggleTabletMonitor:))]
            fn toggle_tablet_monitor(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::ToggleTabletMonitor);
            }

            #[unsafe(method(arcenToggleNegotiatedTruth:))]
            fn toggle_negotiated_truth(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::ToggleNegotiatedTruth);
            }

            #[unsafe(method(arcenToggleColourCheck:))]
            fn toggle_colour_check(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::ToggleColourCheck);
            }

            #[unsafe(method(arcenSetDevice:))]
            fn set_device(&self, sender: *mut AnyObject) {
                // The item's tag is the device's id in the session; its
                // state is the box as shown, so a click asks for the other.
                if sender.is_null() {
                    return;
                }
                let tag: isize = unsafe { msg_send![sender, tag] };
                let state: isize = unsafe { msg_send![sender, state] };
                if let Ok(id) = u16::try_from(tag) {
                    push_menu_command(MenuCommand::SetDevice { id, on: state == 0 });
                }
            }

            #[cfg(feature = "dev-tools")]
            #[unsafe(method(arcenCycleTestPattern:))]
            fn cycle_test_pattern(&self, _sender: *mut AnyObject) {
                push_menu_command(MenuCommand::CycleTestPattern);
            }
        }

        unsafe impl NSObjectProtocol for MenuTarget {}
    );

    impl MenuTarget {
        fn new() -> Retained<Self> {
            let this = Self::alloc().set_ivars(());
            unsafe { msg_send![super(this), init] }
        }
    }

    struct KeyEquivalent {
        key: &'static str,
        modifiers: Option<NSEventModifierFlags>,
    }

    /// Keep macOS from App Nap-throttling the client while it streams.
    /// Without this a background/unfocused viewer degrades after ~a minute:
    /// repaint timers get coalesced, the receive drain slows, and wire age
    /// climbs to seconds (observed in soak testing). The returned activity
    /// token must live for the whole process — we intentionally leak it.
    pub fn disable_app_nap() {
        let info = NSProcessInfo::processInfo();
        let token = info.beginActivityWithOptions_reason(
            NSActivityOptions::UserInteractive | NSActivityOptions::LatencyCritical,
            &ns("Arcen remote desktop streaming"),
        );
        std::mem::forget(token);
    }

    thread_local! {
        /// The app-menu items whose shortcuts belong to the remote desktop
        /// while a session is on screen, with the key each normally carries.
        static HOST_SHORTCUT_ITEMS: std::cell::RefCell<Vec<(Retained<NSMenuItem>, &'static str)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    thread_local! {
        /// The Devices menu and the target its boxes call.
        static DEVICES_MENU: std::cell::RefCell<Option<(Retained<NSMenu>, Retained<MenuTarget>)>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Fills the Devices menu: the quiet first line, then one box per
    /// device with its short line under it, indented and greyed (the shared
    /// `arcen_deck_core::session_devices::DevicesMenu`). `None` outside a
    /// session. Main thread only; a no-op elsewhere.
    pub fn set_devices(menu: Option<&arcen_deck_core::session_devices::DevicesMenu>) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        DEVICES_MENU.with(|devices| {
            let Some((ns_menu, target)) = devices
                .borrow()
                .as_ref()
                .map(|(m, t)| (m.clone(), t.clone()))
            else {
                return;
            };
            ns_menu.removeAllItems();
            let lead = menu.map_or(
                arcen_deck_core::session_devices::NOT_CONNECTED_LINE,
                |menu| menu.lead.as_str(),
            );
            let lead_item = menu_item(mtm, lead, None, None);
            lead_item.setEnabled(false);
            ns_menu.addItem(&lead_item);
            for device in menu.map(|menu| menu.devices.as_slice()).unwrap_or_default() {
                let item = action_item(mtm, &target, &device.name, sel!(arcenSetDevice:), None);
                item.setTag(isize::try_from(device.id).unwrap_or(isize::MAX));
                item.setState(if device.ticked { 1 } else { 0 });
                item.setEnabled(device.enabled);
                ns_menu.addItem(&item);
                if let Some(line) = &device.line {
                    let note = menu_item(mtm, line, None, None);
                    note.setEnabled(false);
                    note.setIndentationLevel(1);
                    ns_menu.addItem(&note);
                }
            }
        });
    }

    thread_local! {
        /// Share Display… and the reason line under it.
        static SHARE_ITEMS: std::cell::RefCell<Option<[Retained<NSMenuItem>; 2]>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Shows Share Display… as the session's Pier allows: left out, greyed
    /// with its reason, or enabled. Main thread only; a no-op elsewhere.
    pub fn set_share(button: &arcen_deck_core::share::ShareButton) {
        use arcen_deck_core::share::ShareButton;
        if MainThreadMarker::new().is_none() {
            return;
        }
        SHARE_ITEMS.with(|items| {
            let Some([item, reason]) = items.borrow().as_ref().cloned() else {
                return;
            };
            item.setHidden(matches!(button, ShareButton::Hidden));
            item.setEnabled(matches!(button, ShareButton::Offered));
            match button {
                ShareButton::Blocked { reason: words } => {
                    reason.setTitle(&NSString::from_str(words));
                    reason.setHidden(false);
                }
                ShareButton::Hidden | ShareButton::Offered => reason.setHidden(true),
            }
        });
    }

    thread_local! {
        /// The menu bar's keyboard indicator: its item and its menu.
        static KEYBOARD_STATUS: std::cell::RefCell<Option<(Retained<NSMenuItem>, Retained<NSMenu>)>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Shows who has the keyboard in the menu bar (the shared wording), or
    /// hides the indicator when `line` is empty (no session). Main thread
    /// only; a no-op elsewhere.
    pub fn set_keyboard_status(line: &str) {
        if MainThreadMarker::new().is_none() {
            return;
        }
        KEYBOARD_STATUS.with(|status| {
            if let Some((item, menu)) = status.borrow().as_ref() {
                item.setTitle(&ns(line));
                menu.setTitle(&ns(line));
                item.setHidden(line.is_empty());
            }
        });
    }

    thread_local! {
        /// The indicator's line saying the host turned the clipboard off.
        static CLIPBOARD_NOTICE: std::cell::RefCell<Option<Retained<NSMenuItem>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Shows the shared clipboard notice in the keyboard indicator's menu
    /// (`arcen_deck_core::clipboard::HostClipboard::session_notice`), or
    /// hides it. Main thread only; a no-op elsewhere.
    pub fn set_clipboard_notice(notice: Option<&str>) {
        if MainThreadMarker::new().is_none() {
            return;
        }
        CLIPBOARD_NOTICE.with(|item| {
            if let Some(item) = item.borrow().as_ref() {
                item.setTitle(&ns(notice.unwrap_or_default()));
                item.setHidden(notice.is_none());
            }
        });
    }

    thread_local! {
        /// The indicator's lines saying how the host carries the user's
        /// input (trackpad scroll, gestures, side buttons, typed text).
        static INPUT_NOTICES: std::cell::RefCell<Vec<Retained<NSMenuItem>>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Shows the input notes in the keyboard indicator's menu, one line each,
    /// growing the menu to as many lines as there are and hiding any past
    /// them: the shared wording decides how many. Main thread only; a no-op
    /// elsewhere.
    pub fn set_input_notices(notices: &[String]) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some(menu) =
            KEYBOARD_STATUS.with(|status| status.borrow().as_ref().map(|(_, menu)| menu.clone()))
        else {
            return;
        };
        INPUT_NOTICES.with(|items| {
            let mut items = items.borrow_mut();
            // No action, so the system shows each greyed: a fact, not a command.
            while items.len() < notices.len() {
                let line = NSMenuItem::new(mtm);
                line.setHidden(true);
                menu.addItem(&line);
                items.push(line);
            }
            for (index, item) in items.iter().enumerate() {
                match notices.get(index) {
                    Some(notice) => {
                        item.setTitle(&ns(notice));
                        item.setHidden(false);
                    }
                    None => item.setHidden(true),
                }
            }
        });
    }

    thread_local! {
        /// Physical Keys, Characters and Stop Typing, whose state follows
        /// the session.
        static KEYBOARD_ITEMS: std::cell::RefCell<Option<[Retained<NSMenuItem>; 3]>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Ticks the session's keyboard mode and enables Stop Typing while a
    /// paste is typed. Main thread only; a no-op elsewhere.
    pub fn set_keyboard_state(characters: bool, typing: bool) {
        if MainThreadMarker::new().is_none() {
            return;
        }
        KEYBOARD_ITEMS.with(|items| {
            if let Some([physical, characters_item, stop]) = items.borrow().as_ref() {
                physical.setState(if characters { 0 } else { 1 });
                characters_item.setState(if characters { 1 } else { 0 });
                stop.setEnabled(typing);
            }
        });
    }

    /// Whether any modifier key (Shift, Control, Option, Command) is
    /// physically held right now, from the window server's combined state.
    pub fn modifiers_held() -> bool {
        const SHIFT: u64 = 1 << 17;
        const CONTROL: u64 = 1 << 18;
        const OPTION: u64 = 1 << 19;
        const COMMAND: u64 = 1 << 20;
        // SAFETY: a plain query of the combined session state.
        unsafe { CGEventSourceFlagsState(0) & (SHIFT | CONTROL | OPTION | COMMAND) != 0 }
    }

    /// Gives Cmd+H and Cmd+Option+H to the remote desktop, or back to this
    /// app. Main thread only; a no-op elsewhere.
    ///
    /// With them left on the menu, AppKit acts on them before the window sees
    /// the key, and hides the Deck instead of the application on the host.
    /// The menu items stay, so hiding is still a click. Cmd+Q is not here:
    /// it stays on Quit, which asks the app rather than terminating, so it
    /// can be hold-to-quit in a session.
    pub fn forward_app_shortcuts_to_host(forward: bool) {
        if MainThreadMarker::new().is_none() {
            return;
        }
        HOST_SHORTCUT_ITEMS.with(|items| {
            for (item, key) in items.borrow().iter() {
                item.setKeyEquivalent(&ns(if forward { "" } else { key }));
            }
        });
    }

    /// Whether Command and Q are both physically held right now.
    ///
    /// Read from the window server's combined state rather than from events:
    /// Cmd+Q is consumed by the menu, so its key-down never reaches the
    /// window, and the question each frame is simply whether it is still
    /// down.
    pub fn quit_chord_held() -> bool {
        command_held() && {
            // SAFETY: a plain query; 0 is the combined session state and 12
            // the Q key's virtual key code.
            unsafe { CGEventSourceKeyState(0, 12) }
        }
    }

    /// Whether Command is physically held right now.
    pub fn command_held() -> bool {
        const COMMAND: u64 = 1 << 20;
        // SAFETY: a plain query of the combined session state.
        unsafe { CGEventSourceFlagsState(0) & COMMAND != 0 }
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
        fn CGEventSourceFlagsState(state: i32) -> u64;
    }

    pub fn install() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };

        let app = NSApplication::sharedApplication(mtm);
        let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

        // One leaked target routes native menu clicks into the app's command
        // queue (NSMenuItem keeps its target unretained, so it must outlive
        // the menu — see the forget at the end of this function).
        let menu_target = MenuTarget::new();

        let menubar = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(""));

        let app_menu = make_menu(mtm, APP_NAME);
        app_menu.addItem(&menu_item(
            mtm,
            &format!("About {APP_NAME}"),
            Some(sel!(orderFrontStandardAboutPanel:)),
            None,
        ));
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
        let services_menu = make_menu(mtm, "Services");
        let services_item = menu_item(mtm, "Services", None, None);
        services_item.setSubmenu(Some(&services_menu));
        app_menu.addItem(&services_item);
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
        let hide = menu_item(
            mtm,
            &format!("Hide {APP_NAME}"),
            Some(sel!(hide:)),
            Some(KeyEquivalent {
                key: "h",
                modifiers: None,
            }),
        );
        app_menu.addItem(&hide);
        let hide_others = menu_item(
            mtm,
            "Hide Others",
            Some(sel!(hideOtherApplications:)),
            Some(KeyEquivalent {
                key: "h",
                modifiers: Some(NSEventModifierFlags::Option | NSEventModifierFlags::Command),
            }),
        );
        app_menu.addItem(&hide_others);
        app_menu.addItem(&menu_item(
            mtm,
            "Show All",
            Some(sel!(unhideAllApplications:)),
            None,
        ));
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
        // Not `terminate:`: the app decides. Outside a session it quits at
        // once; in one, Cmd+Q is Chrome's hold-to-quit, and a tap goes to the
        // host. A menu key equivalent is matched before the window ever sees
        // the key, so this item is what receives every Cmd+Q.
        app_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::Quit {
                from_keyboard: false,
            }),
            sel!(arcenQuit:),
            Some(KeyEquivalent {
                key: "q",
                modifiers: None,
            }),
        ));
        HOST_SHORTCUT_ITEMS.with(|items| {
            *items.borrow_mut() = vec![(hide, "h"), (hide_others, "h")];
        });
        add_submenu(mtm, &menubar, APP_NAME, &app_menu);

        let connection_menu = make_menu(mtm, "Connection");
        connection_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::Disconnect),
            sel!(arcenDisconnect:),
            Some(KeyEquivalent {
                key: "\u{F70F}",
                modifiers: Some(NSEventModifierFlags::Control | NSEventModifierFlags::Option),
            }),
        ));
        // Share Display… and, when the administrator has turned sharing off,
        // the reason under it: both hidden until the Pier says (`set_share`).
        let share_item = action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ShareDisplay),
            sel!(arcenShareDisplay:),
            None,
        );
        share_item.setHidden(true);
        connection_menu.addItem(&share_item);
        let share_reason = menu_item(mtm, "", None, None);
        share_reason.setEnabled(false);
        share_reason.setHidden(true);
        share_reason.setIndentationLevel(1);
        connection_menu.addItem(&share_reason);
        SHARE_ITEMS.with(|items| *items.borrow_mut() = Some([share_item, share_reason]));
        connection_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ReleaseModifiers),
            sel!(arcenReleaseModifiers:),
            None,
        ));
        // No key equivalent: Control-Option-Home reaches the window, which
        // gives the keyboard to this Mac and back (a menu equivalent would
        // fire before the window could release the held keys in order).
        connection_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ToggleKeyboardCapture),
            sel!(arcenToggleKeyboardCapture:),
            None,
        ));
        // Connection ▸ Send Key: the shared list (tag = its index).
        let send_key_menu = make_menu(mtm, "Send Key");
        for (index, key) in arcen_input::keyboard::SendKey::ALL.iter().enumerate() {
            let item = action_item(
                mtm,
                &menu_target,
                title(MenuCommand::SendKey(*key)),
                sel!(arcenSendKey:),
                None,
            );
            item.setTag(isize::try_from(index).unwrap_or(-1));
            send_key_menu.addItem(&item);
        }
        add_submenu(mtm, &connection_menu, "Send Key", &send_key_menu);
        connection_menu.addItem(&NSMenuItem::separatorItem(mtm));
        // No key equivalents: Control-Option-Command-V, Control-Command-K
        // and Control-Command-U reach the host (Release Stuck Keys, the
        // keyboard modes and Paste as Keystrokes are menu items only).
        connection_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::PasteAsKeystrokes),
            sel!(arcenPasteAsKeystrokes:),
            None,
        ));
        let stop_typing = action_item(
            mtm,
            &menu_target,
            title(MenuCommand::StopTyping),
            sel!(arcenStopTyping:),
            None,
        );
        stop_typing.setEnabled(false);
        connection_menu.addItem(&stop_typing);
        connection_menu.addItem(&NSMenuItem::separatorItem(mtm));
        let physical = action_item(
            mtm,
            &menu_target,
            title(MenuCommand::KeyboardPhysical),
            sel!(arcenKeyboardPhysical:),
            None,
        );
        physical.setState(1);
        connection_menu.addItem(&physical);
        let characters = action_item(
            mtm,
            &menu_target,
            title(MenuCommand::KeyboardCharacters),
            sel!(arcenKeyboardCharacters:),
            None,
        );
        connection_menu.addItem(&characters);
        KEYBOARD_ITEMS.with(|items| {
            *items.borrow_mut() = Some([physical, characters, stop_typing]);
        });
        add_submenu(mtm, &menubar, "Connection", &connection_menu);

        // Devices: filled by the session (`set_devices`).
        let devices_menu = make_menu(mtm, arcen_deck_core::screens::menu::DEVICES_MENU_TITLE);
        add_submenu(
            mtm,
            &menubar,
            arcen_deck_core::screens::menu::DEVICES_MENU_TITLE,
            &devices_menu,
        );
        DEVICES_MENU.with(|devices| {
            *devices.borrow_mut() = Some((devices_menu, menu_target.clone()));
        });
        set_devices(None);

        let view_menu = make_menu(mtm, VIEW_MENU_TITLE);
        view_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ToggleFullscreen),
            sel!(arcenToggleFullscreen:),
            Some(KeyEquivalent {
                key: "f",
                modifiers: Some(NSEventModifierFlags::Control | NSEventModifierFlags::Command),
            }),
        ));
        view_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::TogglePointerLock),
            sel!(arcenTogglePointerLock:),
            None,
        ));
        view_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ToggleTabletMonitor),
            sel!(arcenToggleTabletMonitor:),
            None,
        ));
        add_submenu(mtm, &menubar, VIEW_MENU_TITLE, &view_menu);

        // "Health" and "Colour" were separate top-level menus holding one item
        // each. Both answer the same question -- what is this session actually
        // doing right now -- so they live together, and the menu bar loses two
        // single-item menus.
        let session_menu = make_menu(mtm, "Session");
        session_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ToggleHealth),
            sel!(arcenToggleHealth:),
            None,
        ));
        session_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ToggleStreamStats),
            sel!(arcenToggleStreamStats:),
            None,
        ));
        session_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ToggleLosslessTiles),
            sel!(arcenToggleLosslessTiles:),
            None,
        ));
        session_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ToggleNegotiatedTruth),
            sel!(arcenToggleNegotiatedTruth:),
            None,
        ));
        session_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ToggleColourCheck),
            sel!(arcenToggleColourCheck:),
            None,
        ));
        #[cfg(feature = "dev-tools")]
        session_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::CycleTestPattern),
            sel!(arcenCycleTestPattern:),
            None,
        ));
        add_submenu(mtm, &menubar, "Session", &session_menu);

        // The keyboard indicator: "Keyboard: <host> (Control-Option-Home to
        // release)" while the host has it, hidden outside a session.
        let keyboard_menu = make_menu(mtm, "");
        keyboard_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::ToggleKeyboardCapture),
            sel!(arcenToggleKeyboardCapture:),
            None,
        ));
        // No action, so the system shows it greyed: a fact, not a command.
        let clipboard_notice = NSMenuItem::new(mtm);
        clipboard_notice.setHidden(true);
        keyboard_menu.addItem(&clipboard_notice);
        CLIPBOARD_NOTICE.with(|item| *item.borrow_mut() = Some(clipboard_notice));
        let keyboard_item = NSMenuItem::new(mtm);
        keyboard_item.setSubmenu(Some(&keyboard_menu));
        keyboard_item.setHidden(true);
        menubar.addItem(&keyboard_item);
        KEYBOARD_STATUS.with(|status| {
            *status.borrow_mut() = Some((keyboard_item, keyboard_menu));
        });

        let help_menu = make_menu(mtm, "Help");
        help_menu.addItem(&action_item(
            mtm,
            &menu_target,
            title(MenuCommand::KeyboardShortcuts),
            sel!(arcenKeyboardShortcuts:),
            None,
        ));
        add_submenu(mtm, &menubar, "Help", &help_menu);
        app.setHelpMenu(Some(&help_menu));

        app.setServicesMenu(Some(&services_menu));
        app.setMainMenu(Some(&menubar));
        remove_items(
            &view_menu,
            &["Show Tab Bar", "Show All Tabs", "Enter Full Screen"],
        );
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        // NSMenuItem does not retain its target, so the menu target must live
        // for the whole process. Intentionally leak it (matching the app-nap
        // token) rather than tie it to this function's stack frame.
        std::mem::forget(menu_target);
    }

    fn make_menu(mtm: MainThreadMarker, title: &str) -> Retained<NSMenu> {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(title));
        menu.setAutoenablesItems(false);
        menu
    }

    fn remove_items(menu: &NSMenu, titles: &[&str]) {
        let mut index = menu.numberOfItems();
        while index > 0 {
            index -= 1;
            if let Some(item) = menu.itemAtIndex(index) {
                let title = item.title().to_string();
                if titles.contains(&title.as_str()) {
                    menu.removeItemAtIndex(index);
                }
            }
        }
    }

    fn add_submenu(mtm: MainThreadMarker, menubar: &NSMenu, title: &str, submenu: &NSMenu) {
        let item = NSMenuItem::new(mtm);
        item.setTitle(&ns(title));
        item.setSubmenu(Some(submenu));
        menubar.addItem(&item);
    }

    /// A menu item wired to `target`/`selector` so clicking it queues a
    /// `MenuCommand` the egui app applies on the UI thread.
    fn action_item(
        mtm: MainThreadMarker,
        target: &MenuTarget,
        title: &str,
        selector: Sel,
        key_equivalent: Option<KeyEquivalent>,
    ) -> Retained<NSMenuItem> {
        let item = menu_item(mtm, title, Some(selector), key_equivalent);
        unsafe { item.setTarget(Some(target)) };
        item.setEnabled(true);
        item
    }

    fn menu_item(
        mtm: MainThreadMarker,
        title: &str,
        selector: Option<Sel>,
        key_equivalent: Option<KeyEquivalent>,
    ) -> Retained<NSMenuItem> {
        let key = ns(key_equivalent
            .as_ref()
            .map(|equivalent| equivalent.key)
            .unwrap_or(""));
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &ns(title),
                selector,
                &key,
            )
        };
        if let Some(modifiers) = key_equivalent.and_then(|equivalent| equivalent.modifiers) {
            item.setKeyEquivalentModifierMask(modifiers);
        }
        item
    }

    fn ns(value: &str) -> Retained<NSString> {
        NSString::from_str(value)
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub fn install() {}
    pub fn disable_app_nap() {}
    pub fn forward_app_shortcuts_to_host(_forward: bool) {}
    pub fn quit_chord_held() -> bool {
        false
    }
    pub fn command_held() -> bool {
        false
    }
    pub fn modifiers_held() -> bool {
        false
    }
    pub fn set_keyboard_state(_characters: bool, _typing: bool) {}
    pub fn set_keyboard_status(_line: &str) {}
    pub fn set_clipboard_notice(_notice: Option<&str>) {}
    pub fn set_input_notices(_notices: &[String]) {}
    pub fn set_devices(_menu: Option<&arcen_deck_core::session_devices::DevicesMenu>) {}
    pub fn set_share(_button: &arcen_deck_core::share::ShareButton) {}
}

pub fn install() {
    platform::install();
}

/// See `platform::quit_chord_held`.
pub fn quit_chord_held() -> bool {
    platform::quit_chord_held()
}

/// See `platform::command_held`.
pub fn command_held() -> bool {
    platform::command_held()
}

/// See `platform::modifiers_held`.
pub fn modifiers_held() -> bool {
    platform::modifiers_held()
}

/// See `platform::set_keyboard_state`.
pub fn set_keyboard_state(characters: bool, typing: bool) {
    platform::set_keyboard_state(characters, typing);
}

/// See `platform::set_keyboard_status`.
pub fn set_keyboard_status(line: &str) {
    platform::set_keyboard_status(line);
}

/// See `platform::set_clipboard_notice`.
pub fn set_clipboard_notice(notice: Option<&str>) {
    platform::set_clipboard_notice(notice);
}

/// See `platform::set_input_notices`.
pub fn set_input_notices(notices: &[String]) {
    platform::set_input_notices(notices);
}

/// See `platform::set_devices`.
pub fn set_devices(menu: Option<&arcen_deck_core::session_devices::DevicesMenu>) {
    platform::set_devices(menu);
}

/// See `platform::set_share`.
pub fn set_share(button: &arcen_deck_core::share::ShareButton) {
    platform::set_share(button);
}

/// See `platform::forward_app_shortcuts_to_host`.
pub fn forward_app_shortcuts_to_host(forward: bool) {
    platform::forward_app_shortcuts_to_host(forward);
}

pub fn disable_app_nap() {
    platform::disable_app_nap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn queued_menu_command_wakes_an_idle_event_loop() {
        let ctx = egui::Context::default();
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        ctx.set_request_repaint_callback(move |info| {
            if info.viewport_id == egui::ViewportId::ROOT {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });
        set_waker(&ctx);
        // Settle an idle frame so no repaint is pending before the menu fires.
        let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
        let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
        wakes.store(0, Ordering::SeqCst);

        push_menu_command(MenuCommand::Quit {
            from_keyboard: false,
        });

        assert!(
            wakes.load(Ordering::SeqCst) > 0,
            "menu command did not wake egui"
        );
        assert_eq!(
            drain_menu_commands(),
            vec![MenuCommand::Quit {
                from_keyboard: false
            }]
        );
    }
}
