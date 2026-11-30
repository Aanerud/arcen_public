// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A bridged USB device belongs to exactly one session, never to the
//! console's.
//!
//! A bridged device appears under one port of a virtual host controller
//! (USB/IP `vhci_hcd` first, the out-of-tree `usb_vhci_hcd` as a lab
//! fallback). Before the port is connected, the host adapter installs a
//! volatile udev rule for that port's subtree, so the device is never
//! unclaimed, not even for one udev event:
//!
//! - **Native Wayland desktop:** the rule puts the subtree on the desktop's
//!   own seat, whose compositor takes it through logind.
//! - **Dedicated Xorg desktop:** the subtree stays on `seat0` (a `seat0`
//!   Xorg hot-adds only `seat0` devices), and its input nodes are tagged for
//!   Xorg (`ID_INPUT.tags`) with [`XORG_BRIDGE_TAG`] and the desktop's own
//!   tag ([`x11_session_tag`]). A system-wide Xorg class
//!   ([`xorg_bridge_ignore_conf`], installed by the host installer) makes
//!   every X server ignore [`XORG_BRIDGE_TAG`], and the desktop's own
//!   configuration ends by ignoring every bridge again and re-admitting only
//!   its own tag ([`xorg_session_bridge_class`]), so
//!   the desktop hot-adds the tablet the moment it connects and no other X
//!   server ever opens it. `LIBINPUT_IGNORE_DEVICE` keeps every libinput
//!   compositor (a Wayland login screen or console session) off it.
//! - **Forwarded HID device** (ADR 0030: a colour panel, a game pad, a 3D
//!   mouse): no display server opens it, the session's applications do. The
//!   subtree stays on `seat0`, its input nodes carry [`XORG_BRIDGE_TAG`]
//!   alone (every X server ignores it, a dedicated desktop's own class
//!   re-admits only its own tag) and `LIBINPUT_IGNORE_DEVICE`, and its
//!   `hidraw`, `event` and `js` nodes and the device's own USB node
//!   (`/dev/bus/usb/…`, which usbfs lets its opener claim an interface
//!   through) belong to the session's user, mode `0600`
//!   ([`BridgeSeat::Forwarded`]). The adapter proves every running X
//!   server ignores it ([`x11_forwarded_isolation_in_force`]) and that the
//!   host's drivers made no keyboard or pointer of it
//!   ([`forwarded_node_role`]).
//!
//! Every rule strips `uaccess`, so no logind ACL ever reaches the device. A
//! forwarded device's rule assigns its own tag ([`FORWARDED_UDEV_TAG`],
//! `TAG=`), which clears every tag the earlier rules gave it, the sticky
//! ones too: systemd 247 and later keep a tag a rule removes with `TAG-=`
//! (it leaves only the current set), and `73-seat-late.rules` matches
//! sticky tags, so `70-uaccess.rules`' `uaccess` on a joystick or an A/V
//! production controller would still give the console user an ACL.
//! This module owns the portable parts: names, the port's sysfs path prefix,
//! the rule text, which device paths it assigns, the fail-closed check of
//! the udev database, the Xorg classes, and the check that every running X
//! server honours them. Writing files and running `udevadm` stay in the
//! adapter.

use std::fmt::{Display, Formatter, Write as _};

/// Directory volatile udev rules are written to.
pub const RULE_DIRECTORY: &str = "/run/udev/rules.d";
/// File name prefix of every bridge rule (sorts before `73-seat-late.rules`,
/// which turns `ID_SEAT` into a tag and applies `uaccess`).
pub const RULE_FILE_PREFIX: &str = "72-arcen-usb-bridge-";
/// File name suffix of every bridge rule.
pub const RULE_FILE_SUFFIX: &str = ".rules";
/// Name prefix of a bridge for a dedicated Xorg desktop
/// (`arcen-x11-<display>-<16 hex>`; not a seat).
pub const X11_SESSION_PREFIX: &str = "arcen-x11-";
/// Seat name prefix of a native Wayland desktop seat (ADR 0015).
pub const NATIVE_SEAT_PREFIX: &str = "seat-arcen-pen-";
/// The one udev tag a forwarded device's nodes carry: the rule assigns it
/// (`TAG=`), which removes every tag earlier rules gave them, sticky
/// (`G:`) and current (`Q:`) alike, on every systemd from 239 to 256
/// (`device_cleanup_tags`). Its presence proves the rule applied.
pub const FORWARDED_UDEV_TAG: &str = "arcen_forwarded";
/// Name prefix of a forwarded HID device's bridge
/// (`arcen-hid-<uid>-<16 hex>`; not a seat).
pub const FORWARDED_PREFIX: &str = "arcen-hid-";
/// Most input event nodes one bridged device may present to a desktop.
pub const MAX_BRIDGED_INPUT_NODES: usize = 8;
/// The Xorg tag every bridged input node carries; every X server ignores it.
pub const XORG_BRIDGE_TAG: &str = "arcen_bridge";
/// Where the host installer puts [`xorg_bridge_ignore_conf`].
pub const XORG_BRIDGE_IGNORE_PATH: &str = "/etc/X11/xorg.conf.d/90-arcen-bridged-usb.conf";
/// Identifier of the system-wide class that ignores bridged devices.
pub const XORG_BRIDGE_IGNORE_CLASS: &str = "arcen-bridged-usb-ignore";
/// Identifier of a dedicated desktop's class re-admitting its own bridge.
pub const XORG_SESSION_BRIDGE_CLASS: &str = "arcen-bridged-usb-session";
/// Identifier of a dedicated desktop's class ignoring every bridge again
/// after its input isolation classes (which admit by device name and VID,
/// both of which a bridged device's string descriptors could imitate).
pub const XORG_SESSION_BRIDGE_IGNORE_CLASS: &str = "arcen-bridged-usb-session-ignore";
/// Highest display number of a dedicated Xorg desktop.
pub const MAX_X11_DISPLAY: u16 = 99;
/// Longest seat name accepted.
const MAX_SEAT_NAME: usize = 64;

/// Why a seat, port or node fact was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeSeatError {
    /// The name is not an Arcen bridge or native seat name.
    SeatName,
    /// The device path prefix is not exactly one virtual host controller port.
    PortPrefix,
    /// An input node fact is malformed or outside the port.
    Node,
    /// More nodes than [`MAX_BRIDGED_INPUT_NODES`].
    TooManyNodes,
}

impl Display for BridgeSeatError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::SeatName => "not an Arcen bridge seat name",
            Self::PortPrefix => "not a virtual host controller port path",
            Self::Node => "bridged input node outside its port or malformed",
            Self::TooManyNodes => "too many bridged input nodes",
        })
    }
}

impl std::error::Error for BridgeSeatError {}

/// Whom a bridged device belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeSeat {
    /// One dedicated Xorg desktop (display `:display`): the device stays on
    /// `seat0`, tagged for that desktop's X server only. `id` (16 lowercase
    /// hex digits) names this bridge's rule.
    X11Session { display: u16, id: String },
    /// A native Wayland desktop's own seat (`seat-arcen-pen-<id>`), whose
    /// compositor takes the devices through logind.
    NativeSeat { seat: String },
    /// A forwarded HID device for the session of user `uid`, whatever kind
    /// of session it is: on `seat0`, ignored by every X server and libinput
    /// compositor, its `hidraw`, `event` and `js` nodes owned by `uid`, mode
    /// `0600`. `id` (16 lowercase hex digits) names this bridge's rule.
    Forwarded { uid: u32, id: String },
}

impl BridgeSeat {
    /// A bridge for the dedicated Xorg desktop on `:display`, named from 8
    /// random bytes.
    ///
    /// # Errors
    ///
    /// [`BridgeSeatError::SeatName`] for a display outside 1–99.
    pub fn x11_session(display: u16, random: [u8; 8]) -> Result<Self, BridgeSeatError> {
        if !(1..=MAX_X11_DISPLAY).contains(&display) {
            return Err(BridgeSeatError::SeatName);
        }
        let mut id = String::with_capacity(16);
        for byte in random {
            let _ = write!(id, "{byte:02x}");
        }
        Ok(Self::X11Session { display, id })
    }

    /// A bridge for a forwarded device of user `uid`, named from 8 random
    /// bytes.
    ///
    /// # Errors
    ///
    /// [`BridgeSeatError::SeatName`] for `root` (uid 0) or the overflow uid.
    pub fn forwarded(uid: u32, random: [u8; 8]) -> Result<Self, BridgeSeatError> {
        if uid == 0 || uid == u32::MAX {
            return Err(BridgeSeatError::SeatName);
        }
        let mut id = String::with_capacity(16);
        for byte in random {
            let _ = write!(id, "{byte:02x}");
        }
        Ok(Self::Forwarded { uid, id })
    }

    /// Parses a name (`arcen-x11-<display>-<16 hex>`,
    /// `arcen-hid-<uid>-<16 hex>` or `seat-arcen-pen-<id>`).
    ///
    /// # Errors
    ///
    /// [`BridgeSeatError::SeatName`] for anything else.
    pub fn parse(name: &str) -> Result<Self, BridgeSeatError> {
        if let Some(rest) = name.strip_prefix(X11_SESSION_PREFIX) {
            let (display, id) = rest.split_once('-').ok_or(BridgeSeatError::SeatName)?;
            let display_ok = !display.is_empty()
                && display.len() <= 2
                && !display.starts_with('0')
                && display.bytes().all(|byte| byte.is_ascii_digit());
            let id_ok = id.len() == 16
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
            return match display.parse::<u16>() {
                Ok(display) if display_ok && id_ok && display <= MAX_X11_DISPLAY => {
                    Ok(Self::X11Session {
                        display,
                        id: id.to_owned(),
                    })
                }
                _ => Err(BridgeSeatError::SeatName),
            };
        }
        if let Some(rest) = name.strip_prefix(FORWARDED_PREFIX) {
            let (uid, id) = rest.split_once('-').ok_or(BridgeSeatError::SeatName)?;
            let uid_ok = !uid.is_empty()
                && uid.len() <= 10
                && !uid.starts_with('0')
                && uid.bytes().all(|byte| byte.is_ascii_digit());
            let id_ok = id.len() == 16
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
            return match uid.parse::<u32>() {
                Ok(uid) if uid_ok && id_ok && uid != u32::MAX => Ok(Self::Forwarded {
                    uid,
                    id: id.to_owned(),
                }),
                _ => Err(BridgeSeatError::SeatName),
            };
        }
        if let Some(id) = name.strip_prefix(NATIVE_SEAT_PREFIX) {
            if !id.is_empty()
                && name.len() <= MAX_SEAT_NAME
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            {
                return Ok(Self::NativeSeat {
                    seat: name.to_owned(),
                });
            }
        }
        Err(BridgeSeatError::SeatName)
    }

    /// The name passed to the helper and logged: the logind seat of a native
    /// desktop, or the X11 bridge's own name (which is not a seat).
    #[must_use]
    pub fn seat_name(&self) -> String {
        match self {
            Self::X11Session { display, id } => format!("{X11_SESSION_PREFIX}{display}-{id}"),
            Self::NativeSeat { seat } => seat.clone(),
            Self::Forwarded { uid, id } => format!("{FORWARDED_PREFIX}{uid}-{id}"),
        }
    }

    /// The identifier the rule file and its labels are named by.
    #[must_use]
    pub fn rule_id(&self) -> String {
        match self {
            Self::X11Session { display, id } => format!("x11-{display}-{id}"),
            Self::NativeSeat { seat } => format!(
                "pen-{}",
                seat.strip_prefix(NATIVE_SEAT_PREFIX).unwrap_or(seat)
            ),
            Self::Forwarded { uid, id } => format!("hid-{uid}-{id}"),
        }
    }

    /// The rule's file name inside [`RULE_DIRECTORY`].
    #[must_use]
    pub fn rule_file_name(&self) -> String {
        format!("{RULE_FILE_PREFIX}{}{RULE_FILE_SUFFIX}", self.rule_id())
    }
}

/// The Xorg tag of the dedicated desktop on `:display` (`arcen_bridge_<N>`).
#[must_use]
pub fn x11_session_tag(display: u16) -> String {
    format!("{XORG_BRIDGE_TAG}_{display}")
}

/// The first line of every bridge rule's text, by which an uninstaller
/// recognizes a rule Arcen wrote.
pub const RULE_HEADER: &str = "# Arcen: bridged USB port ";

/// Whether `text` is a bridge rule Arcen wrote.
#[must_use]
pub fn is_bridge_rule_text(text: &str) -> bool {
    text.lines().any(|line| line.starts_with(RULE_HEADER))
}

/// The port a bridge rule's text names (from its header line).
#[must_use]
pub fn rule_port(text: &str) -> Option<&str> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix(RULE_HEADER)?;
        let (port, _) = rest.split_once(" belongs to ")?;
        validate_port_prefix(port).is_ok().then_some(port)
    })
}

/// Whether `name` is a bridge rule file (for the start-up sweep).
#[must_use]
pub fn is_rule_file(name: &str) -> bool {
    name.strip_prefix(RULE_FILE_PREFIX)
        .and_then(|rest| rest.strip_suffix(RULE_FILE_SUFFIX))
        .is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

/// The sysfs device path of one virtual host controller port:
/// `/devices/platform/vhci_hcd.<C>/usb<B>/<B>-<P>` (USB/IP) or
/// `/devices/platform/usb_vhci_hcd.<C>/usb<B>/<B>-<P>` (lab fallback).
///
/// # Errors
///
/// [`BridgeSeatError::PortPrefix`] for anything that is not exactly one such
/// root-hub port; a physical controller is never accepted.
pub fn validate_port_prefix(prefix: &str) -> Result<(), BridgeSeatError> {
    let mut parts = prefix.split('/');
    let ok = (|| {
        if !parts.next()?.is_empty() || parts.next()? != "devices" || parts.next()? != "platform" {
            return None;
        }
        let controller = parts.next()?;
        let index = controller
            .strip_prefix("vhci_hcd.")
            .or_else(|| controller.strip_prefix("usb_vhci_hcd."))?;
        let bus = parts.next()?.strip_prefix("usb")?;
        let (port_bus, port) = parts.next()?.split_once('-')?;
        let digits = |value: &str| {
            !value.is_empty() && value.len() <= 3 && value.bytes().all(|byte| byte.is_ascii_digit())
        };
        (parts.next().is_none()
            && digits(index)
            && digits(bus)
            && port_bus == bus
            && digits(port)
            && !port.starts_with('0'))
        .then_some(())
    })();
    ok.ok_or(BridgeSeatError::PortPrefix)
}

/// Whether the rule for `prefix` assigns the device at `devpath`: the port
/// itself and everything beneath it, never a sibling port (`<B>-<P>0`).
#[must_use]
pub fn assigns(prefix: &str, devpath: &str) -> bool {
    validate_port_prefix(prefix).is_ok()
        && devpath
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The volatile udev rule giving the port at `prefix` to `seat`.
///
/// # Errors
///
/// [`BridgeSeatError::PortPrefix`] when `prefix` is not one port.
pub fn udev_rule(prefix: &str, seat: &BridgeSeat) -> Result<String, BridgeSeatError> {
    validate_port_prefix(prefix)?;
    let seat_name = seat.seat_name();
    BridgeSeat::parse(&seat_name)?;
    let label = format!("arcen_usb_bridge_{}", seat.rule_id().replace('-', "_"));
    let (owner, apply) = match seat {
        BridgeSeat::NativeSeat { .. } => (
            format!("{seat_name}, never seat0"),
            format!(
                "ENV{{ID_SEAT}}=\"{seat_name}\", TAG-=\"uaccess\"\n\
                 SUBSYSTEM==\"input\", KERNEL==\"event*\", SYMLINK+=\"input/arcen-bridge-{}-%k\"\n",
                seat.rule_id()
            ),
        ),
        BridgeSeat::X11Session { display, .. } => (
            format!(
                "X11 display :{display} ({seat_name}), never another X server or seat0's consoles"
            ),
            format!(
                "TAG-=\"uaccess\", TAG-=\"seat\", TAG-=\"power-switch\"\n\
                 SUBSYSTEM==\"input\", ENV{{ID_INPUT.tags}}=\"{XORG_BRIDGE_TAG},{}\", ENV{{LIBINPUT_IGNORE_DEVICE}}=\"1\"\n",
                x11_session_tag(*display)
            ),
        ),
        BridgeSeat::Forwarded { uid, .. } => (
            format!(
                "user {uid}'s session ({seat_name}, forwarded device), never a display server or \
                 seat0's consoles"
            ),
            format!(
                "TAG=\"{FORWARDED_UDEV_TAG}\"\n\
                 SUBSYSTEM==\"input\", ENV{{ID_INPUT.tags}}=\"{XORG_BRIDGE_TAG}\", ENV{{LIBINPUT_IGNORE_DEVICE}}=\"1\"\n\
                 SUBSYSTEM==\"input\", KERNEL==\"event*|js*\", OWNER:=\"{uid}\", GROUP:=\"root\", MODE:=\"0600\"\n\
                 SUBSYSTEM==\"hidraw\", OWNER:=\"{uid}\", GROUP:=\"root\", MODE:=\"0600\"\n\
                 SUBSYSTEM==\"usb\", ENV{{DEVTYPE}}==\"usb_device\", OWNER:=\"{uid}\", GROUP:=\"root\", MODE:=\"0600\"\n"
            ),
        ),
    };
    Ok(format!(
        "{RULE_HEADER}{prefix} belongs to {owner}.\n\
         ACTION==\"remove\", GOTO=\"{label}_end\"\n\
         DEVPATH==\"{prefix}\", GOTO=\"{label}_apply\"\n\
         DEVPATH==\"{prefix}/*\", GOTO=\"{label}_apply\"\n\
         GOTO=\"{label}_end\"\n\
         LABEL=\"{label}_apply\"\n\
         {apply}\
         SUBSYSTEM==\"usb\", ENV{{DEVTYPE}}==\"usb_device\", ATTR{{power/control}}=\"on\"\n\
         LABEL=\"{label}_end\"\n"
    ))
}

/// Fail-closed proof from a udev database entry (`/run/udev/data/c<M>:<m>`)
/// that the bridge rule applied to an input node: no `uaccess` tag, and
/// - for a native seat: the node is on that seat;
/// - for an X11 desktop: the node carries exactly the bridge tags for that
///   desktop, libinput is told to ignore it, it is on no other seat than
///   `seat0` (a `seat0` X server hot-adds only `seat0` devices, by
///   `ID_SEAT`), and it lacks logind's `seat` and `power-switch` tags, so
///   logind neither tracks it as a `seat0` device for a console session to
///   take nor acts on its power keys.
#[must_use]
pub fn verify_seat(udev_database: &str, seat: &BridgeSeat) -> bool {
    let has_tag = |tag: &str| {
        udev_database
            .lines()
            .any(|line| (line.starts_with("G:") || line.starts_with("Q:")) && line[2..] == *tag)
    };
    if has_tag("uaccess") {
        return false;
    }
    let seats: Vec<&str> = udev_database
        .lines()
        .filter_map(|line| line.strip_prefix("E:ID_SEAT="))
        .collect();
    match seat {
        BridgeSeat::NativeSeat { seat } => seats == [seat.as_str()],
        BridgeSeat::X11Session { display, .. } => {
            let tags = format!(
                "E:ID_INPUT.tags={XORG_BRIDGE_TAG},{}",
                x11_session_tag(*display)
            );
            let tagged: Vec<&str> = udev_database
                .lines()
                .filter(|line| line.starts_with("E:ID_INPUT.tags="))
                .collect();
            tagged == [tags.as_str()]
                && udev_database
                    .lines()
                    .any(|line| line == "E:LIBINPUT_IGNORE_DEVICE=1")
                && seats.iter().all(|name| *name == "seat0")
                && !has_tag("seat")
                && !has_tag("power-switch")
        }
        BridgeSeat::Forwarded { .. } => {
            let tagged: Vec<&str> = udev_database
                .lines()
                .filter(|line| line.starts_with("E:ID_INPUT.tags="))
                .collect();
            let tags = format!("E:ID_INPUT.tags={XORG_BRIDGE_TAG}");
            // A `hidraw` node carries no input properties; an input node
            // carries the bridge tag alone and libinput's ignore.
            let input = udev_database.lines().any(|line| line == "E:ID_INPUT=1");
            let confined = if input {
                tagged == [tags.as_str()]
                    && udev_database
                        .lines()
                        .any(|line| line == "E:LIBINPUT_IGNORE_DEVICE=1")
            } else {
                tagged.is_empty()
            };
            confined
                && has_tag(FORWARDED_UDEV_TAG)
                && seats.iter().all(|name| *name == "seat0")
                && !has_tag("seat")
                && !has_tag("power-switch")
        }
    }
}

/// Whether a node's POSIX access ACL (the `system.posix_acl_access`
/// extended attribute, Linux's xattr format) gives anyone but the owner,
/// the owning group and others access: a named user or group entry
/// (logind's `uaccess` grants one). Anything that does not parse counts as
/// granting.
#[must_use]
pub fn access_acl_names_anyone(acl: &[u8]) -> bool {
    const VERSION: u32 = 2;
    const ENTRY: usize = 8;
    const ACL_USER: u16 = 0x02;
    const ACL_GROUP: u16 = 0x08;
    let Some((header, entries)) = acl.split_first_chunk::<4>() else {
        return true;
    };
    if u32::from_le_bytes(*header) != VERSION || entries.len() % ENTRY != 0 {
        return true;
    }
    entries.chunks_exact(ENTRY).any(|entry| {
        let tag = u16::from_le_bytes([entry[0], entry[1]]);
        matches!(tag, ACL_USER | ACL_GROUP)
    })
}

/// What the host's drivers made of a forwarded device's input node, from
/// its udev database entry: `Err` with udev's property when it is a
/// keyboard or a pointer (`ID_INPUT_KEYBOARD`, `ID_INPUT_MOUSE`,
/// `ID_INPUT_TABLET`, `ID_INPUT_TOUCHPAD`, `ID_INPUT_TOUCHSCREEN`,
/// `ID_INPUT_POINTINGSTICK`), which Arcen's own input carries and a
/// forwarded device never may. The classifier refused such descriptors
/// already; this is the check after the host bound its drivers.
///
/// # Errors
///
/// The udev property that marks it.
pub fn forwarded_node_role(udev_database: &str) -> Result<(), &'static str> {
    const REFUSED: [&str; 6] = [
        "ID_INPUT_KEYBOARD",
        "ID_INPUT_MOUSE",
        "ID_INPUT_TABLET",
        "ID_INPUT_TOUCHPAD",
        "ID_INPUT_TOUCHSCREEN",
        "ID_INPUT_POINTINGSTICK",
    ];
    REFUSED
        .into_iter()
        .find(|key| {
            udev_database.lines().any(|line| {
                line.strip_prefix("E:")
                    .and_then(|rest| rest.strip_prefix(*key))
                    == Some("=1")
            })
        })
        .map_or(Ok(()), Err)
}

/// The system-wide Xorg class (installed at [`XORG_BRIDGE_IGNORE_PATH`]):
/// every X server ignores bridged devices. A dedicated desktop's own
/// configuration is read after the configuration directories and re-admits
/// its own bridge ([`xorg_session_bridge_class`]).
#[must_use]
pub fn xorg_bridge_ignore_conf() -> String {
    format!(
        "# Arcen: a bridged USB device (Native tablet) belongs to one dedicated Xorg desktop.\n\
         # Every other X server ignores it: the login screen, console sessions, other desktops.\n\
         # Installed by the Arcen Pier installer and removed by its uninstall.\n\
         Section \"InputClass\"\n    \
             Identifier     \"{XORG_BRIDGE_IGNORE_CLASS}\"\n    \
             MatchTag       \"{XORG_BRIDGE_TAG}\"\n    \
             Option         \"Ignore\" \"on\"\n\
         EndSection\n"
    )
}

/// Whether `text` is exactly [`xorg_bridge_ignore_conf`].
#[must_use]
pub fn is_xorg_bridge_ignore_conf(text: &str) -> bool {
    text == xorg_bridge_ignore_conf()
}

/// The classes a dedicated Xorg desktop on `:display` appends last, after its
/// input isolation classes: first every bridged device is ignored again (the
/// isolation classes re-admit Arcen's own virtual devices by name and vendor
/// id, which a bridged device's string descriptors could imitate, and a later
/// class's `Ignore` wins), then exactly this desktop's own bridge is
/// re-admitted, with the xf86-input-wacom driver (libinput is told to ignore
/// bridged nodes), its pressure recalibration off
/// ([`XORG_BRIDGE_PRESSURE_RECALIBRATION`]) and its position averaging off
/// ([`XORG_BRIDGE_RAW_SAMPLE`]).
#[must_use]
pub fn xorg_session_bridge_class(display: u16) -> String {
    render_session_bridge_class(
        display,
        &[
            ("PressureRecalibration", XORG_BRIDGE_PRESSURE_RECALIBRATION),
            ("RawSample", XORG_BRIDGE_RAW_SAMPLE),
        ],
    )
}

/// The bridge classes earlier Piers rendered, newest first: a desktop one
/// of them started keeps confining bridged devices exactly as the current
/// class does (same identifiers, tags, driver and `Ignore`), only its
/// driver tuning differs, so another desktop's Native tablet must not be
/// refused for it.
fn earlier_session_bridge_classes(display: u16) -> [String; 2] {
    [
        // 0.19.x to 0.20.2: pressure recalibration off.
        render_session_bridge_class(
            display,
            &[("PressureRecalibration", XORG_BRIDGE_PRESSURE_RECALIBRATION)],
        ),
        // Before 0.19.x: the driver's own tuning.
        render_session_bridge_class(display, &[]),
    ]
}

fn render_session_bridge_class(display: u16, options: &[(&str, &str)]) -> String {
    let mut lines = String::new();
    for (name, value) in options {
        lines.push_str("    Option         \"");
        lines.push_str(name);
        lines.push_str("\" \"");
        lines.push_str(value);
        lines.push_str("\"\n");
    }
    let options = lines;
    format!(
        "Section \"InputClass\"\n    \
             Identifier     \"{XORG_SESSION_BRIDGE_IGNORE_CLASS}\"\n    \
             MatchTag       \"{XORG_BRIDGE_TAG}\"\n    \
             Option         \"Ignore\" \"on\"\n\
         EndSection\n\
         \n\
         Section \"InputClass\"\n    \
             Identifier     \"{XORG_SESSION_BRIDGE_CLASS}\"\n    \
             MatchTag       \"{}\"\n    \
             Driver         \"wacom\"\n    \
             Option         \"Ignore\" \"off\"\n\
         {options}\
         EndSection\n",
        x11_session_tag(display)
    )
}

/// xf86-input-wacom's `PressureRecalibration` for a bridged tablet: off.
///
/// With it on (the driver's default), the first pressure a pen reports in
/// proximity becomes its zero, for worn pens that never read zero. A tablet
/// on a desk is sampled every few milliseconds, so that first sample is a
/// hover at zero. A bridged tablet's interrupt endpoint is read once per
/// network round trip (Linux `usbhid` keeps one transfer in flight), so a
/// pen put down at an ordinary speed often shows up already in contact: the
/// driver then takes the contact pressure as zero, reports a pressure near
/// nought, and clicks only once the pressure moves away from the landing. Pages
/// and applications draw nothing visible, or broken strokes. The driver's
/// manual documents this downside and the option that turns it off
/// (`wacom(4)`).
pub const XORG_BRIDGE_PRESSURE_RECALIBRATION: &str = "off";

/// xf86-input-wacom's `RawSample` for a bridged tablet: one sample, no
/// averaging.
///
/// The driver moves the pointer to the average of the last `RawSample` raw
/// positions (default 4, `wacom(4)`), which smooths a locally sampled
/// tablet's few-millisecond reports. A bridged tablet's reports arrive one
/// per network round trip, so the average spans several round trips and
/// the X pointer and every application's ink trail the pen by about one
/// and a half reports (ADR 0023: 64 ms behind at a 41.5 ms report interval,
/// while the pen's own reports are current). With one sample the pointer
/// is where the pen's latest report puts it. `Suppress` (the driver's
/// default 2) only drops changes below two tablet units, which a sparse
/// report stream never needs, and is kept.
pub const XORG_BRIDGE_RAW_SAMPLE: &str = "1";

/// The display whose bridge a rendered Xorg configuration re-admits: only
/// when the configuration ends with exactly [`xorg_session_bridge_class`] for
/// it (or the class an earlier Pier rendered, which confines the same
/// way), so no later class can re-admit a bridged device.
#[must_use]
pub fn admitted_bridge_display(config: &str) -> Option<u16> {
    let once = |identifier: &str| config.matches(&format!("\"{identifier}\"")).count() == 1;
    if !once(XORG_SESSION_BRIDGE_CLASS) || !once(XORG_SESSION_BRIDGE_IGNORE_CLASS) {
        return None;
    }
    let config = config.trim_end();
    (1..=MAX_X11_DISPLAY).find(|display| {
        std::iter::once(xorg_session_bridge_class(*display))
            .chain(earlier_session_bridge_classes(*display))
            .any(|class| config.ends_with(class.trim_end()))
    })
}

/// What the adapter found about one running X server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XServerFacts {
    /// Its process id (for the refusal's log line).
    pub pid: u32,
    /// The display it serves, when its command line names one.
    pub display: Option<u16>,
    /// The bridge display its `-config` file re-admits, with every other
    /// bridge ignored after its isolation classes
    /// ([`admitted_bridge_display`]).
    pub admits_bridge: Option<u16>,
    /// Its `-config` file carries a dedicated desktop's input isolation
    /// (which re-admits Arcen's virtual devices by name and vendor id, after
    /// the system-wide ignore class).
    pub ignores_foreign_input: bool,
    /// It read the configuration directories after [`xorg_bridge_ignore_conf`]
    /// was installed (started later, without `-configdir`).
    pub loaded_bridge_ignore: bool,
}

/// Why a dedicated desktop's bridge would not be confined to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum X11IsolationGap {
    /// The system-wide ignore class is not installed.
    IgnoreNotInstalled,
    /// No running X server serves the desktop's display.
    DesktopServerMissing,
    /// The desktop's server does not re-admit its bridge (it was started by
    /// an earlier Pier).
    DesktopPredatesBridgeClass,
    /// Another X server could take the device (it started before the
    /// ignore class was installed, or re-admits this desktop's tag).
    ForeignServer { pid: u32 },
}

/// Checks that a bridged device tagged for the desktop on `:display` reaches
/// that desktop's X server and no other: the desktop ends its configuration
/// with its own bridge classes; another dedicated desktop must too (its
/// isolation classes come after the system-wide ignore class and admit by
/// name and vendor id, which a bridged device could imitate), and every
/// other server must have loaded the system-wide ignore class.
///
/// # Errors
///
/// The first [`X11IsolationGap`] found.
pub fn x11_isolation_in_force(
    ignore_installed: bool,
    servers: &[XServerFacts],
    display: u16,
) -> Result<(), X11IsolationGap> {
    if !ignore_installed {
        return Err(X11IsolationGap::IgnoreNotInstalled);
    }
    let mut own = false;
    for server in servers {
        if server.display == Some(display) {
            if server.admits_bridge != Some(display) {
                return Err(X11IsolationGap::DesktopPredatesBridgeClass);
            }
            own = true;
            continue;
        }
        let confined = server.admits_bridge != Some(display)
            && if server.ignores_foreign_input {
                server.admits_bridge.is_some()
            } else {
                server.loaded_bridge_ignore
            };
        if !confined {
            return Err(X11IsolationGap::ForeignServer { pid: server.pid });
        }
    }
    if own {
        Ok(())
    } else {
        Err(X11IsolationGap::DesktopServerMissing)
    }
}

/// The only HID driver a forwarded device's functions may be bound to:
/// it builds input devices from the report descriptor alone, which the
/// classifier and the guard proved. A vendor driver (`hid-logitech-dj`,
/// `hid-asus`, `hid-lenovo`, `hid-uclogic`, …) can make keys of a vendor
/// collection, so a function another driver bound refuses the device.
/// Linux has no HID `driver_override` and `hid-generic` steps aside for a
/// device a vendor driver matches, unless the system-wide
/// `hid.ignore_special_drivers` is set, so a Pier cannot force it per
/// device: it proves it instead.
pub const FORWARDED_HID_DRIVER: &str = "hid-generic";

/// One HID function (`/sys/bus/hid/devices/<bus>:<vid>:<pid>.<n>`) of a
/// forwarded device: its name and the driver bound to it, `None` while none
/// is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardedHidFunction {
    pub name: String,
    pub driver: Option<String>,
}

/// What one node of a forwarded device is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardedNodeKind {
    /// `/dev/hidraw<N>`.
    Hidraw,
    /// `/dev/input/event<N>`.
    Event,
    /// `/dev/input/js<N>`.
    Joystick,
    /// The device's own USB node, `/dev/bus/usb/<bus>/<device>`: whoever
    /// opens it can claim the device's interfaces through usbfs and read or
    /// drive it past every HID node, so it is the session user's alone as
    /// they are.
    UsbDevice,
}

/// One `hidraw`, `event`, `js` or USB node of a forwarded device, as the
/// adapter read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardedNodeFacts {
    /// `hidraw3`, `event7`, `js0`, `bus/usb/003/002`.
    pub name: String,
    pub kind: ForwardedNodeKind,
    /// Its udev database entry; `None` until udev processed it.
    pub udev_database: Option<String>,
    /// An `event` node's `capabilities/key` bitmap (`None` for other
    /// nodes, or unreadable for an event node, which then counts as keys).
    pub key_bitmap: Option<String>,
    /// Whether its device node exists, is the device and belongs to the
    /// session's user alone (mode `0600`); `None` until the node exists.
    pub owned: Option<bool>,
    /// The node's POSIX access ACL (`system.posix_acl_access`), when it has
    /// one; any named user or group in it refuses the device
    /// ([`access_acl_names_anyone`]).
    pub access_acl: Option<Vec<u8>>,
}

impl ForwardedNodeFacts {
    fn is_event(&self) -> bool {
        self.kind == ForwardedNodeKind::Event
    }
}

/// What the proof of a forwarded device's nodes says now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardedProof {
    /// Not settled yet (no node, no USB node, a function no driver bound
    /// yet, a node udev has not processed or owned yet): look again until
    /// the deadline.
    Pending(String),
    /// Every node and function is the session user's, and nothing is a
    /// keyboard or pointer.
    Proved,
    /// Refused at once: a function another driver than
    /// [`FORWARDED_HID_DRIVER`] bound, a keyboard or pointer, keyboard keys,
    /// or a node off the bridge rule. Its input never reaches the host.
    Refused(String),
}

/// Proves one look at a forwarded device's functions and nodes: refused the
/// moment anything disqualifies it (not at the deadline), pending while
/// something is still settling, proved otherwise. `word_bits` is the width
/// of the key bitmap's words (`usize::BITS` on the host).
#[must_use]
pub fn prove_forwarded(
    functions: &[ForwardedHidFunction],
    nodes: &[ForwardedNodeFacts],
    seat: &BridgeSeat,
    word_bits: u32,
) -> ForwardedProof {
    for function in functions {
        if let Some(driver) = &function.driver {
            if driver != FORWARDED_HID_DRIVER {
                return ForwardedProof::Refused(format!(
                    "the host's {driver} driver took {}, and such a driver can make keys of a \
                     device's reports; Arcen forwards devices only to {FORWARDED_HID_DRIVER}",
                    function.name
                ));
            }
        }
    }
    let mut pending = None;
    for node in nodes {
        if node.is_event()
            && node
                .key_bitmap
                .as_deref()
                .is_none_or(|bitmap| key_bitmap_reaches_keyboard_handler(bitmap, word_bits))
        {
            return ForwardedProof::Refused(format!(
                "{} has keyboard keys, which the console keyboard handler would take",
                node.name
            ));
        }
        match &node.udev_database {
            Some(database) => {
                if let Err(property) = forwarded_node_role(database) {
                    return ForwardedProof::Refused(format!(
                        "the host made {} a keyboard or pointer ({property}); Arcen's own input \
                         carries those",
                        node.name
                    ));
                }
                if !verify_seat(database, seat) {
                    return ForwardedProof::Refused(format!(
                        "{} does not carry the bridge rule of {}",
                        node.name,
                        seat.seat_name()
                    ));
                }
                if node
                    .access_acl
                    .as_deref()
                    .is_some_and(access_acl_names_anyone)
                {
                    return ForwardedProof::Refused(format!(
                        "{} has an access control list for another user or group",
                        node.name
                    ));
                }
            }
            None => {
                pending.get_or_insert_with(|| format!("udev has not processed {} yet", node.name));
            }
        }
        if node.owned != Some(true) {
            pending.get_or_insert_with(|| {
                format!(
                    "{} is not yet the session user's alone (mode 0600)",
                    node.name
                )
            });
        }
    }
    if let Some(function) = functions.iter().find(|function| function.driver.is_none()) {
        return ForwardedProof::Pending(format!("no driver took {} yet", function.name));
    }
    if functions.is_empty() || nodes.is_empty() {
        return ForwardedProof::Pending(
            "the forwarded device presented no HID function or node yet".to_owned(),
        );
    }
    if !nodes
        .iter()
        .any(|node| node.kind == ForwardedNodeKind::UsbDevice)
    {
        return ForwardedProof::Pending(
            "the forwarded device's USB node is not there yet".to_owned(),
        );
    }
    pending.map_or(ForwardedProof::Proved, ForwardedProof::Pending)
}

/// Checks that a forwarded device on `seat0` (tagged [`XORG_BRIDGE_TAG`]
/// alone, [`BridgeSeat::Forwarded`]) reaches no running X server: a
/// dedicated desktop's server re-admits only its own tag after ignoring
/// every bridge, and every other server must have loaded the system-wide
/// ignore class. The desktop on the machine's own monitors (a joined
/// console) is such an other server. No X server at all is fine.
///
/// # Errors
///
/// [`X11IsolationGap::IgnoreNotInstalled`], or
/// [`X11IsolationGap::ForeignServer`] naming the first server that could
/// open it.
pub fn x11_forwarded_isolation_in_force(
    ignore_installed: bool,
    servers: &[XServerFacts],
) -> Result<(), X11IsolationGap> {
    if !ignore_installed {
        return Err(X11IsolationGap::IgnoreNotInstalled);
    }
    for server in servers {
        // A server ending with an Arcen desktop's bridge classes ignores
        // every bridge but its own tag; a dedicated desktop without them
        // admits Arcen's devices by name and vendor id, which a bridged
        // device could imitate; any other server needs the ignore class.
        let confined = server.admits_bridge.is_some()
            || (!server.ignores_foreign_input && server.loaded_bridge_ignore);
        if !confined {
            return Err(X11IsolationGap::ForeignServer { pid: server.pid });
        }
    }
    Ok(())
}

/// What an input node of a bridged device is, from udev's `ID_INPUT_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgedNodeRole {
    /// A pen/stylus surface (`ID_INPUT_TABLET` without pad).
    Pen,
    /// Express keys, rings and strips (`ID_INPUT_TABLET_PAD`).
    Pad,
    /// A touch surface (`ID_INPUT_TOUCHPAD`/`ID_INPUT_TOUCHSCREEN`).
    Touch,
    /// Anything else the device's driver created (mouse-mode reports,
    /// keyboard-style express keys).
    Other,
}

impl BridgedNodeRole {
    /// The role from a udev database entry.
    #[must_use]
    pub fn from_udev_database(udev_database: &str) -> Self {
        let has = |key: &str| {
            udev_database
                .lines()
                .any(|line| line == format!("E:{key}=1"))
        };
        if has("ID_INPUT_TABLET_PAD") {
            Self::Pad
        } else if has("ID_INPUT_TOUCHPAD") || has("ID_INPUT_TOUCHSCREEN") {
            Self::Touch
        } else if has("ID_INPUT_TABLET") {
            Self::Pen
        } else {
            Self::Other
        }
    }
}

/// One verified input event node of a bridged device: facts, never bytes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgedInputNode {
    /// `/dev/input/event<N>`.
    pub devnode: String,
    /// The node's sysfs path (under the port prefix).
    pub devpath: String,
    /// What it is.
    pub role: BridgedNodeRole,
    /// The kernel device name (device-chosen; only logged).
    pub name: String,
    /// The kernel HID driver bound to the node's device (`wacom`,
    /// `hid-generic`, …); empty when unknown.
    #[serde(default)]
    pub kernel_driver: String,
}

impl BridgedInputNode {
    /// Checks the node is an event node under `prefix`.
    ///
    /// # Errors
    ///
    /// [`BridgeSeatError::Node`] otherwise.
    pub fn validate(&self, prefix: &str) -> Result<(), BridgeSeatError> {
        let number = self
            .devnode
            .strip_prefix("/dev/input/event")
            .ok_or(BridgeSeatError::Node)?;
        let leaf = self.devpath.rsplit('/').next().unwrap_or_default();
        if number.is_empty()
            || number.len() > 4
            || !number.bytes().all(|byte| byte.is_ascii_digit())
            || leaf != format!("event{number}")
            || !assigns(prefix, &self.devpath)
            || self.devpath.contains("/../")
        {
            return Err(BridgeSeatError::Node);
        }
        Ok(())
    }
}

/// Whether a dedicated Xorg desktop can use this tablet: one of its nodes is
/// a pen (udev's `ID_INPUT_TABLET`), whichever kernel driver serves it
/// (`wacom`, `hid-generic`, `hid-uclogic`, ...), and xf86-input-wacom (the
/// driver [`xorg_session_bridge_class`] names) is installed. That X driver
/// takes any evdev pen, not only Wacom's (it has a generic model for
/// tablets it does not know), so the kernel driver is no gate (Q-16: any
/// tablet works by default).
#[must_use]
pub fn x11_hotplug_capable(nodes: &[BridgedInputNode], wacom_x_driver: bool) -> bool {
    wacom_x_driver && nodes.iter().any(|node| node.role == BridgedNodeRole::Pen)
}

/// Whether a report descriptor has an input field the kernel's `hid-input`
/// could map to a key the console keyboard handler binds (text VTs, `SysRq`,
/// power). `hid-input` maps keys per field usage, whatever collection the
/// field is in, so every Input item is checked, with its usages paged as
/// Linux (5.3 and later) pages them, against an allowlist of usages that
/// map to buttons and axes only: the Digitizers and Button pages, the
/// Generic Desktop pointer and axis usages (Pointer, Mouse, X, Y, Z, Rx, Ry,
/// Rz, Slider, Dial, Wheel), and the vendor pages `0xFF00` (which
/// `hid-input` ignores) and `0xFF0D` (which it maps to `BTN_MISC` and
/// `ABS_MISC` at most). Every other page, including the vendor pages
/// `hid-input` maps to keyboard keys (`0xFF01`, `0xFF7F`), a Usage Page
/// change between a usage and its Main item, a delimiter, or a malformed
/// descriptor counts as yes. On an X11 desktop a bridged device stays on
/// `seat0`, where that handler binds it, so such interfaces are refused.
#[must_use]
pub fn declares_keyboard(descriptor: &[u8]) -> bool {
    hid_input_usages(descriptor).is_none_or(|usages| {
        usages
            .iter()
            .any(|usage| !x11_allowed_usages(usage.page, usage.low, usage.high))
    })
}

/// Whether every usage `first..=last` on `page` maps to a button or an axis.
fn x11_allowed_usages(page: u16, first: u16, last: u16) -> bool {
    const DIGITIZER: u16 = 0x0D;
    const BUTTON: u16 = 0x09;
    const GENERIC_DESKTOP: u16 = 0x01;
    let generic = |usage: u16| matches!(usage, 0x01 | 0x02 | 0x30..=0x38);
    match page {
        DIGITIZER | BUTTON | 0xFF00 | 0xFF0D => true,
        GENERIC_DESKTOP => first <= last && (first..=last).all(generic),
        _ => false,
    }
}

/// Usages a Local item declared: one usage or a range, with its page as
/// the kernel completes it, and whether it was extended (a 4-byte item
/// naming its own page, which the kernel never re-pages).
#[derive(Debug, Clone, Copy)]
struct PendingUsages {
    page: u16,
    low: u16,
    high: u16,
    extended: bool,
}

/// One Local item: a usage, or the bounds of a range. The kernel expands
/// Minimum..=Maximum when it reads the Maximum, completing each with the
/// page in effect then unless the Maximum is extended. `None` refuses the
/// descriptor, as do a reversed range and bounds of different item widths
/// (one four-byte, one short), which the kernel expands from the raw 32-bit
/// values over thousands of usages it never names.
fn local_item(
    pending: &mut Vec<PendingUsages>,
    minimum: &mut Option<(u32, usize)>,
    tag: u8,
    size: usize,
    value: u32,
    page: u16,
) -> Option<()> {
    if pending.len() >= crate::hid_digitizer::MAX_LOCAL_USAGES {
        return None;
    }
    let split = |value: u32| ((value >> 16) as u16, (value & 0xFFFF) as u16);
    match tag {
        0x0 if size == 4 => {
            let (page, id) = split(value);
            pending.push(PendingUsages {
                page,
                low: id,
                high: id,
                extended: true,
            });
        }
        0x0 => {
            let id = u16::try_from(value).ok()?;
            pending.push(PendingUsages {
                page,
                low: id,
                high: id,
                extended: false,
            });
        }
        0x1 => *minimum = Some((value, size)),
        0x2 => {
            let (low, low_size) = (*minimum)?;
            if low > value || (low_size == 4) != (size == 4) {
                return None;
            }
            if size == 4 {
                let ((low_page, low), (high_page, high)) = (split(low), split(value));
                if low_page != high_page {
                    return None;
                }
                pending.push(PendingUsages {
                    page: high_page,
                    low,
                    high,
                    extended: true,
                });
            } else {
                pending.push(PendingUsages {
                    page,
                    low: u16::try_from(low).ok()?,
                    high: u16::try_from(value).ok()?,
                    extended: false,
                });
            }
        }
        // Delimiters (alternative usages): never on a tablet.
        0xA => return None,
        _ => {}
    }
    Some(())
}

/// Every usage range declared for an Input item, in any collection at any
/// depth, paged as Linux's `hid_parser_main` pages it: a short usage takes
/// the Usage Page in effect when it is declared, and at the Main item
/// `hid_concatenate_last_usage_page` re-pages the pending short usages, from
/// the last back to the first already on the Main item's page, to that page.
/// `None` for a malformed descriptor, a delimiter, or a Usage Page change
/// (an item or a Pop) between a short usage and its Main item (the fail-safe:
/// real tablets never do it).
fn hid_input_usages(descriptor: &[u8]) -> Option<Vec<PendingUsages>> {
    if descriptor.is_empty()
        || descriptor.len() > crate::hid_digitizer::MAX_HID_REPORT_DESCRIPTOR_BYTES
    {
        return None;
    }
    let mut ranges = Vec::new();
    let mut page: u16 = 0;
    let mut pages: Vec<u16> = Vec::new();
    let mut pending: Vec<PendingUsages> = Vec::new();
    let mut minimum: Option<(u32, usize)> = None;
    let mut at = 0;
    while at < descriptor.len() {
        let prefix = descriptor[at];
        if prefix == 0xFE {
            // Long item: skip it (no long items are defined).
            let size = usize::from(*descriptor.get(at + 1)?);
            at = at.checked_add(3 + size)?;
            continue;
        }
        let size = match prefix & 0x03 {
            3 => 4,
            size => usize::from(size),
        };
        let data = descriptor.get(at + 1..at + 1 + size)?;
        at += 1 + size;
        let value = data
            .iter()
            .rev()
            .fold(0_u32, |value, byte| (value << 8) | u32::from(*byte));
        let short_pending = || pending.iter().any(|usage| !usage.extended);
        match (prefix >> 2) & 0x03 {
            // Main.
            0 => {
                for usage in pending.iter_mut().rev() {
                    if usage.extended {
                        continue;
                    }
                    if usage.page == page {
                        break;
                    }
                    usage.page = page;
                }
                if prefix >> 4 == 0x8 {
                    ranges.append(&mut pending);
                }
                pending.clear();
                minimum = None;
            }
            // Global.
            1 => match prefix >> 4 {
                0x0 => {
                    let next = u16::try_from(value).ok()?;
                    if next != page && short_pending() {
                        return None;
                    }
                    page = next;
                }
                0xA => {
                    if pages.len() >= crate::hid_digitizer::MAX_GLOBAL_STACK_DEPTH {
                        return None;
                    }
                    pages.push(page);
                }
                0xB => {
                    let next = pages.pop()?;
                    if next != page && short_pending() {
                        return None;
                    }
                    page = next;
                }
                _ => {}
            },
            // Local.
            2 => local_item(&mut pending, &mut minimum, prefix >> 4, size, value, page)?,
            _ => return None,
        }
    }
    Some(ranges)
}

/// Whether an input device's `capabilities/key` bitmap (sysfs: hexadecimal
/// words of `word_bits` bits, most significant first) holds a key the
/// kernel's console keyboard handler binds: any code below `BTN_MISC`
/// (`0x100`) or a braille dot (`0x1f1`–`0x1fa`), as `kbd_match` tests. A
/// bitmap that does not parse counts as holding one.
#[must_use]
pub fn key_bitmap_reaches_keyboard_handler(bitmap: &str, word_bits: u32) -> bool {
    let words: Option<Vec<u64>> = bitmap
        .split_whitespace()
        .rev()
        .map(|word| u64::from_str_radix(word, 16).ok())
        .collect();
    let Some(words) = words else {
        return true;
    };
    if words.is_empty() || !matches!(word_bits, 32 | 64) {
        return true;
    }
    let set = |code: u32| {
        words
            .get((code / word_bits) as usize)
            .is_some_and(|word| word >> (code % word_bits) & 1 == 1)
    };
    (1..0x100).any(set) || (0x1f1..=0x1fa).any(set)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PORT: &str = "/devices/platform/vhci_hcd.0/usb3/3-1";

    fn x11() -> BridgeSeat {
        BridgeSeat::x11_session(58, [0xde, 0xad, 0xbe, 0xef, 0, 1, 2, 3]).unwrap()
    }

    #[test]
    fn names_round_trip_and_reject_injection() {
        let seat = x11();
        assert_eq!(seat.seat_name(), "arcen-x11-58-deadbeef00010203");
        assert_eq!(BridgeSeat::parse(&seat.seat_name()), Ok(seat.clone()));
        assert_eq!(
            seat.rule_file_name(),
            "72-arcen-usb-bridge-x11-58-deadbeef00010203.rules"
        );
        assert!(is_rule_file(&seat.rule_file_name()));
        let native = BridgeSeat::parse("seat-arcen-pen-7f3a").unwrap();
        assert_eq!(
            native.rule_file_name(),
            "72-arcen-usb-bridge-pen-7f3a.rules"
        );
        for display in [0, 100, 600] {
            assert!(BridgeSeat::x11_session(display, [0; 8]).is_err());
        }
        for bad in [
            "seat0",
            "arcen-x11-58-DEADBEEF00010203",
            "arcen-x11-58-deadbeef",
            "arcen-x11-058-deadbeef00010203",
            "arcen-x11-0-deadbeef00010203",
            "arcen-x11-100-deadbeef00010203",
            "arcen-x11--deadbeef00010203",
            "arcen-x11-58-deadbeef00010203\"",
            "seat-arcen-usb-deadbeef00010203",
            "seat-arcen-pen-",
            "seat-arcen-pen-a\"b",
            "seat-arcen-pen-a/b",
            "seat-arcen-pen-a\nENV{X}=\"y\"",
        ] {
            assert!(BridgeSeat::parse(bad).is_err(), "{bad}");
        }
        assert!(!is_rule_file("72-arcen-usb-bridge-.rules"));
        assert!(!is_rule_file("72-arcen-usb-bridge-x.rules.tmp"));
        assert!(!is_rule_file("61-mutter.rules"));
    }

    #[test]
    fn only_virtual_controller_ports_are_prefixes() {
        for good in [
            PORT,
            "/devices/platform/vhci_hcd.0/usb4/4-8",
            "/devices/platform/usb_vhci_hcd.2/usb7/7-1",
        ] {
            assert_eq!(validate_port_prefix(good), Ok(()), "{good}");
        }
        for bad in [
            "/devices/pci0000:00/0000:00:14.0/usb1/1-1",
            "/devices/platform/vhci_hcd.0/usb3",
            "/devices/platform/vhci_hcd.0/usb3/4-1",
            "/devices/platform/vhci_hcd.0/usb3/3-01",
            "/devices/platform/vhci_hcd.0/usb3/3-1/3-1:1.0",
            "/devices/platform/vhci_hcd.0/usb3/3-1*",
            "/devices/platform/vhci_hcd.x/usb3/3-1",
            "devices/platform/vhci_hcd.0/usb3/3-1",
        ] {
            assert!(validate_port_prefix(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_rule_assigns_its_own_port_subtree_and_nothing_else() {
        assert!(assigns(PORT, PORT));
        assert!(assigns(
            PORT,
            "/devices/platform/vhci_hcd.0/usb3/3-1/3-1:1.0/0003:056A:0317.0001/input/input9/event9"
        ));
        assert!(!assigns(PORT, "/devices/platform/vhci_hcd.0/usb3/3-10"));
        assert!(!assigns(
            PORT,
            "/devices/platform/vhci_hcd.0/usb3/3-2/3-2:1.0"
        ));
        assert!(!assigns(
            PORT,
            "/devices/pci0000:00/0000:00:14.0/usb1/1-1/1-1:1.0"
        ));
        assert!(!assigns(
            PORT,
            "/devices/virtual/misc/uhid/0003:056A:0029.0006"
        ));
        assert!(!assigns(
            "/devices/pci0000:00/usb1/1-1",
            "/devices/pci0000:00/usb1/1-1"
        ));
    }

    fn assert_common_rule_shape(rule: &str) {
        assert!(rule.contains("ACTION==\"remove\", GOTO="));
        assert!(rule.contains(&format!("DEVPATH==\"{PORT}\", GOTO=")));
        assert!(rule.contains(&format!("DEVPATH==\"{PORT}/*\", GOTO=")));
        // `uaccess` goes: removed, or cleared with every tag (forwarded).
        assert!(rule.contains("TAG-=\"uaccess\"") || rule.contains("TAG=\"arcen_forwarded\""));
        assert!(rule.contains("ATTR{power/control}=\"on\""));
        assert!(is_bridge_rule_text(&format!(
            "# arcen-owner-pid: 7\n{rule}"
        )));
        assert_eq!(rule_port(rule), Some(PORT));
        // Every GOTO has its LABEL.
        for label in ["_apply\"", "_end\""] {
            assert_eq!(rule.matches(label).count(), 3, "{label}");
        }
    }

    #[test]
    fn the_x11_rule_tags_the_nodes_for_one_desktop_and_keeps_them_on_seat0() {
        let rule = udev_rule(PORT, &x11()).unwrap();
        assert_common_rule_shape(&rule);
        assert!(rule.contains(
            "SUBSYSTEM==\"input\", ENV{ID_INPUT.tags}=\"arcen_bridge,arcen_bridge_58\", ENV{LIBINPUT_IGNORE_DEVICE}=\"1\""
        ));
        assert!(rule.contains("belongs to X11 display :58 (arcen-x11-58-deadbeef00010203)"));
        assert!(rule.contains("TAG-=\"uaccess\", TAG-=\"seat\", TAG-=\"power-switch\"\n"));
        // A seat0 X server hot-adds only seat0 devices: no seat is set.
        assert!(!rule.contains("ID_SEAT"));
        assert!(!rule.contains("SYMLINK"));
        assert!(udev_rule("/devices/pci0000:00/usb1/1-1", &x11()).is_err());
    }

    #[test]
    fn the_native_seat_rule_is_unchanged() {
        let native = BridgeSeat::parse("seat-arcen-pen-7f3a").unwrap();
        let rule = udev_rule(PORT, &native).unwrap();
        assert_common_rule_shape(&rule);
        assert!(rule.contains("ENV{ID_SEAT}=\"seat-arcen-pen-7f3a\", TAG-=\"uaccess\""));
        assert!(rule.contains(
            "SUBSYSTEM==\"input\", KERNEL==\"event*\", SYMLINK+=\"input/arcen-bridge-pen-7f3a-%k\""
        ));
        assert!(rule.contains("belongs to seat-arcen-pen-7f3a, never seat0."));
        assert!(!rule.contains("ID_INPUT.tags"));
        assert_eq!(
            rule_port("# Arcen: bridged USB port /devices/pci0/usb1/1-1 belongs to x\n"),
            None
        );
        assert!(!is_bridge_rule_text("ENV{ID_SEAT}=\"seat-arcen-pen-x\"\n"));
    }

    #[test]
    fn the_udev_database_must_prove_the_rule_applied() {
        let native = BridgeSeat::parse("seat-arcen-pen-7f3a").unwrap();
        let on_seat = "E:ID_INPUT=1\nE:ID_SEAT=seat-arcen-pen-7f3a\nG:seat-arcen-pen-7f3a\n";
        assert!(verify_seat(on_seat, &native));
        assert!(!verify_seat(&format!("{on_seat}G:uaccess\n"), &native));
        assert!(!verify_seat(
            &format!("{on_seat}E:ID_SEAT=seat0\n"),
            &native
        ));
        assert!(!verify_seat("E:ID_INPUT=1\n", &native));

        let seat = x11();
        let good = "E:ID_INPUT=1\nE:ID_INPUT_TABLET=1\nE:ID_INPUT.tags=arcen_bridge,arcen_bridge_58\nE:LIBINPUT_IGNORE_DEVICE=1\nG:systemd\n";
        assert!(verify_seat(good, &seat));
        assert!(verify_seat(&format!("{good}E:ID_SEAT=seat0\n"), &seat));
        assert!(!verify_seat(&format!("{good}G:uaccess\n"), &seat));
        assert!(!verify_seat(&format!("{good}Q:uaccess\n"), &seat));
        // logind's seat tag would let a console session take the node.
        assert!(!verify_seat(&format!("{good}G:seat\n"), &seat));
        assert!(!verify_seat(&format!("{good}Q:seat\n"), &seat));
        // Nor logind's power-switch tag (power keys acting on the host).
        assert!(!verify_seat(&format!("{good}G:power-switch\n"), &seat));
        assert!(!verify_seat(
            &format!("{good}E:ID_SEAT=seat-arcen-pen-x\n"),
            &seat
        ));
        assert!(!verify_seat(
            &good.replace("arcen_bridge_58", "arcen_bridge_59"),
            &seat
        ));
        assert!(!verify_seat(&good.replace("arcen_bridge,", ""), &seat));
        assert!(!verify_seat(
            &good.replace("E:LIBINPUT_IGNORE_DEVICE=1\n", ""),
            &seat
        ));
        assert!(!verify_seat(
            &good.replace("E:ID_INPUT.tags=arcen_bridge,arcen_bridge_58\n", ""),
            &seat
        ));
        assert!(!verify_seat("", &seat));
        assert!(!verify_seat(on_seat, &seat));
        assert!(!verify_seat(good, &native));
    }

    #[test]
    fn the_xorg_classes_ignore_every_bridge_and_readmit_only_the_desktops_own() {
        let ignore = xorg_bridge_ignore_conf();
        assert!(ignore.contains("MatchTag       \"arcen_bridge\"\n"));
        assert!(ignore.contains("Option         \"Ignore\" \"on\"\n"));
        assert!(is_xorg_bridge_ignore_conf(&ignore));
        assert!(!is_xorg_bridge_ignore_conf(
            &ignore.replace("\"on\"", "\"off\"")
        ));
        assert!(XORG_BRIDGE_IGNORE_PATH.starts_with("/etc/X11/xorg.conf.d/"));

        let class = xorg_session_bridge_class(58);
        // Every bridge is ignored again first, then only this desktop's own
        // is re-admitted (a later class's Ignore wins).
        let ignore_all = class.find("MatchTag       \"arcen_bridge\"\n").unwrap();
        let own = class.find("MatchTag       \"arcen_bridge_58\"\n").unwrap();
        assert!(ignore_all < own);
        assert!(class[ignore_all..own].contains("Option         \"Ignore\" \"on\"\n"));
        assert!(class[own..].contains("Driver         \"wacom\"\n"));
        assert!(class[own..].contains("Option         \"Ignore\" \"off\"\n"));
        // A pen sampled once per round trip often lands already in contact:
        // its contact pressure must not become the zero.
        assert!(class[own..].contains("Option         \"PressureRecalibration\" \"off\"\n"));
        // Reports arrive one per round trip: averaging them makes ink trail.
        assert!(class[own..].contains("Option         \"RawSample\" \"1\"\n"));
        let config = format!("Section \"ServerFlags\"\nEndSection\n\n{class}");
        assert_eq!(admitted_bridge_display(&config), Some(58));
        // A desktop an earlier Pier started confines its bridge the same
        // way, with older driver tuning: still recognised.
        let earlier = config.replace("    Option         \"RawSample\" \"1\"\n", "");
        assert_ne!(earlier, config);
        assert_eq!(admitted_bridge_display(&earlier), Some(58));
        let oldest = earlier.replace("    Option         \"PressureRecalibration\" \"off\"\n", "");
        assert_eq!(admitted_bridge_display(&oldest), Some(58));
        // A class after them could re-admit a bridged device: not admitted.
        let followed = format!("{config}\nSection \"InputClass\"\nEndSection\n");
        assert_eq!(admitted_bridge_display(&followed), None);
        let doubled = format!("{class}{class}");
        assert_eq!(admitted_bridge_display(&doubled), None);
        assert_eq!(
            admitted_bridge_display("Section \"ServerFlags\"\nEndSection\n"),
            None
        );
        let widened = config.replace("\"arcen_bridge_58\"", "\"arcen_bridge\"");
        assert_eq!(admitted_bridge_display(&widened), None);
        let extended = config.replace("    Driver", "    MatchProduct   \"x\"\n    Driver");
        assert_eq!(admitted_bridge_display(&extended), None);
    }

    fn server(pid: u32, display: Option<u16>) -> XServerFacts {
        XServerFacts {
            pid,
            display,
            admits_bridge: None,
            ignores_foreign_input: false,
            loaded_bridge_ignore: false,
        }
    }

    #[test]
    fn a_bridge_needs_its_desktop_to_admit_it_and_every_other_server_to_ignore_it() {
        let desktop = XServerFacts {
            admits_bridge: Some(58),
            ignores_foreign_input: true,
            ..server(10, Some(58))
        };
        let greeter = XServerFacts {
            loaded_bridge_ignore: true,
            ..server(20, Some(0))
        };
        let other_desktop = XServerFacts {
            admits_bridge: Some(59),
            ignores_foreign_input: true,
            ..server(30, Some(59))
        };
        // Another desktop without the final bridge classes (an earlier Pier)
        // re-admits by name and vendor id after the system-wide ignore
        // class: a bridged device imitating its virtual devices would reach
        // it, whenever it started.
        let old_other_desktop = XServerFacts {
            admits_bridge: None,
            loaded_bridge_ignore: true,
            ..other_desktop.clone()
        };
        assert_eq!(
            x11_isolation_in_force(true, &[desktop.clone(), old_other_desktop], 58),
            Err(X11IsolationGap::ForeignServer { pid: 30 })
        );
        let ok = [desktop.clone(), greeter.clone(), other_desktop.clone()];
        assert_eq!(x11_isolation_in_force(true, &ok, 58), Ok(()));
        assert_eq!(
            x11_isolation_in_force(false, &ok, 58),
            Err(X11IsolationGap::IgnoreNotInstalled)
        );
        // A login screen started before the ignore class was installed.
        let stale_greeter = server(20, Some(0));
        assert_eq!(
            x11_isolation_in_force(true, &[desktop.clone(), stale_greeter], 58),
            Err(X11IsolationGap::ForeignServer { pid: 20 })
        );
        // A server that re-admits this desktop's tag is never acceptable.
        let squatter = XServerFacts {
            admits_bridge: Some(58),
            loaded_bridge_ignore: true,
            ..server(40, None)
        };
        assert_eq!(
            x11_isolation_in_force(true, &[desktop.clone(), squatter], 58),
            Err(X11IsolationGap::ForeignServer { pid: 40 })
        );
        let old_desktop = XServerFacts {
            admits_bridge: None,
            ..desktop.clone()
        };
        assert_eq!(
            x11_isolation_in_force(true, &[old_desktop, greeter.clone()], 58),
            Err(X11IsolationGap::DesktopPredatesBridgeClass)
        );
        assert_eq!(
            x11_isolation_in_force(true, &[greeter], 58),
            Err(X11IsolationGap::DesktopServerMissing)
        );
    }

    fn node(index: u32, role: BridgedNodeRole, driver: &str) -> BridgedInputNode {
        BridgedInputNode {
            devnode: format!("/dev/input/event{index}"),
            devpath: format!("{PORT}/3-1:1.0/0003:056A:0317.0001/input/input{index}/event{index}"),
            role,
            name: "Wacom Intuos5 touch L Pen".to_owned(),
            kernel_driver: driver.to_owned(),
        }
    }

    #[test]
    fn an_x11_desktop_takes_any_pen_whichever_kernel_driver_serves_it() {
        let pen = node(9, BridgedNodeRole::Pen, "wacom");
        let pad = node(10, BridgedNodeRole::Pad, "wacom");
        assert!(x11_hotplug_capable(&[pen.clone(), pad.clone()], true));
        assert!(!x11_hotplug_capable(&[pen], false));
        assert!(!x11_hotplug_capable(&[pad], true));
        for driver in ["hid-generic", "hid-uclogic", "hid-multitouch"] {
            assert!(x11_hotplug_capable(
                &[node(9, BridgedNodeRole::Pen, driver)],
                true
            ));
        }
        assert!(!x11_hotplug_capable(
            &[node(9, BridgedNodeRole::Other, "hid-generic")],
            true
        ));
    }

    /// The kernel's console keyboard handler binds any device with
    /// keyboard keys; a bridged tablet on an X11 desktop stays on seat0, so
    /// keyboard-capable interfaces are refused there.
    #[test]
    fn keyboard_interfaces_and_keyboard_keys_are_recognized() {
        use crate::descriptor_fixtures::BOOT_KEYBOARD;
        assert!(declares_keyboard(BOOT_KEYBOARD));
        for descriptor in [
            crate::INTUOS5_PEN_REPORT_DESCRIPTOR,
            crate::INTUOS5_TOUCH_REPORT_DESCRIPTOR,
            crate::INTUOS5_MOUSE_REPORT_DESCRIPTOR,
        ] {
            assert!(!declares_keyboard(descriptor));
        }
        assert!(declares_keyboard(&[0xff]));
        // hid-input maps keys per field, whatever the collection: keyboard
        // usages inside a Digitizer collection, Consumer usages, Generic
        // Desktop System Control (power, sleep) and nested Keyboard
        // collections are all refused; buttons and axes are not.
        let digitizer_with = |page: u8, usages: &[u8]| {
            let mut descriptor = vec![0x05, 0x0D, 0x09, 0x02, 0xA1, 0x01, 0x05, page];
            descriptor.extend_from_slice(usages);
            descriptor.extend_from_slice(&[0x75, 0x01, 0x95, 0x01, 0x81, 0x02, 0xC0]);
            descriptor
        };
        assert!(declares_keyboard(&digitizer_with(0x07, &[0x09, 0x46])));
        assert!(declares_keyboard(&digitizer_with(
            0x07,
            &[0x19, 0x00, 0x29, 0xFF]
        )));
        assert!(declares_keyboard(&digitizer_with(0x0C, &[0x09, 0xE9])));
        assert!(declares_keyboard(&digitizer_with(0x01, &[0x09, 0x81])));
        assert!(declares_keyboard(&digitizer_with(
            0x01,
            &[0x19, 0x30, 0x29, 0x81]
        )));
        assert!(!declares_keyboard(&digitizer_with(
            0x09,
            &[0x19, 0x01, 0x29, 0x10]
        )));
        assert!(!declares_keyboard(&digitizer_with(
            0x01,
            &[0x09, 0x30, 0x09, 0x31, 0x09, 0x38]
        )));
        assert!(!declares_keyboard(&digitizer_with(
            0x0D,
            &[0x09, 0x42, 0x09, 0x30]
        )));
        let vendor = [
            0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x09, 0x01, 0x75, 0x08, 0x95, 0x01, 0x81,
            0x02, 0xC0,
        ];
        assert!(!declares_keyboard(&vendor));
        // An extended usage names its own page.
        let extended = [
            0x05, 0x0D, 0x09, 0x02, 0xA1, 0x01, 0x0B, 0x46, 0x00, 0x07, 0x00, 0x75, 0x01, 0x95,
            0x01, 0x81, 0x02, 0xC0,
        ];
        assert!(declares_keyboard(&extended));
        // A Keyboard collection nested in a Digitizer application.
        let nested = [
            0x05, 0x0D, 0x09, 0x02, 0xA1, 0x01, 0x05, 0x01, 0x09, 0x06, 0xA1, 0x02, 0x05, 0x07,
            0x09, 0x04, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, 0xC0, 0xC0,
        ];
        assert!(declares_keyboard(&nested));
        // Push/pop restores the page.
        let pushed = [
            0x05, 0x0D, 0x09, 0x02, 0xA1, 0x01, 0xA4, 0x05, 0x09, 0xB4, 0x09, 0x46, 0x75, 0x01,
            0x95, 0x01, 0x81, 0x02, 0xC0,
        ];
        assert!(!declares_keyboard(&pushed));
        assert!(declares_keyboard(&[]));
        assert!(declares_keyboard(&[0x05]));
        // The Intuos5's pen, pad and touch nodes on Rocky 9 (`B: KEY=`):
        // buttons only, no console keyboard handler.
        for buttons in [
            "1cdf 1f0000 0 0 0 0",
            "800 1ff 0 0 0 0",
            "e520 0 0 0 0 0",
            "0",
        ] {
            assert!(
                !key_bitmap_reaches_keyboard_handler(buttons, 64),
                "{buttons}"
            );
        }
        // KEY_ESC (1), KEY_SYSRQ (99), KEY_BRL_DOT1 (0x1f1).
        assert!(key_bitmap_reaches_keyboard_handler("2", 64));
        assert!(key_bitmap_reaches_keyboard_handler("0 800000000", 64));
        assert!(key_bitmap_reaches_keyboard_handler(
            "2000000000000 0 0 0 0 0 0 0",
            64
        ));
        assert!(key_bitmap_reaches_keyboard_handler("2", 32));
        assert!(key_bitmap_reaches_keyboard_handler("zz", 64));
        assert!(key_bitmap_reaches_keyboard_handler("", 64));
    }

    /// Linux counts a usage range from the raw 32-bit bounds, so a four-byte
    /// bound beside a short one, or a reversed range, expands to usages the
    /// descriptor never names: both are refused.
    #[test]
    fn mixed_width_and_reversed_usage_ranges_are_refused() {
        let game_pad = |range: &[u8]| {
            let mut descriptor = vec![0x05, 0x01, 0x09, 0x05, 0xA1, 0x01];
            descriptor.extend_from_slice(range);
            descriptor.extend_from_slice(&[0x75, 0x01, 0x95, 0x09, 0x81, 0x02, 0xC0]);
            descriptor
        };
        // GD 0x0030..=0x302F to Linux, power and sleep included.
        assert!(declares_keyboard(&game_pad(&[
            0x05, 0x01, 0x1B, 0x30, 0x00, 0x01, 0x00, 0x29, 0x38
        ])));
        assert!(declares_keyboard(&game_pad(&[
            0x05, 0x09, 0x1A, 0xF0, 0xFF, 0x2B, 0xF8, 0xFF, 0x09, 0x00
        ])));
        assert!(declares_keyboard(&game_pad(&[
            0x05, 0x09, 0x19, 0x10, 0x29, 0x01
        ])));
        // One width, in order: buttons and axes only.
        assert!(!declares_keyboard(&game_pad(&[
            0x05, 0x09, 0x19, 0x01, 0x29, 0x09
        ])));
        assert!(!declares_keyboard(&game_pad(&[
            0x1B, 0x01, 0x00, 0x09, 0x00, 0x2B, 0x09, 0x00, 0x09, 0x00
        ])));
    }

    /// Linux pages usages at each Main item (`hid_concatenate_last_usage_page`)
    /// and maps some vendor pages to keyboard keys: the check follows both.
    #[test]
    fn usages_are_paged_as_linux_pages_them_and_only_ignored_vendor_pages_pass() {
        // Linux re-pages short usages to the page in effect at the Main
        // item: Button 0x46 declared, then Usage Page Keyboard, is
        // KEY_SYSRQ. Refused (re-paged, and the fail-safe).
        let repaged = [
            0x05, 0x09, 0x09, 0x46, 0x05, 0x07, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02,
        ];
        assert!(declares_keyboard(&repaged));
        let repaged_range = [0x05, 0x09, 0x19, 0x00, 0x29, 0xFF, 0x05, 0x07, 0x81, 0x02];
        assert!(declares_keyboard(&repaged_range));
        // The re-paging itself, without the fail-safe: a page changed by
        // a Pop counts too.
        let popped = [
            0x05, 0x07, 0xA4, 0x05, 0x09, 0x09, 0x46, 0xB4, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02,
        ];
        assert!(declares_keyboard(&popped));
        assert_eq!(
            hid_input_usages(&[
                0x05, 0x09, 0x09, 0x46, 0x0B, 0x01, 0x00, 0x0D, 0x00, 0x81, 0x02
            ])
            .map(|usages| usages
                .iter()
                .map(|usage| (usage.page, usage.low))
                .collect::<Vec<_>>()),
            Some(vec![(0x09, 0x46), (0x0D, 0x01)]),
            "an extended usage keeps its page, a short one its declared page"
        );
        // Vendor pages hid-input maps to keyboard keys are refused; the
        // ones it ignores or maps to BTN_MISC/ABS_MISC are not.
        for vendor_page in [[0x01, 0xFF], [0x7F, 0xFF], [0x31, 0xFF], [0xFF, 0x00]] {
            let descriptor = [
                0x06,
                vendor_page[0],
                vendor_page[1],
                0x09,
                0x01,
                0x75,
                0x01,
                0x95,
                0x01,
                0x81,
                0x02,
            ];
            assert!(declares_keyboard(&descriptor), "{vendor_page:02x?}");
        }
        for vendor_page in [[0x00, 0xFF], [0x0D, 0xFF]] {
            let descriptor = [
                0x06,
                vendor_page[0],
                vendor_page[1],
                0x09,
                0x01,
                0x75,
                0x01,
                0x95,
                0x01,
                0x81,
                0x02,
            ];
            assert!(!declares_keyboard(&descriptor), "{vendor_page:02x?}");
        }
        // The Intuos5 declares no usage page between a usage and its Main
        // item (the fail-safe would refuse it otherwise).
        for descriptor in [
            crate::INTUOS5_PEN_REPORT_DESCRIPTOR,
            crate::INTUOS5_TOUCH_REPORT_DESCRIPTOR,
            crate::INTUOS5_MOUSE_REPORT_DESCRIPTOR,
        ] {
            assert!(hid_input_usages(descriptor).is_some());
        }
    }

    #[test]
    fn nodes_must_be_event_nodes_under_their_port() {
        assert_eq!(node(9, BridgedNodeRole::Pen, "").validate(PORT), Ok(()));
        let mut outside = node(11, BridgedNodeRole::Pen, "");
        outside.devpath =
            "/devices/platform/vhci_hcd.0/usb3/3-2/3-2:1.0/input/input11/event11".into();
        assert!(outside.validate(PORT).is_err());
        let mut mismatch = node(12, BridgedNodeRole::Pen, "");
        mismatch.devnode = "/dev/input/event13".into();
        assert!(mismatch.validate(PORT).is_err());
        let mut not_event = node(14, BridgedNodeRole::Pen, "");
        not_event.devnode = "/dev/hidraw0".into();
        assert!(not_event.validate(PORT).is_err());
    }

    #[test]
    fn roles_come_from_udev() {
        assert_eq!(
            BridgedNodeRole::from_udev_database("E:ID_INPUT=1\nE:ID_INPUT_TABLET=1\n"),
            BridgedNodeRole::Pen
        );
        assert_eq!(
            BridgedNodeRole::from_udev_database("E:ID_INPUT_TABLET=1\nE:ID_INPUT_TABLET_PAD=1\n"),
            BridgedNodeRole::Pad
        );
        assert_eq!(
            BridgedNodeRole::from_udev_database("E:ID_INPUT_TOUCHPAD=1\n"),
            BridgedNodeRole::Touch
        );
        // A Wacom "Finger" node is tagged as both.
        assert_eq!(
            BridgedNodeRole::from_udev_database("E:ID_INPUT_TABLET=1\nE:ID_INPUT_TOUCHPAD=1\n"),
            BridgedNodeRole::Touch
        );
        assert_eq!(
            BridgedNodeRole::from_udev_database("E:ID_INPUT_MOUSE=1\n"),
            BridgedNodeRole::Other
        );
    }

    #[test]
    fn a_forwarded_device_belongs_to_its_user_on_seat0_and_to_no_display_server() {
        let seat = BridgeSeat::forwarded(1000, [0xde, 0xad, 0xbe, 0xef, 0, 1, 2, 3]).unwrap();
        assert_eq!(seat.seat_name(), "arcen-hid-1000-deadbeef00010203");
        assert_eq!(BridgeSeat::parse(&seat.seat_name()), Ok(seat.clone()));
        assert_eq!(
            seat.rule_file_name(),
            "72-arcen-usb-bridge-hid-1000-deadbeef00010203.rules"
        );
        assert!(is_rule_file(&seat.rule_file_name()));
        for name in [
            "arcen-hid-0-deadbeef00010203",
            "arcen-hid-01000-deadbeef00010203",
            "arcen-hid-4294967295-deadbeef00010203",
            "arcen-hid-1000-deadbeef0001020",
            "arcen-hid-1000-DEADBEEF00010203",
            "arcen-hid-1000",
            "arcen-hid--deadbeef00010203",
            "arcen-hid-10a0-deadbeef00010203",
        ] {
            assert_eq!(
                BridgeSeat::parse(name),
                Err(BridgeSeatError::SeatName),
                "{name}"
            );
        }
        assert_eq!(
            BridgeSeat::forwarded(0, [0; 8]),
            Err(BridgeSeatError::SeatName)
        );

        let rule = udev_rule(PORT, &seat).unwrap();
        assert_common_rule_shape(&rule);
        // One tag assigned, which clears every earlier one, sticky too: a
        // joystick's `uaccess` from 70-uaccess.rules and the `seat` 71-seat
        // adds for it. `TAG-=` would leave the sticky ones.
        assert!(rule.contains(
            "LABEL=\"arcen_usb_bridge_hid_1000_deadbeef00010203_apply\"\nTAG=\"arcen_forwarded\"\n"
        ));
        assert!(!rule.contains("TAG-="));
        assert!(!rule.contains("TAG+="));
        // The bridge tag alone: every X server's class ignores it, and no
        // desktop's own class re-admits it.
        assert!(rule.contains(
            "SUBSYSTEM==\"input\", ENV{ID_INPUT.tags}=\"arcen_bridge\", ENV{LIBINPUT_IGNORE_DEVICE}=\"1\""
        ));
        assert!(rule.contains(
            "SUBSYSTEM==\"input\", KERNEL==\"event*|js*\", OWNER:=\"1000\", GROUP:=\"root\", MODE:=\"0600\""
        ));
        assert!(
            rule.contains(
                "SUBSYSTEM==\"hidraw\", OWNER:=\"1000\", GROUP:=\"root\", MODE:=\"0600\""
            )
        );
        // The device's own usbfs node too: no other local user opens it and
        // claims an interface, whatever mode a rule gave the vendor's ID.
        assert!(rule.contains(
            "SUBSYSTEM==\"usb\", ENV{DEVTYPE}==\"usb_device\", OWNER:=\"1000\", GROUP:=\"root\", MODE:=\"0600\""
        ));
        assert!(!rule.contains("ID_SEAT"));
        assert!(!rule.contains("arcen_bridge_"));

        let input = "E:ID_INPUT=1\nE:ID_INPUT_JOYSTICK=1\nE:ID_INPUT.tags=arcen_bridge\nE:LIBINPUT_IGNORE_DEVICE=1\nG:arcen_forwarded\nQ:arcen_forwarded\n";
        assert!(verify_seat(input, &seat));
        // systemd before 247 writes no current tags.
        assert!(verify_seat(
            &input.replace("Q:arcen_forwarded\n", ""),
            &seat
        ));
        // Without the rule's tag the rule did not apply.
        assert!(!verify_seat(
            &input.replace("G:arcen_forwarded\nQ:arcen_forwarded\n", ""),
            &seat
        ));
        // What systemd 252 wrote under the old `TAG-=` rule: the sticky
        // `uaccess` and `seat` stayed, and 73-seat-late gave an ACL.
        assert!(!verify_seat(&format!("{input}G:uaccess\nG:seat\n"), &seat));
        assert!(verify_seat(&format!("{input}E:ID_SEAT=seat0\n"), &seat));
        assert!(!verify_seat(&format!("{input}G:uaccess\n"), &seat));
        assert!(!verify_seat(&format!("{input}G:seat\n"), &seat));
        assert!(!verify_seat(&format!("{input}E:ID_SEAT=seat1\n"), &seat));
        assert!(!verify_seat(
            &input.replace("E:LIBINPUT_IGNORE_DEVICE=1\n", ""),
            &seat
        ));
        assert!(!verify_seat(
            &input.replace("arcen_bridge", "arcen_bridge,arcen_bridge_58"),
            &seat
        ));
        // A hidraw node has no input properties, and must not have any.
        let hidraw = "E:DEVNAME=/dev/hidraw3\nG:arcen_forwarded\n";
        assert!(verify_seat(hidraw, &seat));
        assert!(!verify_seat(&format!("{hidraw}G:uaccess\n"), &seat));
        assert!(!verify_seat("E:DEVNAME=/dev/hidraw3\n", &seat));
        assert!(!verify_seat(input, &x11()));

        assert_eq!(forwarded_node_role(input), Ok(()));
        for key in [
            "ID_INPUT_KEYBOARD",
            "ID_INPUT_MOUSE",
            "ID_INPUT_TABLET",
            "ID_INPUT_TOUCHPAD",
        ] {
            assert_eq!(
                forwarded_node_role(&format!("{input}E:{key}=1\n")),
                Err(key),
                "{key}"
            );
        }
        // `ID_INPUT_KEY` (any key, a pad's buttons) is not a keyboard; the
        // console keyboard handler check covers real keys.
        assert_eq!(
            forwarded_node_role(&format!("{input}E:ID_INPUT_KEY=1\n")),
            Ok(())
        );
    }

    #[test]
    fn a_forwarded_device_needs_every_x_server_to_ignore_the_bridge_tag() {
        assert_eq!(
            x11_forwarded_isolation_in_force(false, &[]),
            Err(X11IsolationGap::IgnoreNotInstalled)
        );
        assert_eq!(x11_forwarded_isolation_in_force(true, &[]), Ok(()));
        // The joined console's server, started after the ignore class.
        let mut joined = server(10, Some(0));
        joined.loaded_bridge_ignore = true;
        let mut desktop = server(11, Some(58));
        desktop.ignores_foreign_input = true;
        desktop.admits_bridge = Some(58);
        assert_eq!(
            x11_forwarded_isolation_in_force(true, &[joined.clone(), desktop.clone()]),
            Ok(())
        );
        // A server started before the class was installed could open it.
        let early = server(12, Some(1024));
        assert_eq!(
            x11_forwarded_isolation_in_force(true, &[joined, early]),
            Err(X11IsolationGap::ForeignServer { pid: 12 })
        );
        // A desktop that admits Arcen devices by name without the bridge
        // classes could too.
        let mut old = server(13, Some(59));
        old.ignores_foreign_input = true;
        old.loaded_bridge_ignore = true;
        assert_eq!(
            x11_forwarded_isolation_in_force(true, &[desktop, old]),
            Err(X11IsolationGap::ForeignServer { pid: 13 })
        );
    }

    #[test]
    fn a_forwarded_device_is_refused_the_moment_it_grows_a_keyboard() {
        let seat = BridgeSeat::forwarded(1000, [1; 8]).unwrap();
        let generic = |name: &str| ForwardedHidFunction {
            name: name.to_owned(),
            driver: Some(FORWARDED_HID_DRIVER.to_owned()),
        };
        let pad_db = "E:ID_INPUT=1\nE:ID_INPUT_JOYSTICK=1\nE:ID_INPUT.tags=arcen_bridge\nE:LIBINPUT_IGNORE_DEVICE=1\nG:arcen_forwarded\n";
        // A game pad's event node has buttons above BTN_MISC only.
        let buttons = "7fdb000000000000 0 0 0 0";
        let node = |name: &str, database: Option<&str>, keys: Option<&str>| ForwardedNodeFacts {
            name: name.to_owned(),
            kind: match name.trim_end_matches(|c: char| c.is_ascii_digit()) {
                "hidraw" => ForwardedNodeKind::Hidraw,
                "event" => ForwardedNodeKind::Event,
                "js" => ForwardedNodeKind::Joystick,
                _ => ForwardedNodeKind::UsbDevice,
            },
            udev_database: database.map(str::to_owned),
            key_bitmap: keys.map(str::to_owned),
            owned: Some(true),
            access_acl: None,
        };
        let usb_db = "E:DEVNAME=/dev/bus/usb/003/002\nE:DEVTYPE=usb_device\nG:arcen_forwarded\n";
        let pad = [
            node("bus/usb/003/002", Some(usb_db), None),
            node(
                "hidraw3",
                Some("E:DEVNAME=/dev/hidraw3\nG:arcen_forwarded\n"),
                None,
            ),
            node("event7", Some(pad_db), Some(buttons)),
            node("js0", Some(pad_db), None),
        ];
        let functions = [generic("0003:054C:0CE6.0004")];
        assert_eq!(
            prove_forwarded(&functions, &pad, &seat, 64),
            ForwardedProof::Proved
        );
        // A vendor panel: hidraw alone.
        assert_eq!(
            prove_forwarded(&functions, &pad[..2], &seat, 64),
            ForwardedProof::Proved
        );
        // Its USB node not there yet: the proof waits for it.
        assert!(matches!(
            prove_forwarded(&functions, &pad[1..], &seat, 64),
            ForwardedProof::Pending(_)
        ));
        // A USB node another rule left open (`MODE:="0666"` for the vendor)
        // never proves; one that still carries `uaccess`, or an ACL that
        // names another user, is refused.
        let mut open = pad.to_vec();
        open[0].owned = Some(false);
        assert!(matches!(
            prove_forwarded(&functions, &open, &seat, 64),
            ForwardedProof::Pending(_)
        ));
        let mut tagged = pad.to_vec();
        tagged[0].udev_database = Some(format!("{usb_db}G:uaccess\n"));
        assert!(matches!(
            prove_forwarded(&functions, &tagged, &seat, 64),
            ForwardedProof::Refused(_)
        ));
        // Still settling.
        assert!(matches!(
            prove_forwarded(&functions, &[], &seat, 64),
            ForwardedProof::Pending(_)
        ));
        let mut unbound = functions.clone();
        unbound[0].driver = None;
        assert!(matches!(
            prove_forwarded(&unbound, &pad, &seat, 64),
            ForwardedProof::Pending(_)
        ));
        let mut unowned = pad.clone();
        unowned[0].owned = None;
        assert!(matches!(
            prove_forwarded(&functions, &unowned, &seat, 64),
            ForwardedProof::Pending(_)
        ));
        // The node set grows a keyboard: refused at once, whatever settles.
        let mut grown = pad.to_vec();
        grown.push(node(
            "event8",
            Some("E:ID_INPUT=1\nE:ID_INPUT_KEYBOARD=1\nE:ID_INPUT.tags=arcen_bridge\nE:LIBINPUT_IGNORE_DEVICE=1\nG:arcen_forwarded\n"),
            Some("ffffffff"),
        ));
        grown.push(node("event9", None, Some("ffffffff")));
        assert!(matches!(
            prove_forwarded(&functions, &grown, &seat, 64),
            ForwardedProof::Refused(_)
        ));
        // Keys on an event node udev has not processed yet: refused too.
        let mut keys = pad.to_vec();
        keys.push(node("event9", None, Some("10")));
        assert!(matches!(
            prove_forwarded(&functions, &keys, &seat, 64),
            ForwardedProof::Refused(_)
        ));
        // A vendor driver that can synthesize a keyboard: refused at once.
        let mut dj = functions.to_vec();
        dj.push(ForwardedHidFunction {
            name: "0003:046D:C52B.0005".to_owned(),
            driver: Some("logitech-djreceiver".to_owned()),
        });
        let ForwardedProof::Refused(reason) = prove_forwarded(&dj, &pad, &seat, 64) else {
            panic!("refused");
        };
        assert!(reason.contains("logitech-djreceiver"), "{reason}");
        // A node off the bridge rule.
        let mut off = pad.to_vec();
        off[2].udev_database = Some(pad_db.replace("E:LIBINPUT_IGNORE_DEVICE=1\n", ""));
        assert!(matches!(
            prove_forwarded(&functions, &off, &seat, 64),
            ForwardedProof::Refused(_)
        ));
        // A node whose ACL names the console user (logind's `uaccess`):
        // refused at once, whatever the mode says.
        let acl = |entries: &[(u16, u16, u32)]| {
            let mut bytes = 2_u32.to_le_bytes().to_vec();
            for (tag, perm, id) in entries {
                bytes.extend_from_slice(&tag.to_le_bytes());
                bytes.extend_from_slice(&perm.to_le_bytes());
                bytes.extend_from_slice(&id.to_le_bytes());
            }
            bytes
        };
        let owner_only = acl(&[
            (0x01, 6, u32::MAX),
            (0x04, 0, u32::MAX),
            (0x20, 0, u32::MAX),
        ]);
        let console_user = acl(&[
            (0x01, 6, u32::MAX),
            (0x02, 6, 1001),
            (0x04, 0, u32::MAX),
            (0x10, 6, u32::MAX),
            (0x20, 0, u32::MAX),
        ]);
        assert!(!access_acl_names_anyone(&owner_only));
        assert!(access_acl_names_anyone(&console_user));
        assert!(access_acl_names_anyone(&acl(&[(0x08, 4, 10)])));
        assert!(access_acl_names_anyone(&[2, 0, 0]), "malformed counts");
        assert!(access_acl_names_anyone(&owner_only[1..]), "bad version");
        let mut with_acl = pad.to_vec();
        with_acl[3].access_acl = Some(owner_only);
        assert_eq!(
            prove_forwarded(&functions, &with_acl, &seat, 64),
            ForwardedProof::Proved
        );
        with_acl[3].access_acl = Some(console_user.clone());
        let ForwardedProof::Refused(reason) = prove_forwarded(&functions, &with_acl, &seat, 64)
        else {
            panic!("refused");
        };
        assert!(reason.contains("access control list"), "{reason}");
        let mut usb_acl = pad.to_vec();
        usb_acl[0].access_acl = Some(console_user);
        let ForwardedProof::Refused(reason) = prove_forwarded(&functions, &usb_acl, &seat, 64)
        else {
            panic!("refused");
        };
        assert!(reason.contains("bus/usb/003/002"), "{reason}");
    }
}
