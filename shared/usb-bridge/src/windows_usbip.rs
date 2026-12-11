// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows Pier's device-forwarding route (ADR 0030 decision 5, design
//! §10), the portable part: whether a usbip-win2 install is one Arcen
//! qualified, the exact `usbip.exe` command lines, what `usbip port` says,
//! who may connect to the loopback endpoint, and the proof that Windows
//! made only allowed devices of a forwarded one.
//!
//! The Pier adapter reads the facts (files, services, sockets, the device
//! tree through the configuration manager) and spawns `usbip.exe`; every decision is
//! here, sans I/O, so it is the same on any build host and tested anywhere.
//!
//! usbip-win2 is a USB/IP client: its kernel driver dials the Pier's
//! loopback endpoint and imports one device by busid. The route never uses
//! a persistent attach, attaches only while the session owns the console,
//! and stops the driver's own reconnect attempts (`attach -x`) on every way
//! out, because the driver otherwise redials the same port for about two
//! hours and imports from whatever listens there by then.

use std::fmt::{Display, Formatter};

use crate::{InterfaceReportDescriptor, UsbipBusId, parse_report_descriptor};

/// The host the endpoint listens on and the client dials.
pub const LOOPBACK_HOST: &str = "127.0.0.1";

/// The process id Windows gives the System process: the connection to the
/// endpoint is made by usbip-win2's kernel driver, so it belongs to it.
pub const SYSTEM_PROCESS_ID: u32 = 4;

/// The oldest usbip-win2 release Arcen qualified: its op phase, URB phase
/// and detach behaviour were proved against the shared server.
pub const QUALIFIED_USBIP_WIN2: UsbipWin2Version = UsbipWin2Version([0, 9, 8, 1]);

/// A four-part usbip-win2 version (`0.9.8.1`), as its file version reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct UsbipWin2Version(pub [u16; 4]);

impl UsbipWin2Version {
    /// Parses `a.b.c.d` (missing parts are 0; surrounding text such as a
    /// leading `v.` is ignored).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let digits = text
            .trim()
            .trim_start_matches(|character: char| !character.is_ascii_digit());
        let mut parts = [0_u16; 4];
        let mut count = 0;
        for part in digits.split('.') {
            let part = part.trim();
            if part.is_empty() || count == parts.len() {
                return None;
            }
            parts[count] = part.parse().ok()?;
            count += 1;
        }
        (count > 0).then_some(Self(parts))
    }
}

impl Display for UsbipWin2Version {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let [a, b, c, d] = self.0;
        write!(formatter, "{a}.{b}.{c}.{d}")
    }
}

/// What the Pier found of usbip-win2 on this host.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsbipWin2Facts {
    /// `usbip.exe` exists where the install puts it.
    pub client_present: bool,
    /// Its file version, when readable.
    pub client_version: Option<String>,
    /// Its Authenticode signature verified.
    pub client_signed: bool,
    /// The UDE controller's service (`usbip2_ude`) is installed.
    pub controller_installed: bool,
}

/// Why this Pier forwards no device through usbip-win2. The text is what
/// the Deck shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbipWin2Unavailable {
    /// Nothing of usbip-win2 is installed.
    NotInstalled,
    /// The driver is installed but its `usbip.exe` is not.
    ClientMissing,
    /// `usbip.exe` is there but its driver is not.
    ControllerMissing,
    /// `usbip.exe` does not carry a valid signature.
    Unsigned,
    /// The version could not be read.
    VersionUnreadable,
    /// An older release than [`QUALIFIED_USBIP_WIN2`].
    Unqualified(UsbipWin2Version),
}

impl Display for UsbipWin2Unavailable {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => formatter.write_str(
                "usbip-win2 is not installed on this Windows host; reinstall the Arcen Pier \
                 with its USB device forwarding component",
            ),
            Self::ClientMissing => {
                formatter.write_str("usbip-win2's driver is installed but usbip.exe is missing")
            }
            Self::ControllerMissing => {
                formatter.write_str("usbip.exe is present but usbip-win2's driver is not installed")
            }
            Self::Unsigned => formatter.write_str("usbip.exe does not carry a valid signature"),
            Self::VersionUnreadable => formatter.write_str("usbip-win2's version is unreadable"),
            Self::Unqualified(found) => write!(
                formatter,
                "usbip-win2 {found} is older than {QUALIFIED_USBIP_WIN2}, the oldest release \
                 Arcen qualified"
            ),
        }
    }
}

impl std::error::Error for UsbipWin2Unavailable {}

impl UsbipWin2Facts {
    /// Whether the route may be offered.
    ///
    /// # Errors
    ///
    /// The reason it may not.
    pub fn qualify(&self) -> Result<UsbipWin2Version, UsbipWin2Unavailable> {
        match (self.client_present, self.controller_installed) {
            (false, false) => return Err(UsbipWin2Unavailable::NotInstalled),
            (false, true) => return Err(UsbipWin2Unavailable::ClientMissing),
            (true, false) => return Err(UsbipWin2Unavailable::ControllerMissing),
            (true, true) => {}
        }
        if !self.client_signed {
            return Err(UsbipWin2Unavailable::Unsigned);
        }
        let version = self
            .client_version
            .as_deref()
            .and_then(UsbipWin2Version::parse)
            .ok_or(UsbipWin2Unavailable::VersionUnreadable)?;
        if version < QUALIFIED_USBIP_WIN2 {
            return Err(UsbipWin2Unavailable::Unqualified(version));
        }
        Ok(version)
    }
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

/// `usbip.exe` arguments that import `busid` from the endpoint on
/// `tcp_port`, once (no persistent attach), printing only the port number.
#[must_use]
pub fn attach_args(tcp_port: u16, busid: &UsbipBusId) -> Vec<String> {
    let port = tcp_port.to_string();
    args(&[
        "--tcp-port",
        &port,
        "attach",
        "-r",
        LOOPBACK_HOST,
        "-b",
        busid.as_str(),
        "--once",
        "--terse",
    ])
}

/// `usbip.exe` arguments that stop the driver's reconnect attempts to the
/// endpoint on `tcp_port` for `busid`.
#[must_use]
pub fn stop_reattach_args(tcp_port: u16, busid: &UsbipBusId) -> Vec<String> {
    let port = tcp_port.to_string();
    args(&[
        "--tcp-port",
        &port,
        "attach",
        "-r",
        LOOPBACK_HOST,
        "-b",
        busid.as_str(),
        "-x",
    ])
}

/// `usbip.exe` arguments that detach the device on hub `port`.
#[must_use]
pub fn detach_args(port: u16) -> Vec<String> {
    let port = port.to_string();
    args(&["detach", "-p", &port])
}

/// `usbip.exe` arguments that list the imported devices.
#[must_use]
pub fn port_list_args() -> Vec<String> {
    args(&["port"])
}

/// The hub port `attach --terse` printed.
#[must_use]
pub fn parse_attached_port(stdout: &str) -> Option<u16> {
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .and_then(|line| line.parse::<u16>().ok())
        .filter(|port| *port > 0)
}

/// One device `usbip port` lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedPort {
    /// The hub port (`detach -p`).
    pub port: u16,
    /// The server's host.
    pub host: String,
    /// The server's TCP port.
    pub tcp_port: u16,
    /// The busid imported.
    pub busid: String,
}

/// The most lines of `usbip port` read; the list is bounded by the
/// controller's ports.
const MAX_PORT_LIST_LINES: usize = 4_096;

/// Parses `usbip port`: a `Port NN:` line opens each device, and its
/// `-> usbip://HOST:TCPPORT/BUSID` line names the server.
#[must_use]
pub fn parse_imported_ports(stdout: &str) -> Vec<ImportedPort> {
    let mut ports = Vec::new();
    let mut current: Option<u16> = None;
    for line in stdout.lines().take(MAX_PORT_LIST_LINES) {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Port ") {
            current = rest
                .split(':')
                .next()
                .and_then(|number| number.trim().parse().ok());
            continue;
        }
        let (Some(port), Some(url)) = (current, line.strip_prefix("-> usbip://")) else {
            continue;
        };
        let Some((address, busid)) = url.split_once('/') else {
            continue;
        };
        let Some((host, tcp_port)) = address.rsplit_once(':') else {
            continue;
        };
        if let Ok(tcp_port) = tcp_port.parse() {
            ports.push(ImportedPort {
                port,
                host: host.to_owned(),
                tcp_port,
                busid: busid.trim().to_owned(),
            });
            current = None;
        }
    }
    ports
}

/// The hub port of the device imported from the endpoint on `tcp_port`
/// as `busid`, if `usbip port` still lists it.
#[must_use]
pub fn port_of(ports: &[ImportedPort], tcp_port: u16, busid: &UsbipBusId) -> Option<u16> {
    ports
        .iter()
        .find(|imported| {
            imported.host == LOOPBACK_HOST
                && imported.tcp_port == tcp_port
                && imported.busid == busid.as_str()
        })
        .map(|imported| imported.port)
}

/// What one `usbip port` run says about a lease's device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportListing {
    /// Listed, on this hub port.
    Present(u16),
    /// The list was read and does not name it.
    Absent,
    /// The list could not be read: the device may still be imported.
    Unknown,
}

impl ImportListing {
    /// The reading of `listed`, the output of `usbip port` (`None`: it
    /// could not be had), for the device imported from the endpoint on
    /// `tcp_port` as `busid`. A list that could not be read is never an
    /// absence.
    #[must_use]
    pub fn read(listed: Option<&str>, tcp_port: u16, busid: &UsbipBusId) -> Self {
        listed.map_or(Self::Unknown, |stdout| {
            port_of(&parse_imported_ports(stdout), tcp_port, busid)
                .map_or(Self::Absent, Self::Present)
        })
    }
}

/// Whether a release may retire its lease (forget it, drop its journal
/// entry): only once the driver's reconnects were stopped (`stopped`) and
/// `usbip port` was read and no longer lists the device. Otherwise the
/// reason the lease is kept and the release retried.
///
/// # Errors
///
/// The device is listed, the list could not be read, or the reconnects
/// could not be stopped.
pub fn release_verdict<E: Display>(
    stopped: Result<(), E>,
    listing: ImportListing,
) -> Result<(), String> {
    match (stopped, listing) {
        (_, ImportListing::Present(port)) => Err(format!(
            "usbip port still lists hub port {port} after the detach"
        )),
        (_, ImportListing::Unknown) => Err(
            "usbip port could not be read after the detach, so the device is not known to be gone"
                .to_owned(),
        ),
        (Err(error), ImportListing::Absent) => {
            Err(format!("stopping the reconnects failed: {error}"))
        }
        (Ok(()), ImportListing::Absent) => Ok(()),
    }
}

/// Devices imported from a loopback endpoint: only Arcen's route serves
/// one, so a Pier that starts, or whose session agent ended, detaches each.
pub fn loopback_imports(ports: &[ImportedPort]) -> impl Iterator<Item = &ImportedPort> {
    ports
        .iter()
        .filter(|imported| imported.host == LOOPBACK_HOST)
}

/// Why a connection to the endpoint was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRefusal {
    /// It did not come from the loopback address.
    NotLoopback,
    /// Its socket belongs to another process than the System process
    /// (`None`: the owner could not be read).
    NotSystem(Option<u32>),
}

impl Display for PeerRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotLoopback => formatter.write_str("a connection from another address"),
            Self::NotSystem(Some(pid)) => write!(
                formatter,
                "a connection from process {pid}, not usbip-win2's driver"
            ),
            Self::NotSystem(None) => {
                formatter.write_str("a connection whose owner could not be read")
            }
        }
    }
}

/// Whether the endpoint serves a connection from `loopback`, whose socket
/// belongs to `owner_pid`. Only usbip-win2's kernel driver, owned by the
/// System process, may import.
///
/// # Errors
///
/// The refusal.
pub const fn admit_peer(loopback: bool, owner_pid: Option<u32>) -> Result<(), PeerRefusal> {
    if !loopback {
        return Err(PeerRefusal::NotLoopback);
    }
    match owner_pid {
        Some(SYSTEM_PROCESS_ID) => Ok(()),
        other => Err(PeerRefusal::NotSystem(other)),
    }
}

/// One device node Windows made under the forwarded device, as the
/// configuration manager reports it. The adapter lists the device at the imported hub
/// port first, then every node below it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PnpNode {
    /// `USB\VID_…`, `USB\VID_…&MI_nn\…` or `HID\…`.
    pub instance_id: String,
    /// The setup class name (`HIDClass`, `USB`, `Keyboard`, `Mouse`…).
    pub class: Option<String>,
    /// The function driver's service.
    pub service: Option<String>,
    /// The INF the driver came from (`input.inf`, `oem12.inf`…).
    pub inf: Option<String>,
    pub hardware_ids: Vec<String>,
    pub upper_filters: Vec<String>,
    pub lower_filters: Vec<String>,
    /// The node's driver started.
    pub started: bool,
    /// Its configuration-manager problem code, when it has one.
    pub problem: Option<u32>,
}

/// What the device nodes prove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeVerdict {
    /// Not yet: Windows is still enumerating (why).
    Pending(String),
    /// Only allowed nodes, every one started on Windows' own HID drivers.
    Proved,
    /// Something Windows made of it is not allowed (why).
    Refused(String),
}

/// Inbox INFs whose drivers the route allows: `input.inf` (the USB HID
/// driver and HID collections) and `usb.inf` (the composite parent).
const ALLOWED_INFS: [&str; 2] = ["input.inf", "usb.inf"];
/// Services allowed on the device's USB nodes.
const USB_SERVICES: [&str; 2] = ["HidUsb", "usbccgp"];
/// Generic Desktop usages a HID collection may have here: Joystick,
/// Gamepad and Multi-axis Controller.
const ALLOWED_GENERIC_DESKTOP: [u16; 3] = [0x04, 0x05, 0x08];
const GENERIC_DESKTOP_PAGE: u16 = 0x01;
const SIMULATION_PAGE: u16 = 0x02;
const GAME_PAGE: u16 = 0x05;
const CONSUMER_PAGE: u16 = 0x0C;
const VENDOR_PAGE_MIN: u16 = 0xFF00;

/// Whether this route presents a top-level HID collection of `page` and
/// `usage` to Windows: a joystick, game pad or multi-axis controller, any
/// Simulation or Game Controls collection, or a vendor collection. Windows
/// turns the rest into its own input (a Consumer collection into media and
/// application keys, a pointer or digitizer into the cursor), so the route
/// neither attaches a device that declares one ([`check_before_attach`]) nor
/// keeps one Windows made ([`prove_nodes`]).
#[must_use]
pub fn presents_collection(page: u16, usage: u16) -> bool {
    match page {
        GENERIC_DESKTOP_PAGE => ALLOWED_GENERIC_DESKTOP.contains(&usage),
        SIMULATION_PAGE | GAME_PAGE => true,
        page => page >= VENDOR_PAGE_MIN,
    }
}

/// Why the route does not attach a device the classifier admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsRouteRefusal {
    /// A report descriptor does not parse.
    Unreadable { interface: u8 },
    /// A top-level collection Windows would turn into its own input.
    Collection {
        interface: u8,
        usage_page: u16,
        usage: u16,
    },
}

impl Display for WindowsRouteRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable { interface } => write!(
                formatter,
                "interface {interface}: its HID report descriptor does not parse"
            ),
            Self::Collection {
                interface,
                usage_page: CONSUMER_PAGE,
                usage,
            } => write!(
                formatter,
                "interface {interface}: a consumer control (000C:{usage:04X}) would press media \
                 and application keys on a Windows host; this host does not forward one"
            ),
            Self::Collection {
                interface,
                usage_page,
                usage,
            } => write!(
                formatter,
                "interface {interface}: Windows would make its own input of collection \
                 {usage_page:04X}:{usage:04X}; this host forwards only game controllers, \
                 multi-axis controllers and vendor collections"
            ),
        }
    }
}

impl std::error::Error for WindowsRouteRefusal {}

/// Whether the Windows route may attach a device with these report
/// descriptors: every top-level collection, the ones Windows makes a device
/// node of, is one the route presents ([`presents_collection`]). The Pier
/// runs it after the shared admission and before it starts `usbip.exe`, so
/// a device the node proof would refuse never reaches Windows.
///
/// # Errors
///
/// The first collection the route does not present, or a descriptor that
/// does not parse.
pub fn check_before_attach(
    descriptors: &[InterfaceReportDescriptor],
) -> Result<(), WindowsRouteRefusal> {
    for claim in descriptors {
        let summary = parse_report_descriptor(&claim.descriptor).map_err(|_| {
            WindowsRouteRefusal::Unreadable {
                interface: claim.interface,
            }
        })?;
        if let Some(collection) = summary.collections.iter().find(|collection| {
            !collection.nested && !presents_collection(collection.usage_page, collection.usage)
        }) {
            return Err(WindowsRouteRefusal::Collection {
                interface: claim.interface,
                usage_page: collection.usage_page,
                usage: collection.usage,
            });
        }
    }
    Ok(())
}

fn same(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

/// The usage page and usage of a HID collection's `HID_DEVICE_UP:pppp_U:uuuu`
/// hardware id.
fn collection_usage(hardware_ids: &[String]) -> Option<(u16, u16)> {
    hardware_ids.iter().find_map(|id| {
        let rest = id
            .get(..14)
            .filter(|head| same(head, "HID_DEVICE_UP:"))
            .and(id.get(14..))?;
        let (page, usage) = rest.split_once('_')?;
        let usage = usage
            .get(..2)
            .filter(|head| same(head, "U:"))
            .and(usage.get(2..))?;
        Some((
            u16::from_str_radix(page, 16).ok()?,
            u16::from_str_radix(usage, 16).ok()?,
        ))
    })
}

fn refused_node(node: &PnpNode) -> Option<String> {
    let id = &node.instance_id;
    if let Some(class) = node.class.as_deref() {
        if same(class, "Keyboard") || same(class, "Mouse") {
            return Some(format!("Windows made a {class} device of it ({id})"));
        }
    }
    if let Some(filter) = node.upper_filters.iter().chain(&node.lower_filters).next() {
        return Some(format!("a filter driver ({filter}) is on {id}"));
    }
    if let Some(inf) = node.inf.as_deref() {
        if !ALLOWED_INFS.iter().any(|allowed| same(allowed, inf)) {
            return Some(format!(
                "a driver other than Windows' own HID drivers bound it ({inf}, service {}, on {id})",
                node.service.as_deref().unwrap_or("none")
            ));
        }
    }
    let is_hid = id.get(..4).is_some_and(|head| same(head, "HID\\"));
    if is_hid {
        if let Some(service) = node
            .service
            .as_deref()
            .filter(|service| !service.is_empty())
        {
            return Some(format!(
                "a driver ({service}) bound a HID collection ({id}); only Windows' generic \
                 collection drivers are allowed"
            ));
        }
        return match collection_usage(&node.hardware_ids) {
            Some((page, usage)) if presents_collection(page, usage) => None,
            Some((page, usage)) => Some(format!(
                "Windows made a HID collection of usage {page:04X}:{usage:04X} of it ({id}); \
                 only game controllers, multi-axis controllers and vendor collections are \
                 forwarded"
            )),
            None => Some(format!("a HID collection without a usage ({id})")),
        };
    }
    if let Some(service) = node
        .service
        .as_deref()
        .filter(|service| !service.is_empty())
    {
        if !USB_SERVICES.iter().any(|allowed| same(allowed, service)) {
            return Some(format!(
                "a driver other than Windows' own HID drivers bound it (service {service}, on {id})"
            ));
        }
    }
    None
}

/// The refusal half of [`prove_nodes`], with no expectation of what the
/// device should be: why one of `nodes` must not stay (a keyboard or mouse
/// node, a pointer, digitizer, consumer or other collection the route does
/// not present, a filter, or any driver that is not Windows' own HID
/// drivers), or `None`. The service runs it on every forwarded device it
/// attached, whatever the session agent says.
#[must_use]
pub fn refuse_nodes(nodes: &[PnpNode]) -> Option<String> {
    if nodes.len() > MAX_PNP_NODES {
        return Some(format!(
            "Windows made more than {MAX_PNP_NODES} device nodes of it; a HID device \
             forwarded here has a handful"
        ));
    }
    nodes.iter().find_map(refused_node)
}

/// Most device nodes a forwarded device may have. The adapter reads at
/// most one more, so [`refuse_nodes`] sees the excess and refuses it
/// rather than judging a truncated list.
pub const MAX_PNP_NODES: usize = 64;

/// Why a device whose nodes could not be read is refused: what cannot be
/// read cannot be proved, and the route fails closed.
#[must_use]
pub fn unreadable_nodes(error: &str) -> String {
    format!("the device nodes Windows made of it could not be read ({error})")
}

/// SIDs a usbip-win2 controller may grant access to: SYSTEM and the
/// Administrators group, as SDDL aliases or string SIDs.
const CONTROLLER_TRUSTEES: [&str; 4] = ["SY", "BA", "S-1-5-18", "S-1-5-32-544"];

/// Whether `sddl`, a security descriptor's DACL in SDDL as Windows reports
/// it for the live controller device, grants access only to SYSTEM and the
/// Administrators group: a DACL is present (no `NO_ACCESS_CONTROL`), and
/// every allow ACE names one of them. Deny ACEs are ignored.
#[must_use]
pub fn dacl_admin_only(sddl: &str) -> bool {
    let Some(start) = sddl.find("D:") else {
        return false;
    };
    let rest = &sddl[start + 2..];
    // The DACL ends where an SACL section (`S:`) starts outside an ACE.
    let mut depth = 0_usize;
    let mut end = rest.len();
    for (index, character) in rest.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            'S' if depth == 0 && rest[index..].starts_with("S:") => {
                end = index;
                break;
            }
            _ => {}
        }
    }
    let dacl = &rest[..end];
    let flags_end = dacl.find('(').unwrap_or(dacl.len());
    if dacl[..flags_end].contains("NO_ACCESS_CONTROL") {
        return false;
    }
    let mut aces = dacl[flags_end..].split(')');
    aces.all(|ace| {
        let ace = ace.trim_start_matches('(');
        if ace.trim().is_empty() {
            return true;
        }
        let fields: Vec<&str> = ace.split(';').collect();
        let Some(kind) = fields.first() else {
            return false;
        };
        match *kind {
            "D" | "OD" | "XD" => true,
            _ => fields
                .get(5)
                .is_some_and(|sid| CONTROLLER_TRUSTEES.iter().any(|ok| same(ok, sid))),
        }
    })
}

/// Whether the nodes Windows made under a forwarded device are only the
/// allowed ones, all started: its USB node on `HidUsb` (or a composite's
/// `usbccgp` with `HidUsb` interfaces), and at least
/// `expected_collections` HID collections, each one the route presents
/// ([`presents_collection`]) with no driver of its own.
/// A keyboard or mouse node, another usage, a filter, or any driver that is
/// not Windows' own refuses at once; anything not there yet is pending.
#[must_use]
pub fn prove_nodes(nodes: &[PnpNode], expected_collections: usize) -> NodeVerdict {
    if let Some(reason) = refuse_nodes(nodes) {
        return NodeVerdict::Refused(reason);
    }
    let Some(device) = nodes.first() else {
        return NodeVerdict::Pending("Windows has not listed the device yet".to_owned());
    };
    if device.service.as_deref().is_none_or(str::is_empty) {
        return NodeVerdict::Pending(format!("no driver on {} yet", device.instance_id));
    }
    if let Some(node) = nodes
        .iter()
        .find(|node| !node.started || node.problem.is_some())
    {
        return NodeVerdict::Pending(match node.problem {
            Some(problem) => format!("{} has problem {problem}", node.instance_id),
            None => format!("{} has not started", node.instance_id),
        });
    }
    let collections = nodes
        .iter()
        .filter(|node| {
            node.instance_id
                .get(..4)
                .is_some_and(|head| same(head, "HID\\"))
        })
        .count();
    if collections < expected_collections.max(1) {
        return NodeVerdict::Pending(format!(
            "{collections} of {} HID collections listed",
            expected_collections.max(1)
        ));
    }
    NodeVerdict::Proved
}

/// How many HID collections Windows makes of these report descriptors:
/// one per top-level collection of each.
#[must_use]
pub fn expected_collections(descriptors: &[InterfaceReportDescriptor]) -> usize {
    descriptors
        .iter()
        .map(|claim| {
            parse_report_descriptor(&claim.descriptor).map_or(1, |summary| {
                summary
                    .collections
                    .iter()
                    .filter(|collection| !collection.nested)
                    .count()
            })
        })
        .sum()
}

#[cfg(test)]
#[path = "windows_usbip_tests.rs"]
mod tests;
