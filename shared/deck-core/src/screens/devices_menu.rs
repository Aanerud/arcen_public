// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The session's Devices menu, driven the same way by both Decks: it reads
//! this computer's devices every few seconds during a session (a device
//! plugged in or unplugged), takes the session's news about them, carries
//! out a box's change through the session's commands, and hands the shell
//! the notices to show ([`crate::session_devices`] decides; this drives).

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::settings::NativeTabletComponent;
use super::wording::DeckPlatform;
use crate::hid_devices::{DeviceListing, ForwardChoice, ForwardSession};
use crate::runtime::session::{ConnectOptions, SessionCommand};
use crate::session_devices::{
    DeviceCommand, DeviceNotice, DevicesMenu, SessionDevices, UsbDeviceNews,
};

/// How often a session reads this computer's devices again.
pub const READ_EVERY: Duration = Duration::from_secs(3);

/// Where a Deck reads its devices: its window's context, its services and
/// its component (shared with Settings).
#[allow(
    missing_debug_implementations,
    reason = "holds the Deck's services, which have no Debug"
)]
pub struct DeviceReads<'a> {
    pub ctx: &'a egui::Context,
    pub services: &'a Arc<dyn crate::DeckServices>,
    pub component: &'a mut NativeTabletComponent,
}

/// One session's devices, from its first connection to its end (through
/// reconnects).
#[derive(Debug)]
pub struct DevicesDriver {
    platform: DeckPlatform,
    devices: SessionDevices,
    last_read: Option<Instant>,
    /// The device being prepared (Windows), by its key.
    preparing: Option<String>,
}

impl DevicesDriver {
    /// A session to `host` starting from Settings' `default`. Devices a lost
    /// session held are given back first: this is a new session.
    #[must_use]
    pub fn start(
        platform: DeckPlatform,
        host: &str,
        default: ForwardChoice,
        services: &dyn crate::DeckServices,
    ) -> Self {
        crate::runtime::usb::release_held_devices();
        Self {
            platform,
            devices: SessionDevices::new(
                platform.usb(),
                host,
                default,
                services.forwards_usb_devices(),
            ),
            last_read: None,
            preparing: None,
        }
    }

    /// The session's devices.
    #[must_use]
    pub const fn devices(&self) -> &SessionDevices {
        &self.devices
    }

    /// Puts the session's devices into a connection's options (the first,
    /// or a resume): the session's own ticks, and the tablet mode they
    /// mean.
    pub fn apply_to(&self, options: &mut ConnectOptions) {
        let choice = self.devices.connection_choice();
        let mode = choice.tablet_mode();
        if mode != options.tablet_mode_requested {
            options.tablet_mode_requested = mode;
            options.tablet_input_enabled = crate::settings::tablet_mode_allows_typed_pen(mode);
        }
        options.usb_forward = choice;
    }

    /// The quiet line on Connecting, once this computer's devices are read.
    pub fn connecting_line(&mut self, reads: &mut DeviceReads<'_>) -> Option<String> {
        let (_, listing) = reads
            .component
            .session_view(reads.ctx, reads.services, self.platform);
        let DeviceListing::Listed(devices) = listing else {
            return None;
        };
        self.devices.connecting_line(&devices)
    }

    /// One pass during the session: reads the devices when due, takes the
    /// session's `news`, sends what a device plugged in needs, and returns
    /// the notices to show.
    pub fn pass(
        &mut self,
        reads: DeviceReads<'_>,
        mut connection: Option<&mut ForwardSession>,
        news: &[UsbDeviceNews],
        send: &mut dyn FnMut(SessionCommand),
    ) -> Vec<DeviceNotice> {
        let DeviceReads {
            ctx,
            services,
            component,
        } = reads;
        let now = Instant::now();
        if !component.busy()
            && self
                .last_read
                .is_none_or(|read| now.duration_since(read) >= READ_EVERY)
        {
            if self.last_read.is_some() {
                component.refresh_devices();
            }
            self.last_read = Some(now);
        }
        // Capture can take a device out of this computer's listing: the
        // ones this connection asked for stay listed, on the host.
        if let Some(session) = connection.as_deref() {
            component.hold(self.devices.ticks().ticks(), self.devices.held(session));
        }
        // Nothing is read on the UI thread, and a focus change reads nothing.
        let (stage, listing) = component.session_view(ctx, services, self.platform);
        if let Some(stage) = stage {
            self.devices.set_component(stage);
        }
        self.devices.set_captured(component.captured_keys());
        if let DeviceListing::Listed(devices) = &listing {
            for command in self.devices.on_devices(devices, connection.as_deref_mut()) {
                Self::carry(&command, send);
            }
        }
        if let Some(key) = self.preparing.clone()
            && !component.busy()
        {
            self.preparing = None;
            let result = component
                .error()
                .map_or(Ok(()), |error| Err(error.to_owned()));
            if let Some(command) = self
                .devices
                .on_prepared(&key, result, connection.as_deref_mut())
            {
                Self::carry(&command, send);
            }
        }
        if let Some(connection) = connection {
            for item in news {
                self.devices.on_news(item, connection);
            }
            self.devices.on_connection_news(connection);
        }
        ctx.request_repaint_after(READ_EVERY);
        self.devices.take_notices()
    }

    /// The Devices menu's box `id` was changed to `on`.
    pub fn choose(
        &mut self,
        (id, on): (u16, bool),
        reads: &mut DeviceReads<'_>,
        connection: Option<&mut ForwardSession>,
        send: &mut dyn FnMut(SessionCommand),
    ) {
        match self.devices.set(id, on, connection) {
            Some(DeviceCommand::Prepare { key }) => {
                let ctx = reads.ctx.clone();
                reads
                    .component
                    .prepare(Some(key.clone()), Arc::clone(reads.services), move || {
                        ctx.request_repaint();
                    });
                self.preparing = Some(key);
            }
            Some(command) => Self::carry(&command, send),
            None => {}
        }
    }

    fn carry(command: &DeviceCommand, send: &mut dyn FnMut(SessionCommand)) {
        if let Some(command) = command.session_command() {
            send(command);
        }
    }

    /// The Devices menu now.
    #[must_use]
    pub fn menu(&self, connection: Option<&ForwardSession>) -> DevicesMenu {
        self.devices.menu(connection)
    }

    /// The connection was lost and the Deck retries.
    pub fn on_reconnecting(&mut self) {
        self.devices.on_reconnecting();
    }

    /// A resume is launched.
    pub fn on_resumed(&mut self) {
        self.devices.on_resumed();
    }

    /// The reconnect overlay's line, if a device was on the host: they wait
    /// when this computer kept them captured
    /// ([`crate::runtime::usb::held_count`]), else they are back here
    /// until the session resumes.
    #[must_use]
    pub fn waiting_line(&self, connection: Option<&ForwardSession>) -> Option<String> {
        self.devices.any_on_host(connection).then(|| {
            if crate::runtime::usb::held_count() > 0 {
                self.devices.waiting_line()
            } else {
                self.devices.back_meanwhile_line()
            }
        })
    }

    /// The session is over (disconnect, or the Deck gave up): every held
    /// device goes back to this computer.
    pub fn end(self) {
        crate::runtime::usb::release_held_devices();
    }
}
