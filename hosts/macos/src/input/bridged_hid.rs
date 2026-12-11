// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The bridged tablet's HID devices, owned by the entitled injector child
//! (ADR 0022 §2, §9).
//!
//! `arcen-pier-macos hid-injector --bridged-usb` is the same child the Agent
//! Helper already starts for its virtual keyboard: the Pier's own executable,
//! the only signature carrying `com.apple.developer.hid.virtual.device`. In
//! this mode it creates one `IOHIDUserDevice` per HID interface the session
//! planned ([`arcen_usb_bridge::HidHostAdapter`]), hands every input report it
//! is given to its device, and passes the host's get/set report calls back
//! to the session, which turns them into USB control transfers on the bridged
//! device. It owns the devices and nothing else: the plan and the network
//! stay in the session. It checks the plan itself before publishing
//! ([`admit_plan`], #712 R5-08): it, not the session, holds the right to
//! publish a system-wide device, so every device must pass the publish
//! policy of its mode, with the primary usage its descriptor declares, and
//! only while this account holds the console (`watch_console` ends it
//! when the account leaves). A release-signed child also publishes only
//! with a grant the Pier service issued for a live attachment of its
//! account, proven over Mach before any device exists
//! ([`crate::hid_grant`], #777).
//!
//! After creating its devices, and before it sends `Ready` or reads a
//! report, it reads back what macOS named each one (the registry's
//! `PrimaryUsagePage`/`PrimaryUsage` and `DeviceUsagePairs`) and withdraws
//! them all when one is a mouse, a keyboard, or anything else outside its
//! mode's policy (shared [`arcen_usb_bridge::published_naming_verdict`],
//! #785): the descriptor rules decide what macOS will make of a device,
//! and this checks what it did. Every device's serial number carries this
//! child's random nonce ([`unique_serial`]), so it reads its own.
//!
//! When its input closes — the session ended, the agent exited or crashed —
//! it cancels every device and exits; the kernel removes a device with the
//! process that created it in any case.
//!
//! For a forwarded device (`--bridged-usb --forwarded`, ADR 0030 decision 6)
//! it also checks, after creating each device and before its first report,
//! which driver or service macOS bound to it, through the shared
//! [`arcen_usb_bridge::DriverGate`]: a device is kept only after inert reads
//! (no driver, or Apple's dummy game-controller service) with macOS's
//! matching quiet for [`arcen_usb_bridge::DRIVER_SETTLE`], since a driver may
//! defer its matching. Otherwise it cancels the devices and answers
//! `Refused`. It sends `Ready` only once every device is kept, the session
//! starts reading the device's input only after `Ready`, and every report
//! still passes the gate. While the devices exist it reads again every
//! [`DRIVER_RECHECK`]; a driver that binds later to any interface revokes
//! every device at once, and the child tells the session and exits.

use std::collections::HashMap;
use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use arcen_session::agent_relay::ConsoleHolder;
use arcen_usb_bridge::hid_device_ipc::HidDeviceFrame;
use arcen_usb_bridge::{
    BridgedHidDevice, DriverGate, DriverRead, DriverVerdict, ForwardRoute,
    HID_HOST_CONTROL_DEADLINE, HeldReport, HidPublishPolicy, MAX_INTERFACES, PublishedNaming,
    admit_publication, published_naming_verdict,
};

use crate::bridged_tablet::{CONSOLE_POLL, ConsoleWatch, REVOKE_NOTICE, notify_within};

/// How long a get/set report call waits for the session's answer.
pub const REPORT_CALL_TIMEOUT: Duration = HID_HOST_CONTROL_DEADLINE;
/// `RequestTimeout` advertised on every device, in microseconds.
pub const REQUEST_TIMEOUT_MICROS: u32 = 3_000_000;
/// The HID system attaches a new device asynchronously; a report sent the
/// instant it is activated can be dropped (measured for the keyboard).
const DEVICE_SETTLE: Duration = Duration::from_millis(300);

/// How long one read waits for macOS to finish matching drivers to a device.
pub const DRIVER_MATCH_WAIT: Duration = Duration::from_millis(200);
/// How often the drivers are read while the check is pending: well inside
/// [`DRIVER_SETTLE`].
pub const DRIVER_POLL: Duration = Duration::from_millis(250);
/// How often a forwarded device's drivers are read again while it exists.
pub const DRIVER_RECHECK: Duration = Duration::from_secs(1);
/// How long macOS has to name a published device before it is withdrawn.
pub const NAMING_DEADLINE: Duration = Duration::from_millis(1500);
/// How often the names are read while they are pending.
pub const NAMING_POLL: Duration = Duration::from_millis(50);

/// Whether the child checks the drivers bound to what it published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverCheck {
    /// A tablet's devices: published as before (ADR 0022).
    Off,
    /// A forwarded device's: kept only while no event driver holds them.
    BoundDrivers,
}

impl DriverCheck {
    /// What this child may publish: what the session planned under. A
    /// tablet's devices are pens and the tablet's own vendor interfaces
    /// (ADR 0022 §5); a forwarded device's, game controllers and vendor
    /// interfaces (ADR 0030 decision 6).
    #[must_use]
    pub const fn publish_policy(self) -> HidPublishPolicy {
        match self {
            Self::Off => crate::bridged_tablet::PUBLISH_POLICY,
            Self::BoundDrivers => ForwardRoute::MacosHidUserDevice.publish_policy(),
        }
    }
}

/// Whether this child may publish `plan` while `holder` holds the console
/// (#712 R5-08). The child, not the session, holds the right to publish a
/// system-wide device, and its plan arrives over a pipe, so it checks the
/// plan itself: every device passes the publish policy of its mode, with
/// the primary usage its descriptor declares
/// ([`arcen_usb_bridge::admit_publication`]), and only for the account
/// whose desktop is on the console (ADR 0022 §6), as the session checks.
///
/// # Errors
///
/// Why not, in words a Deck shows its user.
pub fn admit_plan(
    plan: &[BridgedHidDevice],
    check: DriverCheck,
    watch: ConsoleWatch,
    holder: ConsoleHolder,
) -> Result<(), String> {
    for device in plan {
        admit_publication(check.publish_policy(), device).map_err(|refusal| refusal.to_string())?;
    }
    watch.check(holder).map_err(str::to_owned)
}

/// Reads which drivers macOS bound to a published device; a fake in tests.
pub trait DriverRegistry {
    /// Every driver or service bound to the device published with
    /// `location_id`, and whether macOS had finished matching it. A device
    /// not in the registry yet reads as still matching, and as incomplete:
    /// so does a list that could not be read whole.
    fn read(&self, device: &BridgedHidDevice) -> DriverRead;
}

/// Reads what macOS named a device this child published; a fake in tests.
pub trait NamingRegistry {
    /// The primary usage and usage pairs of the device published as
    /// `device`, or `None` while it is not in the registry exactly once
    /// with both.
    fn naming(&self, device: &BridgedHidDevice) -> Option<PublishedNaming>;
}

/// Waits until macOS named every device in `plan`, then judges each under
/// `policy` (shared [`published_naming_verdict`], #785). A device not named
/// within [`NAMING_DEADLINE`] is refused too.
///
/// # Errors
///
/// The first refusal, naming the interface, in words a Deck shows its user.
pub fn settle_naming(
    plan: &[BridgedHidDevice],
    policy: HidPublishPolicy,
    registry: &impl NamingRegistry,
    mut now: impl FnMut() -> std::time::Instant,
    mut sleep: impl FnMut(Duration),
) -> Result<(), String> {
    let deadline = now() + NAMING_DEADLINE;
    for device in plan {
        let naming = loop {
            if let Some(naming) = registry.naming(device) {
                break naming;
            }
            if now() >= deadline {
                return Err(format!(
                    "interface {}: this host did not say what it made of the device, so it was \
                     withdrawn",
                    device.interface
                ));
            }
            sleep(NAMING_POLL);
        };
        published_naming_verdict(policy, &naming).map_err(|refusal| {
            format!(
                "interface {}: {refusal}; it was withdrawn",
                device.interface
            )
        })?;
    }
    Ok(())
}

/// Which published device a registry read is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Published<T> {
    /// None is in the registry (yet).
    None,
    /// Exactly one: this child's.
    One(T),
    /// More than one: the read cannot say whose drivers it sees.
    Many,
}

/// The device this child published, among `candidates` (each registry
/// `IOHIDUserDevice`'s `LocationID` and `SerialNumber`): both must match.
/// A location id alone is not unique (another attachment, the tablet's
/// child or another process may publish the same one), so the serial
/// number carries this child's nonce ([`unique_serial`]).
pub fn select_published<T>(
    candidates: impl IntoIterator<Item = (Option<i64>, Option<String>, T)>,
    location_id: u32,
    serial: &str,
) -> Published<T> {
    let mut found = Published::None;
    for (location, number, candidate) in candidates {
        if location == Some(i64::from(location_id)) && number.as_deref() == Some(serial) {
            found = match found {
                Published::None => Published::One(candidate),
                Published::One(_) | Published::Many => Published::Many,
            };
        }
    }
    found
}

/// A published device's serial number: the session's, with this child's
/// random nonce, so its registry entry is told apart from every other
/// device's.
#[must_use]
pub fn unique_serial(serial: &str, nonce: u64) -> String {
    format!("{serial}-{nonce:016x}")
}

/// The published devices' driver gates, one per device in plan order.
pub type Gates = Arc<Mutex<Vec<DriverGate>>>;

/// One read of every device through its gate at `now`: `Ok(true)` when
/// every device is kept, `Ok(false)` while one is pending.
///
/// # Errors
///
/// The first refusal, naming the interface, in words a Deck shows its user.
/// Every gate of the set is refused before the lock is released, so no
/// report reaches any sibling interface once this returns it.
pub fn observe_drivers(
    plan: &[BridgedHidDevice],
    registry: &impl DriverRegistry,
    gates: &Gates,
    now: std::time::Instant,
) -> Result<bool, String> {
    let mut gates = gates.lock().unwrap_or_else(PoisonError::into_inner);
    let mut kept = true;
    let mut refused = None;
    for (device, gate) in plan.iter().zip(gates.iter_mut()) {
        match gate.observe(&registry.read(device), now) {
            DriverVerdict::Keep => {}
            DriverVerdict::Pending => kept = false,
            DriverVerdict::Refused(refusal) => {
                refused = Some((device.interface, refusal.clone()));
                break;
            }
        }
    }
    if let Some((interface, refusal)) = refused {
        for gate in gates.iter_mut() {
            gate.revoke(refusal.clone());
        }
        return Err(format!("interface {interface}: {refusal}"));
    }
    Ok(kept)
}

/// Reads every [`DRIVER_POLL`] until every device is kept or one is
/// refused (the gate refuses past its deadline).
///
/// # Errors
///
/// As [`observe_drivers`].
pub fn settle_drivers(
    plan: &[BridgedHidDevice],
    registry: &impl DriverRegistry,
    gates: &Gates,
    mut now: impl FnMut() -> std::time::Instant,
    mut sleep: impl FnMut(Duration),
) -> Result<(), String> {
    while !observe_drivers(plan, registry, gates, now())? {
        sleep(DRIVER_POLL);
    }
    Ok(())
}

/// A host report call waiting for the session's answer.
type Waiters = Arc<Mutex<HashMap<u32, SyncSender<(bool, Vec<u8>)>>>>;

/// Where the child's frames to the session go; shared by the main loop and
/// the devices' report callbacks.
#[derive(Clone)]
pub struct Uplink {
    output: Arc<Mutex<Box<dyn Write + Send>>>,
    waiters: Waiters,
    next_token: Arc<AtomicU32>,
}

impl std::fmt::Debug for Uplink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Uplink").finish_non_exhaustive()
    }
}

/// One host report call, as a device callback sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportCall {
    Get {
        index: u8,
        kind: u8,
        report_id: u8,
        length: u16,
    },
    Set {
        index: u8,
        kind: u8,
        report_id: u8,
        data: Vec<u8>,
    },
}

impl Uplink {
    /// An uplink writing frames to `output`.
    #[must_use]
    pub fn new(output: Box<dyn Write + Send>) -> Self {
        Self {
            output: Arc::new(Mutex::new(output)),
            waiters: Arc::new(Mutex::new(HashMap::new())),
            next_token: Arc::new(AtomicU32::new(1)),
        }
    }

    /// Sends one frame.
    ///
    /// # Errors
    ///
    /// The write error when the session has gone.
    pub fn send(&self, frame: &HidDeviceFrame) -> std::io::Result<()> {
        let mut output = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        frame.write_to(&mut *output)
    }

    /// Asks the session to perform a host report call and waits for the
    /// answer: `Some(data)` on success, `None` when the device refused, the
    /// session failed it, or [`REPORT_CALL_TIMEOUT`] passed.
    #[must_use]
    pub fn call(&self, call: ReportCall) -> Option<Vec<u8>> {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        let (sender, answer) = sync_channel(1);
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(token, sender);
        let frame = match call {
            ReportCall::Get {
                index,
                kind,
                report_id,
                length,
            } => HidDeviceFrame::GetReport {
                token,
                index,
                kind,
                report_id,
                length,
            },
            ReportCall::Set {
                index,
                kind,
                report_id,
                data,
            } => HidDeviceFrame::SetReport {
                token,
                index,
                kind,
                report_id,
                data,
            },
        };
        let answer = if self.send(&frame).is_ok() {
            answer.recv_timeout(REPORT_CALL_TIMEOUT).ok()
        } else {
            None
        };
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&token);
        answer.and_then(|(ok, data)| ok.then_some(data))
    }

    /// Delivers the session's answer to a waiting call; a late or unknown
    /// token is dropped.
    pub fn answer(&self, token: u32, ok: bool, data: Vec<u8>) {
        if let Some(waiter) = self
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&token)
        {
            let _ = waiter.try_send((ok, data));
        }
    }
}

/// What owns the published devices; a fake in tests.
pub trait DeviceSet {
    /// Hands one input report to device `index`.
    ///
    /// # Errors
    ///
    /// Why the system refused it.
    fn report(&self, index: u8, report: &[u8]) -> Result<(), String>;
}

/// Reads the plan from `input`: `Create` frames, then `Activate`.
///
/// # Errors
///
/// Why the plan is out of contract.
pub fn read_plan(input: &mut impl std::io::Read) -> Result<Vec<BridgedHidDevice>, String> {
    let mut plan: Vec<BridgedHidDevice> = Vec::new();
    loop {
        match HidDeviceFrame::read_from(input).map_err(|error| error.to_string())? {
            Some(HidDeviceFrame::Create(device)) => {
                if usize::from(device.index) != plan.len() || plan.len() >= MAX_INTERFACES {
                    return Err("devices must be described once each, in order".to_owned());
                }
                plan.push(device);
            }
            Some(HidDeviceFrame::Activate) if !plan.is_empty() => return Ok(plan),
            Some(_) => return Err("unexpected frame before activation".to_owned()),
            None => return Err("the session closed before activation".to_owned()),
        }
    }
}

/// Serves `devices` until the session closes `input`: reports go to their
/// device, answers to their waiting call. Returns why it stopped.
///
/// # Errors
///
/// A frame out of contract or a report the system refused.
pub fn serve(
    input: &mut impl std::io::Read,
    devices: &impl DeviceSet,
    count: usize,
    uplink: &Uplink,
    gates: Option<&Gates>,
) -> Result<(), String> {
    loop {
        match HidDeviceFrame::read_from(input).map_err(|error| error.to_string())? {
            None => return Ok(()),
            Some(HidDeviceFrame::Report { index, report }) if usize::from(index) < count => {
                let Some(gates) = gates else {
                    devices.report(index, &report)?;
                    continue;
                };
                // A forwarded device's report passes its driver gate: held
                // while pending, never delivered once refused. The lock is
                // held through delivery, so a revocation of the set by
                // `observe_drivers` is final the moment it returns.
                let mut gates = gates.lock().unwrap_or_else(PoisonError::into_inner);
                let gate = &mut gates[usize::from(index)];
                match gate.report(index, report) {
                    HeldReport::Dropped => {
                        return Err("a driver took a forwarded device after its check".to_owned());
                    }
                    HeldReport::Held => {}
                    HeldReport::Deliver(report) => {
                        for (held_index, held) in gate.release() {
                            devices.report(held_index, &held)?;
                        }
                        devices.report(index, &report)?;
                    }
                }
            }
            Some(HidDeviceFrame::ReportReply { token, ok, data }) => uplink.answer(token, ok, data),
            Some(_) => return Err("unexpected frame from the session".to_owned()),
        }
    }
}

/// Runs the child in bridged mode on standard input and output.
#[must_use]
pub fn run_bridged_injector(check: DriverCheck) -> ExitCode {
    let uplink = Uplink::new(Box::new(std::io::stdout()));
    let mut input = std::io::stdin().lock();
    let read = crate::hid_grant::read_preamble(&mut input)
        .and_then(|grant| read_plan(&mut input).map(|plan| (grant, plan)));
    let (grant, mut plan) = match read {
        Ok(read) => read,
        Err(reason) => {
            eprintln!("hid-injector: {reason}");
            return ExitCode::FAILURE;
        }
    };
    let watch = ConsoleWatch::for_this_process();
    // The plan and the console first, then the service's grant: nothing is
    // created before all three pass (#712 R5-08, #777).
    let admitted = admit_plan(&plan, check, watch, crate::console::console_holder())
        .and_then(|()| crate::hid_grant::admit_this_child(grant));
    if let Err(reason) = admitted {
        eprintln!("hid-injector: {reason}");
        let _ = uplink.send(&HidDeviceFrame::Refused { reason });
        return ExitCode::FAILURE;
    }
    let mut nonce = [0_u8; 8];
    if getrandom::getrandom(&mut nonce).is_err() {
        let _ = uplink.send(&HidDeviceFrame::Refused {
            reason: "this host could not draw a random value to tell its devices apart".to_owned(),
        });
        return ExitCode::FAILURE;
    }
    let nonce = u64::from_le_bytes(nonce);
    for device in &mut plan {
        device.serial = unique_serial(&device.serial, nonce);
    }
    let devices = match native::Devices::create(&plan, &uplink) {
        Ok(devices) => devices,
        Err(reason) => {
            let _ = uplink.send(&HidDeviceFrame::Refused { reason });
            return ExitCode::FAILURE;
        }
    };
    std::thread::sleep(DEVICE_SETTLE);
    // What macOS made of each device, before any report reaches one: no
    // frame after the plan is read before `Ready`.
    if let Err(reason) = settle_naming(
        &plan,
        check.publish_policy(),
        &native::Registry,
        std::time::Instant::now,
        std::thread::sleep,
    ) {
        drop(devices);
        eprintln!("hid-injector: {reason}");
        let _ = uplink.send(&HidDeviceFrame::Refused { reason });
        return ExitCode::FAILURE;
    }
    let gates = (check == DriverCheck::BoundDrivers).then(|| {
        let now = std::time::Instant::now();
        Arc::new(Mutex::new(
            plan.iter()
                .map(|_| DriverGate::new(now))
                .collect::<Vec<_>>(),
        ))
    });
    let rechecking = if let Some(gates) = &gates {
        if let Err(reason) = settle_drivers(
            &plan,
            &native::Registry,
            gates,
            std::time::Instant::now,
            std::thread::sleep,
        ) {
            drop(devices);
            let _ = uplink.send(&HidDeviceFrame::Refused { reason });
            return ExitCode::FAILURE;
        }
        recheck_drivers(plan.clone(), Arc::clone(gates), uplink.clone())
    } else {
        Ok(())
    };
    // No `Ready` without the driver recheck a gated child relies on.
    if let Err(error) = rechecking {
        drop(devices);
        let reason = format!("this host could not keep checking the device's drivers: {error}");
        eprintln!("hid-injector: {reason}");
        let _ = uplink.send(&HidDeviceFrame::Refused { reason });
        return ExitCode::FAILURE;
    }
    // No `Ready` without the child's own console watch.
    if let Err(error) = watch_console(watch, uplink.clone()) {
        drop(devices);
        let reason = format!("this host could not watch who holds the console: {error}");
        eprintln!("hid-injector: {reason}");
        let _ = uplink.send(&HidDeviceFrame::Refused { reason });
        return ExitCode::FAILURE;
    }
    let ready = HidDeviceFrame::Ready {
        devices: u8::try_from(plan.len()).unwrap_or(u8::MAX),
    };
    if uplink.send(&ready).is_err() {
        return ExitCode::FAILURE;
    }
    let outcome = serve(&mut input, &devices, plan.len(), &uplink, gates.as_ref());
    drop(devices);
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("hid-injector: {reason}");
            ExitCode::FAILURE
        }
    }
}

/// Reads who holds the console every [`CONSOLE_POLL`] while the child
/// lives. When it leaves this account, the child exits: the kernel removes
/// its devices with it, whatever its input still carries. It tries to tell
/// the session first, but waits at most [`REVOKE_NOTICE`] for that: a
/// stalled session never keeps the devices alive. The session reads the
/// console too and normally ends the child first; this holds without it.
///
/// # Errors
///
/// The watch thread could not start; the child must not publish then.
fn watch_console(watch: ConsoleWatch, uplink: Uplink) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("arcen-hid-console-watch".to_owned())
        .spawn(move || {
            loop {
                std::thread::sleep(CONSOLE_POLL);
                if let Err(reason) = watch.check(crate::console::console_holder()) {
                    let refused = HidDeviceFrame::Refused {
                        reason: reason.to_owned(),
                    };
                    notify_within(REVOKE_NOTICE, move || {
                        eprintln!("hid-injector: {reason}");
                        let _ = uplink.send(&refused);
                    });
                    std::process::exit(1);
                }
            }
        })
        .map(|_| ())
}

/// Reads the drivers again every [`DRIVER_RECHECK`] while the child lives.
/// The first refusal revokes every device of the set at once (no report
/// passes any gate again), then tells the session, waiting at most
/// [`REVOKE_NOTICE`] for that, and exits: the kernel removes the devices
/// with the child, whatever a stalled session does.
///
/// # Errors
///
/// The recheck thread could not start; the child must not publish then.
fn recheck_drivers(
    plan: Vec<BridgedHidDevice>,
    gates: Gates,
    uplink: Uplink,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("arcen-hid-driver-recheck".to_owned())
        .spawn(move || {
            loop {
                std::thread::sleep(DRIVER_RECHECK);
                if let Err(reason) =
                    observe_drivers(&plan, &native::Registry, &gates, std::time::Instant::now())
                {
                    let refused = HidDeviceFrame::Refused {
                        reason: reason.clone(),
                    };
                    notify_within(REVOKE_NOTICE, move || {
                        eprintln!("hid-injector: {reason}");
                        let _ = uplink.send(&refused);
                    });
                    std::process::exit(1);
                }
            }
        })
        .map(|_| ())
}

#[cfg(target_os = "macos")]
mod native {
    #![allow(unsafe_code)]

    use std::ffi::c_void;
    use std::ptr::NonNull;

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_core_foundation::CFDictionary;
    use objc2_foundation::{NSData, NSDictionary, NSNumber, NSString};

    use super::{REQUEST_TIMEOUT_MICROS, ReportCall, Uplink};
    use arcen_usb_bridge::{BoundDriver, BridgedHidDevice, DriverRead, PublishedNaming};

    const K_IO_RETURN_SUCCESS: i32 = 0;
    #[allow(clippy::cast_possible_wrap)]
    const K_IO_RETURN_ERROR: i32 = 0xE000_02BC_u32 as i32;
    #[allow(clippy::cast_possible_wrap)]
    const K_IO_RETURN_BAD_ARGUMENT: i32 = 0xE000_02C2_u32 as i32;

    type SetReportBlock = RcBlock<dyn Fn(u32, u32, *const u8, isize) -> i32>;
    type GetReportBlock = RcBlock<dyn Fn(u32, u32, *mut u8, *mut isize) -> i32>;

    // SAFETY: signatures match `IOKit/hidsystem/IOHIDUserDevice.h` (macOS
    // 10.15+), `<dispatch/queue.h>` and `CFBase.h`; references are opaque
    // pointers, `IOHIDReportType` is a C enum (32-bit) and `CFIndex` is
    // `isize`.
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOHIDUserDeviceCreateWithProperties(
            allocator: *const c_void,
            properties: *const CFDictionary,
            options: u32,
        ) -> *mut c_void;
        fn IOHIDUserDeviceRegisterGetReportBlock(
            device: *mut c_void,
            block: *const block2::Block<dyn Fn(u32, u32, *mut u8, *mut isize) -> i32>,
        );
        fn IOHIDUserDeviceRegisterSetReportBlock(
            device: *mut c_void,
            block: *const block2::Block<dyn Fn(u32, u32, *const u8, isize) -> i32>,
        );
        fn IOHIDUserDeviceSetDispatchQueue(device: *mut c_void, queue: *mut c_void);
        fn IOHIDUserDeviceActivate(device: *mut c_void);
        fn IOHIDUserDeviceCancel(device: *mut c_void);
        fn IOHIDUserDeviceHandleReportWithTimeStamp(
            device: *mut c_void,
            timestamp: u64,
            report: *const u8,
            length: isize,
        ) -> i32;
    }
    unsafe extern "C" {
        fn dispatch_queue_create(
            label: *const std::ffi::c_char,
            attr: *const c_void,
        ) -> *mut c_void;
        fn mach_absolute_time() -> u64;
        fn CFRelease(object: *const c_void);
    }

    struct Device {
        handle: NonNull<c_void>,
        // Kept alive for the device's lifetime; IOKit holds its own copy, but
        // nothing here relies on that.
        _get: GetReportBlock,
        _set: SetReportBlock,
    }

    /// The published devices, cancelled and released on drop.
    pub(super) struct Devices {
        devices: Vec<Device>,
    }

    // SAFETY: an `IOHIDUserDeviceRef` may be used from any thread; reports are
    // handed over from the main loop only, and the callbacks run on each
    // device's own serial queue.
    unsafe impl Send for Devices {}

    impl Devices {
        pub(super) fn create(plan: &[BridgedHidDevice], uplink: &Uplink) -> Result<Self, String> {
            let mut devices = Self {
                devices: Vec::with_capacity(plan.len()),
            };
            for spec in plan {
                let handle = create_one(spec)?;
                let (get, set) = callbacks(spec.index, uplink);
                // SAFETY: the device is live and not yet activated, which is
                // when blocks and a queue may be set. Each device gets its own
                // serial queue, so a waiting report call holds up only its own
                // device.
                unsafe {
                    IOHIDUserDeviceRegisterGetReportBlock(handle.as_ptr(), RcBlock::as_ptr(&get));
                    IOHIDUserDeviceRegisterSetReportBlock(handle.as_ptr(), RcBlock::as_ptr(&set));
                    let queue = dispatch_queue_create(
                        c"tech.arcen.pier.bridged-hid".as_ptr(),
                        std::ptr::null(),
                    );
                    IOHIDUserDeviceSetDispatchQueue(handle.as_ptr(), queue);
                    IOHIDUserDeviceActivate(handle.as_ptr());
                }
                devices.devices.push(Device {
                    handle,
                    _get: get,
                    _set: set,
                });
            }
            Ok(devices)
        }
    }

    impl super::DeviceSet for Devices {
        fn report(&self, index: u8, report: &[u8]) -> Result<(), String> {
            let device = self
                .devices
                .get(usize::from(index))
                .ok_or_else(|| format!("no bridged device {index}"))?;
            // SAFETY: the device is live and activated; `report` is valid for
            // its length during the call.
            let status = unsafe {
                IOHIDUserDeviceHandleReportWithTimeStamp(
                    device.handle.as_ptr(),
                    mach_absolute_time(),
                    report.as_ptr(),
                    isize::try_from(report.len()).unwrap_or(isize::MAX),
                )
            };
            if status == K_IO_RETURN_SUCCESS {
                Ok(())
            } else {
                Err(format!("report refused with IOReturn {status:#x}"))
            }
        }
    }

    impl Drop for Devices {
        fn drop(&mut self) {
            for device in self.devices.drain(..) {
                // SAFETY: each handle was created, activated and is released
                // exactly once here.
                unsafe {
                    IOHIDUserDeviceCancel(device.handle.as_ptr());
                    CFRelease(device.handle.as_ptr());
                }
            }
        }
    }

    fn create_one(spec: &BridgedHidDevice) -> Result<NonNull<c_void>, String> {
        let descriptor = NSData::with_bytes(&spec.report_descriptor);
        let numbers: Vec<(&str, Retained<NSNumber>)> = [
            ("VendorID", u32::from(spec.vendor_id)),
            ("ProductID", u32::from(spec.product_id)),
            ("VersionNumber", u32::from(spec.version)),
            ("CountryCode", u32::from(spec.country_code)),
            ("PrimaryUsagePage", u32::from(spec.primary_usage_page)),
            ("PrimaryUsage", u32::from(spec.primary_usage)),
            ("LocationID", spec.location_id),
            ("RequestTimeout", REQUEST_TIMEOUT_MICROS),
        ]
        .into_iter()
        .map(|(key, value)| (key, NSNumber::new_u32(value)))
        .collect();
        let mut strings: Vec<(&str, Retained<NSString>)> = vec![
            ("Transport", NSString::from_str("USB")),
            ("Product", NSString::from_str(&spec.product)),
            ("SerialNumber", NSString::from_str(&spec.serial)),
        ];
        if !spec.manufacturer.is_empty() {
            strings.push(("Manufacturer", NSString::from_str(&spec.manufacturer)));
        }
        let mut keys: Vec<Retained<NSString>> = vec![NSString::from_str("ReportDescriptor")];
        let mut value_refs: Vec<&AnyObject> = vec![descriptor.as_ref()];
        for (key, value) in &numbers {
            keys.push(NSString::from_str(key));
            value_refs.push(value.as_ref());
        }
        for (key, value) in &strings {
            keys.push(NSString::from_str(key));
            value_refs.push(value.as_ref());
        }
        let key_refs: Vec<&NSString> = keys.iter().map(|key| &**key).collect();
        let properties = NSDictionary::from_slices(&key_refs, &value_refs);
        // SAFETY: `NSDictionary` is toll-free bridged to `CFDictionary` and
        // outlives the call; a null allocator selects the default.
        let device = unsafe {
            IOHIDUserDeviceCreateWithProperties(
                std::ptr::null(),
                Retained::as_ptr(&properties).cast::<CFDictionary>(),
                0,
            )
        };
        NonNull::new(device).ok_or_else(|| {
            crate::virtual_hid::VirtualHidSupport::Refused
                .refusal()
                .unwrap_or("virtual HID refused")
                .to_owned()
        })
    }

    /// `IOHIDReportType` (input 0, output 1, feature 2) as the HID class
    /// request's report type byte (1, 2, 3).
    fn request_kind(report_type: u32) -> Option<u8> {
        (report_type <= 2).then(|| u8::try_from(report_type + 1).unwrap_or(0))
    }

    /// The I/O Registry, read for the drivers bound to a published device.
    pub(super) struct Registry;

    type IoObject = u32;

    #[repr(C)]
    struct MachTimespec {
        tv_sec: u32,
        tv_nsec: i32,
    }

    // SAFETY: signatures match `IOKit/IOKitLib.h` (`io_object_t` and
    // `io_iterator_t` are `mach_port_t`, 32-bit; `kern_return_t` is `int`;
    // `boolean_t` is `int`) and `CoreFoundation` (`CFNumber.h`, `CFString.h`).
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const std::ffi::c_char) -> *const c_void;
        fn IOServiceGetMatchingServices(
            main_port: u32,
            matching: *const c_void,
            existing: *mut IoObject,
        ) -> i32;
        fn IOIteratorNext(iterator: IoObject) -> IoObject;
        fn IOIteratorIsValid(iterator: IoObject) -> i32;
        fn IOIteratorReset(iterator: IoObject);
        fn IOObjectRelease(object: IoObject) -> i32;
        fn IOObjectGetClass(object: IoObject, class_name: *mut std::ffi::c_char) -> i32;
        fn IOObjectConformsTo(object: IoObject, class_name: *const std::ffi::c_char) -> i32;
        fn IOServiceWaitQuiet(service: IoObject, wait_time: *mut MachTimespec) -> i32;
        fn IORegistryEntryGetChildIterator(
            entry: IoObject,
            plane: *const std::ffi::c_char,
            iterator: *mut IoObject,
        ) -> i32;
        fn IORegistryEntryCreateCFProperty(
            entry: IoObject,
            key: *const c_void,
            allocator: *const c_void,
            options: u32,
        ) -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFGetTypeID(object: *const c_void) -> usize;
        fn CFNumberGetTypeID() -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFArrayGetTypeID() -> usize;
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        fn CFDictionaryGetTypeID() -> usize;
        fn CFDictionaryGetValue(dictionary: *const c_void, key: *const c_void) -> *const c_void;
        fn CFNumberGetValue(number: *const c_void, kind: isize, value: *mut c_void) -> bool;
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut u8,
            size: isize,
            encoding: u32,
        ) -> bool;
    }
    const K_CF_NUMBER_SINT64: isize = 4;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    /// More usage pairs than any device this child publishes has: a longer
    /// array is not read, and the device is withdrawn.
    const MAX_USAGE_PAIRS: isize = 64;
    /// More children than a published device or its interface carries: a
    /// longer list is not read, and its drivers are not ruled out.
    const MAX_CHILDREN: usize = 64;
    /// Walks started over after a child attached or left during one (an
    /// app opening the device), before the list counts as unread.
    const CHILD_WALK_RETRIES: usize = 3;

    /// The value of a Core Foundation number, or `None` for anything else.
    ///
    /// # Safety
    ///
    /// `value` is null or a live Core Foundation object.
    unsafe fn number_of(value: *const c_void) -> Option<i64> {
        // SAFETY: a live CF value (the caller's promise); the type is
        // checked before reading.
        unsafe {
            if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
                return None;
            }
            let mut number = 0_i64;
            CFNumberGetValue(value, K_CF_NUMBER_SINT64, (&raw mut number).cast()).then_some(number)
        }
    }

    /// One registry object, released on drop.
    struct Object(IoObject);

    impl Drop for Object {
        fn drop(&mut self) {
            // SAFETY: the object was returned retained by IOKit and is
            // released exactly once.
            unsafe {
                IOObjectRelease(self.0);
            }
        }
    }

    impl Object {
        fn class(&self) -> String {
            let mut name = [0 as std::ffi::c_char; 128];
            // SAFETY: `io_name_t` is 128 bytes, NUL-terminated by IOKit.
            if unsafe { IOObjectGetClass(self.0, name.as_mut_ptr()) } != 0 {
                return String::new();
            }
            // SAFETY: as above.
            unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        }

        fn conforms_to(&self, class: &std::ffi::CStr) -> bool {
            // SAFETY: a live object and a NUL-terminated class name.
            unsafe { IOObjectConformsTo(self.0, class.as_ptr()) != 0 }
        }

        fn property(&self, key: &str) -> Option<Property> {
            let key = NSString::from_str(key);
            // SAFETY: `NSString` is toll-free bridged to `CFString` and
            // outlives the call; the result is owned (a Create call).
            let value = unsafe {
                IORegistryEntryCreateCFProperty(
                    self.0,
                    Retained::as_ptr(&key).cast::<c_void>(),
                    std::ptr::null(),
                    0,
                )
            };
            // Never `then_some`: it would build, and drop, a null property.
            if value.is_null() {
                None
            } else {
                Some(Property(value))
            }
        }

        /// Every child in the service plane, or `None` when they could not
        /// all be read: the iterator failed, the registry changed under it
        /// on every one of [`CHILD_WALK_RETRIES`] more walks, or there are
        /// more than [`MAX_CHILDREN`].
        fn children(&self) -> Option<Vec<Object>> {
            let mut iterator: IoObject = 0;
            // SAFETY: a live entry, a NUL-terminated plane name and an out
            // pointer.
            if unsafe {
                IORegistryEntryGetChildIterator(self.0, c"IOService".as_ptr(), &raw mut iterator)
            } != 0
            {
                return None;
            }
            let iterator = Object(iterator);
            for _ in 0..=CHILD_WALK_RETRIES {
                // One more than kept, to tell a full list from a cut one.
                let children: Vec<Object> = std::iter::from_fn(|| {
                    // SAFETY: a live iterator; 0 ends it.
                    let next = unsafe { IOIteratorNext(iterator.0) };
                    if next == 0 { None } else { Some(Object(next)) }
                })
                .take(MAX_CHILDREN + 1)
                .collect();
                // SAFETY: a live iterator.
                if unsafe { IOIteratorIsValid(iterator.0) } != 0 {
                    return (children.len() <= MAX_CHILDREN).then_some(children);
                }
                // A child attached or left during the walk: walk again.
                // SAFETY: a live iterator; a reset makes it valid again,
                // starting from the first child.
                unsafe { IOIteratorReset(iterator.0) };
            }
            None
        }

        /// The class a driver is known by: a driver extension's own class
        /// (`IOUserClass`), else the registry class.
        fn driver(&self) -> BoundDriver {
            let class = self
                .property("IOUserClass")
                .and_then(|property| property.string())
                .unwrap_or_else(|| self.class());
            BoundDriver { class }
        }
    }

    /// One owned Core Foundation value.
    struct Property(*const c_void);

    impl Drop for Property {
        fn drop(&mut self) {
            // SAFETY: owned (a Create call), released once.
            unsafe { CFRelease(self.0) };
        }
    }

    impl Property {
        fn number(&self) -> Option<i64> {
            // SAFETY: a live CF value.
            unsafe { number_of(self.0) }
        }

        /// An array of `{DeviceUsagePage, DeviceUsage}` dictionaries, as
        /// `DeviceUsagePairs` holds: `None` when anything in it is not.
        fn usage_pairs(&self) -> Option<Vec<(i64, i64)>> {
            let page_key = NSString::from_str("DeviceUsagePage");
            let usage_key = NSString::from_str("DeviceUsage");
            let page_key = Retained::as_ptr(&page_key).cast::<c_void>();
            let usage_key = Retained::as_ptr(&usage_key).cast::<c_void>();
            // SAFETY: a live CF value whose type is checked before it is read
            // as an array; each element is checked before it is read as a
            // dictionary; values got from them are borrowed, never released;
            // the keys are `NSString`s, toll-free bridged to `CFString`, that
            // outlive the calls.
            unsafe {
                if CFGetTypeID(self.0) != CFArrayGetTypeID() {
                    return None;
                }
                let count = CFArrayGetCount(self.0);
                if !(0..=MAX_USAGE_PAIRS).contains(&count) {
                    return None;
                }
                (0..count)
                    .map(|index| {
                        let pair = CFArrayGetValueAtIndex(self.0, index);
                        if pair.is_null() || CFGetTypeID(pair) != CFDictionaryGetTypeID() {
                            return None;
                        }
                        Some((
                            number_of(CFDictionaryGetValue(pair, page_key))?,
                            number_of(CFDictionaryGetValue(pair, usage_key))?,
                        ))
                    })
                    .collect()
            }
        }

        fn string(&self) -> Option<String> {
            let mut buffer = [0_u8; 256];
            // SAFETY: a live CF value; the type is checked, and the buffer's
            // size is passed.
            unsafe {
                if CFGetTypeID(self.0) != CFStringGetTypeID()
                    || !CFStringGetCString(
                        self.0,
                        buffer.as_mut_ptr(),
                        isize::try_from(buffer.len()).unwrap_or(0),
                        K_CF_STRING_ENCODING_UTF8,
                    )
                {
                    return None;
                }
                std::ffi::CStr::from_bytes_until_nul(&buffer)
                    .ok()
                    .map(|text| text.to_string_lossy().into_owned())
            }
        }
    }

    /// The published `IOHIDUserDevice` with `location_id`.
    fn published(device: &BridgedHidDevice) -> super::Published<Object> {
        // SAFETY: a NUL-terminated class name; the matching dictionary is
        // consumed by the call; the iterator is released by `Object`.
        let iterator = unsafe {
            let matching = IOServiceMatching(c"IOHIDUserDevice".as_ptr());
            if matching.is_null() {
                return super::Published::None;
            }
            let mut iterator: IoObject = 0;
            if IOServiceGetMatchingServices(0, matching, &raw mut iterator) != 0 {
                return super::Published::None;
            }
            Object(iterator)
        };
        let candidates = std::iter::from_fn(|| {
            // SAFETY: a live iterator; 0 ends it.
            let next = unsafe { IOIteratorNext(iterator.0) };
            if next == 0 { None } else { Some(Object(next)) }
        })
        .take(1024)
        .map(|entry| {
            let location = entry
                .property("LocationID")
                .and_then(|property| property.number());
            let serial = entry
                .property("SerialNumber")
                .and_then(|property| property.string());
            (location, serial, entry)
        });
        super::select_published(candidates, device.location_id, &device.serial)
    }

    impl super::NamingRegistry for Registry {
        fn naming(&self, device: &BridgedHidDevice) -> Option<PublishedNaming> {
            let super::Published::One(entry) = published(device) else {
                return None;
            };
            let number = |key: &str| entry.property(key).and_then(|property| property.number());
            // A value outside 32 bits is kept out of range, and refused.
            let usage = |value: i64| u32::try_from(value).unwrap_or(u32::MAX);
            let primary = (
                usage(number("PrimaryUsagePage")?),
                usage(number("PrimaryUsage")?),
            );
            let pairs = entry.property("DeviceUsagePairs")?.usage_pairs()?;
            Some(PublishedNaming {
                primary,
                pairs: pairs
                    .into_iter()
                    .map(|(page, value)| (usage(page), usage(value)))
                    .collect(),
            })
        }
    }

    impl super::DriverRegistry for Registry {
        fn read(&self, device: &BridgedHidDevice) -> DriverRead {
            // Not this child's alone (none yet, or several): not settled and
            // not read, so the gate refuses a kept device at once and a
            // pending one at its deadline unless it clears.
            let super::Published::One(device) = published(device) else {
                return DriverRead {
                    drivers: Vec::new(),
                    quiet: false,
                    complete: false,
                };
            };
            let mut wait = MachTimespec {
                tv_sec: 0,
                tv_nsec: i32::try_from(super::DRIVER_MATCH_WAIT.as_nanos()).unwrap_or(0),
            };
            // SAFETY: a live service and a valid timespec.
            let quiet = unsafe { IOServiceWaitQuiet(device.0, &raw mut wait) } == 0;
            // The device's interface nubs carry the drivers; a user client
            // (an app or the HID system reading the device) is not one.
            // Anything else directly on the device counts as a driver.
            // A list that could not be read whole rules nothing out.
            let children = device.children();
            let mut complete = children.is_some();
            let mut drivers = Vec::new();
            for child in children.unwrap_or_default() {
                if child.conforms_to(c"IOUserClient") {
                    continue;
                }
                if child.conforms_to(c"IOHIDInterface") {
                    let Some(nub) = child.children() else {
                        complete = false;
                        continue;
                    };
                    drivers.extend(
                        nub.iter()
                            .filter(|driver| !driver.conforms_to(c"IOUserClient"))
                            .map(Object::driver),
                    );
                } else {
                    drivers.push(child.driver());
                }
            }
            DriverRead {
                drivers,
                quiet,
                complete,
            }
        }
    }

    fn callbacks(index: u8, uplink: &Uplink) -> (GetReportBlock, SetReportBlock) {
        let get_uplink = uplink.clone();
        let get = RcBlock::new(
            move |report_type: u32, report_id: u32, report: *mut u8, length: *mut isize| -> i32 {
                if report.is_null() || length.is_null() {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                // SAFETY: IOKit passes a valid length pointer for the call.
                let capacity = unsafe { *length };
                let (Some(kind), Ok(report_id), Ok(capacity)) = (
                    request_kind(report_type),
                    u8::try_from(report_id),
                    u16::try_from(capacity.clamp(0, 0xFFFF)),
                ) else {
                    return K_IO_RETURN_BAD_ARGUMENT;
                };
                let Some(data) = get_uplink.call(ReportCall::Get {
                    index,
                    kind,
                    report_id,
                    length: capacity,
                }) else {
                    return K_IO_RETURN_ERROR;
                };
                let copied = data.len().min(usize::from(capacity));
                // SAFETY: `report` holds `capacity` bytes for the call, and
                // `copied` never exceeds it.
                unsafe {
                    std::ptr::copy_nonoverlapping(data.as_ptr(), report, copied);
                    *length = isize::try_from(copied).unwrap_or(0);
                }
                K_IO_RETURN_SUCCESS
            },
        );
        let set_uplink = uplink.clone();
        let set = RcBlock::new(
            move |report_type: u32, report_id: u32, report: *const u8, length: isize| -> i32 {
                let (Some(kind), Ok(report_id), Ok(length)) = (
                    request_kind(report_type),
                    u8::try_from(report_id),
                    usize::try_from(length),
                ) else {
                    return K_IO_RETURN_BAD_ARGUMENT;
                };
                if length > arcen_usb_bridge::MAX_TRANSFER_BYTES || (report.is_null() && length > 0)
                {
                    return K_IO_RETURN_BAD_ARGUMENT;
                }
                let data = if length == 0 {
                    Vec::new()
                } else {
                    // SAFETY: IOKit passes `length` readable bytes at `report`
                    // for the call.
                    unsafe { std::slice::from_raw_parts(report, length) }.to_vec()
                };
                if set_uplink
                    .call(ReportCall::Set {
                        index,
                        kind,
                        report_id,
                        data,
                    })
                    .is_some()
                {
                    K_IO_RETURN_SUCCESS
                } else {
                    K_IO_RETURN_ERROR
                }
            },
        );
        (get, set)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use arcen_usb_bridge::DRIVER_SETTLE;
    use arcen_usb_bridge::EndpointAddress;
    use std::sync::mpsc::channel;

    fn device(index: u8) -> BridgedHidDevice {
        BridgedHidDevice {
            index,
            interface: index,
            report_descriptor: arcen_usb_bridge::INTUOS5_PEN_REPORT_DESCRIPTOR.to_vec(),
            vendor_id: 0x056a,
            product_id: 0x0317,
            version: 0x0100,
            country_code: 0,
            primary_usage_page: 0xff0d,
            primary_usage: 1,
            location_id: 0xA2C0_0100,
            manufacturer: String::new(),
            product: "Intuos5 touch L".to_owned(),
            serial: "arcen-1-0".to_owned(),
            input_endpoint: EndpointAddress(0x81),
            input_length: 16,
        }
    }

    /// The child checks the plan it is handed itself, whoever hands it
    /// (#712 R5-08): no keyboard, no usage its descriptor does not declare,
    /// and only for the account on the console.
    #[test]
    fn the_child_publishes_only_what_its_mode_allows_for_the_console_account() {
        use crate::bridged_tablet::{CONSOLE_TO_LOGIN_WINDOW, CONSOLE_TO_OTHER_USER};
        let watch = ConsoleWatch::for_uid(501);
        let here = ConsoleHolder::User(501);
        let tablet = [device(0)];
        assert_eq!(admit_plan(&tablet, DriverCheck::Off, watch, here), Ok(()));

        let mut keyboard = device(1);
        keyboard.report_descriptor = arcen_usb_bridge::descriptor_fixtures::BOOT_KEYBOARD.to_vec();
        keyboard.primary_usage_page = 0x01;
        keyboard.primary_usage = 0x06;
        for check in [DriverCheck::Off, DriverCheck::BoundDrivers] {
            let refusal = admit_plan(&[device(0), keyboard.clone()], check, watch, here)
                .expect_err("a keyboard is never published");
            assert!(
                refusal.starts_with("interface 1 is not published"),
                "{refusal}"
            );
        }

        let mut claims_keyboard = device(0);
        claims_keyboard.primary_usage_page = 0x01;
        claims_keyboard.primary_usage = 0x06;
        let refusal = admit_plan(&[claims_keyboard], DriverCheck::Off, watch, here)
            .expect_err("the claim must be the descriptor's");
        assert!(refusal.contains("claims usage 0x0001:0x06"), "{refusal}");

        assert_eq!(
            admit_plan(&tablet, DriverCheck::Off, watch, ConsoleHolder::User(502)),
            Err(CONSOLE_TO_OTHER_USER.to_owned())
        );
        assert_eq!(
            admit_plan(&tablet, DriverCheck::Off, watch, ConsoleHolder::LoginWindow),
            Err(CONSOLE_TO_LOGIN_WINDOW.to_owned())
        );
    }

    fn frames(frames: &[HidDeviceFrame]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for frame in frames {
            frame.write_to(&mut bytes).unwrap();
        }
        bytes
    }

    #[derive(Default)]
    struct Recorded(Mutex<Vec<(u8, Vec<u8>)>>);

    impl DeviceSet for Recorded {
        fn report(&self, index: u8, report: &[u8]) -> Result<(), String> {
            self.0.lock().unwrap().push((index, report.to_vec()));
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_plan_must_arrive_in_order_and_be_activated() {
        let plan = frames(&[
            HidDeviceFrame::Create(device(0)),
            HidDeviceFrame::Create(device(1)),
            HidDeviceFrame::Activate,
        ]);
        assert_eq!(read_plan(&mut plan.as_slice()).unwrap().len(), 2);
        for broken in [
            frames(&[HidDeviceFrame::Create(device(1)), HidDeviceFrame::Activate]),
            frames(&[HidDeviceFrame::Activate]),
            frames(&[
                HidDeviceFrame::Create(device(0)),
                HidDeviceFrame::Report {
                    index: 0,
                    report: vec![1],
                },
            ]),
            frames(&[HidDeviceFrame::Create(device(0))]),
        ] {
            assert!(read_plan(&mut broken.as_slice()).is_err());
        }
    }

    #[test]
    fn reports_reach_their_device_and_a_stray_frame_ends_the_child() {
        let devices = Recorded::default();
        let uplink = Uplink::new(Box::new(Sink::default()));
        let input = frames(&[
            HidDeviceFrame::Report {
                index: 1,
                report: vec![2, 3],
            },
            HidDeviceFrame::Report {
                index: 0,
                report: vec![4],
            },
        ]);
        serve(&mut input.as_slice(), &devices, 2, &uplink, None).unwrap();
        assert_eq!(
            *devices.0.lock().unwrap(),
            vec![(1, vec![2, 3]), (0, vec![4])]
        );
        let unknown = frames(&[HidDeviceFrame::Report {
            index: 2,
            report: vec![1],
        }]);
        assert!(serve(&mut unknown.as_slice(), &devices, 2, &uplink, None).is_err());
        let stray = frames(&[HidDeviceFrame::Activate]);
        assert!(serve(&mut stray.as_slice(), &devices, 2, &uplink, None).is_err());
    }

    #[test]
    fn a_report_call_waits_for_its_answer_and_gives_up_on_silence() {
        let sink = Sink::default();
        let uplink = Uplink::new(Box::new(sink.clone()));
        let (done, result) = channel();
        let caller = uplink.clone();
        std::thread::spawn(move || {
            let _ = done.send(caller.call(ReportCall::Set {
                index: 0,
                kind: 3,
                report_id: 2,
                data: vec![2, 2],
            }));
        });
        // The call is on the wire; answer it as the session would.
        let token = loop {
            let bytes = sink.0.lock().unwrap().clone();
            if let Ok(Some(HidDeviceFrame::SetReport { token, data, .. })) =
                HidDeviceFrame::read_from(&mut bytes.as_slice())
            {
                assert_eq!(data, vec![2, 2]);
                break token;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        uplink.answer(token, true, Vec::new());
        assert_eq!(
            result.recv_timeout(Duration::from_secs(2)).unwrap(),
            Some(Vec::new())
        );
        // A refusal fails the call; an answer nobody waits for is dropped.
        let (done, result) = channel();
        let caller = uplink.clone();
        std::thread::spawn(move || {
            let _ = done.send(caller.call(ReportCall::Get {
                index: 0,
                kind: 3,
                report_id: 2,
                length: 2,
            }));
        });
        std::thread::sleep(Duration::from_millis(50));
        uplink.answer(token + 1, false, Vec::new());
        assert_eq!(result.recv_timeout(Duration::from_secs(2)).unwrap(), None);
        uplink.answer(9_999, true, vec![1]);
    }

    /// A registry that answers with fixed reads per location.
    struct Fixed(Vec<(u32, &'static [&'static str], bool)>);

    impl DriverRegistry for Fixed {
        fn read(&self, device: &BridgedHidDevice) -> DriverRead {
            self.0
                .iter()
                .find(|(location, ..)| *location == device.location_id)
                .map_or(
                    DriverRead {
                        drivers: Vec::new(),
                        quiet: false,
                        complete: false,
                    },
                    |(_, classes, quiet)| DriverRead {
                        drivers: classes
                            .iter()
                            .map(|class| arcen_usb_bridge::BoundDriver {
                                class: (*class).to_owned(),
                            })
                            .collect(),
                        quiet: *quiet,
                        complete: true,
                    },
                )
        }
    }

    fn gates(count: usize, now: std::time::Instant) -> Gates {
        Arc::new(Mutex::new(
            (0..count).map(|_| DriverGate::new(now)).collect(),
        ))
    }

    /// Settles with a clock that the sleeps advance.
    fn settle(plan: &[BridgedHidDevice], registry: &Fixed) -> (Result<(), String>, Duration) {
        let start = std::time::Instant::now();
        let clock = std::cell::Cell::new(start);
        let result = settle_drivers(
            plan,
            registry,
            &gates(plan.len(), start),
            || clock.get(),
            |step| clock.set(clock.get() + step),
        );
        (result, clock.get() - start)
    }

    #[test]
    fn a_forwarded_device_is_ready_only_after_its_drivers_settled_inert() {
        let mut second = device(1);
        second.location_id += 1;
        let plan = vec![device(0), second];
        let (first, second) = (plan[0].location_id, plan[1].location_id);
        // Nothing bound, and Apple's dummy game-controller service: kept,
        // but only after reading them inert for the settle time.
        let inert = Fixed(vec![
            (first, &[], true),
            (second, &["AppleGCHIDEventDummyService"], true),
        ]);
        let (result, waited) = settle(&plan, &inert);
        assert_eq!(result, Ok(()));
        assert!(waited >= DRIVER_SETTLE, "{waited:?}");
        // An event driver on the second interface refuses the device.
        let event = Fixed(vec![
            (first, &[], true),
            (second, &["AppleUserHIDEventDriver"], true),
        ]);
        let refusal = settle(&plan, &event).0.unwrap_err();
        assert!(refusal.starts_with("interface 1: "), "{refusal}");
        assert!(refusal.contains("AppleUserHIDEventDriver"));
        // A device macOS never finishes matching, or that never appears, is
        // refused at the gate's deadline, not assumed inert.
        let busy = Fixed(vec![(first, &[], true), (second, &[], false)]);
        assert!(settle(&plan, &busy).0.unwrap_err().contains("settled"));
    }

    #[test]
    fn no_report_reaches_a_device_before_its_gate_keeps_it_or_after_it_refused() {
        let devices = Recorded::default();
        let uplink = Uplink::new(Box::new(Sink::default()));
        let start = std::time::Instant::now();
        let report = |byte| HidDeviceFrame::Report {
            index: 0,
            report: vec![byte],
        };
        // Pending: held; kept: the held report first, then the new one.
        let gate = gates(1, start);
        serve(
            &mut frames(&[report(1)]).as_slice(),
            &devices,
            1,
            &uplink,
            Some(&gate),
        )
        .unwrap();
        assert!(devices.0.lock().unwrap().is_empty());
        let kept = Fixed(vec![(device(0).location_id, &[], true)]);
        observe_drivers(&[device(0)], &kept, &gate, start).unwrap();
        assert_eq!(
            observe_drivers(&[device(0)], &kept, &gate, start + DRIVER_SETTLE),
            Ok(true)
        );
        serve(
            &mut frames(&[report(2)]).as_slice(),
            &devices,
            1,
            &uplink,
            Some(&gate),
        )
        .unwrap();
        assert_eq!(*devices.0.lock().unwrap(), vec![(0, vec![1]), (0, vec![2])]);
        // A driver bound later: the next report ends the child undelivered.
        let event = Fixed(vec![(device(0).location_id, &["IOHIDEventDriver"], true)]);
        assert!(observe_drivers(&[device(0)], &event, &gate, start + DRIVER_SETTLE * 2).is_err());
        assert!(
            serve(
                &mut frames(&[report(3)]).as_slice(),
                &devices,
                1,
                &uplink,
                Some(&gate)
            )
            .is_err()
        );
        assert_eq!(devices.0.lock().unwrap().len(), 2);
    }

    /// A driver that binds later to one interface revokes the whole set:
    /// a sibling interface's gate, still kept on its own reads, passes no
    /// report again.
    #[test]
    fn a_refused_interface_revokes_every_sibling_before_any_further_report() {
        let devices = Recorded::default();
        let uplink = Uplink::new(Box::new(Sink::default()));
        let start = std::time::Instant::now();
        let mut second = device(1);
        second.location_id += 1;
        let plan = vec![device(0), second];
        let (first, second) = (plan[0].location_id, plan[1].location_id);
        let gate = gates(2, start);
        let inert = Fixed(vec![(first, &[], true), (second, &[], true)]);
        observe_drivers(&plan, &inert, &gate, start).unwrap();
        assert_eq!(
            observe_drivers(&plan, &inert, &gate, start + DRIVER_SETTLE),
            Ok(true)
        );
        let event = Fixed(vec![
            (first, &[], true),
            (second, &["IOHIDEventDriver"], true),
        ]);
        let refusal = observe_drivers(&plan, &event, &gate, start + DRIVER_SETTLE * 2);
        assert!(refusal.unwrap_err().starts_with("interface 1: "));
        let report = HidDeviceFrame::Report {
            index: 0,
            report: vec![1],
        };
        assert!(
            serve(
                &mut frames(&[report]).as_slice(),
                &devices,
                2,
                &uplink,
                Some(&gate)
            )
            .is_err()
        );
        assert!(devices.0.lock().unwrap().is_empty());
    }

    /// A kept device the registry no longer reads whole is refused, never
    /// read as having no driver.
    #[test]
    fn a_kept_device_whose_drivers_cannot_be_read_is_refused() {
        let start = std::time::Instant::now();
        let gate = gates(1, start);
        let kept = Fixed(vec![(device(0).location_id, &[], true)]);
        observe_drivers(&[device(0)], &kept, &gate, start).unwrap();
        assert_eq!(
            observe_drivers(&[device(0)], &kept, &gate, start + DRIVER_SETTLE),
            Ok(true)
        );
        let refusal = observe_drivers(
            &[device(0)],
            &Fixed(Vec::new()),
            &gate,
            start + DRIVER_SETTLE * 2,
        )
        .unwrap_err();
        assert!(refusal.contains("could not read every driver"), "{refusal}");
    }

    #[test]
    fn only_this_childs_device_is_read_and_a_shared_location_is_not_settled() {
        let mine = unique_serial("arcen-51-0", 0x0123_4567_89ab_cdef);
        assert_eq!(mine, "arcen-51-0-0123456789abcdef");
        let location = 0xA2C0_0101;
        let entry = |location: u32, serial: &str, tag| {
            (Some(i64::from(location)), Some(serial.to_owned()), tag)
        };
        // Another device with the same location id (another attachment's,
        // the tablet's) is never mistaken for this one.
        assert_eq!(
            select_published(
                [
                    entry(location, "arcen-51-0-ffffffffffffffff", 1),
                    entry(location, &mine, 2),
                    entry(location + 2, &mine, 3),
                ],
                location,
                &mine
            ),
            Published::One(2)
        );
        assert_eq!(
            select_published([entry(location, "arcen-51-0", 1)], location, &mine),
            Published::None
        );
        assert_eq!(
            select_published([(Some(i64::from(location)), None, 1)], location, &mine),
            Published::None
        );
        // Two entries this child cannot tell apart: no verdict from them.
        assert_eq!(
            select_published(
                [entry(location, &mine, 1), entry(location, &mine, 2)],
                location,
                &mine
            ),
            Published::Many
        );
    }

    /// Names keyed by interface; an interface absent is not named yet.
    struct Names(Vec<(u8, PublishedNaming)>);

    impl NamingRegistry for Names {
        fn naming(&self, device: &BridgedHidDevice) -> Option<PublishedNaming> {
            self.0
                .iter()
                .find(|(interface, _)| *interface == device.interface)
                .map(|(_, naming)| naming.clone())
        }
    }

    /// What macOS named each published device decides whether the child
    /// keeps them all; a device it never names is withdrawn at the
    /// deadline (#785).
    #[test]
    fn a_device_macos_names_a_mouse_or_keyboard_is_withdrawn_before_any_report() {
        let named = |primary: (u32, u32), pairs: &[(u32, u32)]| PublishedNaming {
            primary,
            pairs: pairs.to_vec(),
        };
        let settle = |plan: &[BridgedHidDevice], check: DriverCheck, names: &Names| {
            let start = std::time::Instant::now();
            let clock = std::cell::Cell::new(start);
            let result = settle_naming(
                plan,
                check.publish_policy(),
                names,
                || clock.get(),
                |step| clock.set(clock.get() + step),
            );
            (result, clock.get() - start)
        };
        let pen = named((0xff0d, 1), &[(0xff0d, 1)]);
        let tablet = [device(0), device(1)];

        let (kept, waited) = settle(
            &tablet,
            DriverCheck::Off,
            &Names(vec![(0, pen.clone()), (1, pen.clone())]),
        );
        assert_eq!(kept, Ok(()));
        assert_eq!(waited, Duration::ZERO);

        let mouse = named((0xff0d, 1), &[(0xff0d, 1), (0x01, 0x02)]);
        let (refused, _) = settle(
            &tablet,
            DriverCheck::Off,
            &Names(vec![(0, pen.clone()), (1, mouse)]),
        );
        let refused = refused.expect_err("a mouse is withdrawn");
        assert!(
            refused.starts_with("interface 1: this host named it a 0x0001:0x02 device"),
            "{refused}"
        );

        let keyboard = named((0x01, 0x06), &[(0x01, 0x06)]);
        for check in [DriverCheck::Off, DriverCheck::BoundDrivers] {
            let (refused, _) = settle(&tablet[..1], check, &Names(vec![(0, keyboard.clone())]));
            assert!(refused.is_err(), "{check:?}");
        }

        let (refused, waited) = settle(&tablet, DriverCheck::Off, &Names(vec![(0, pen)]));
        assert!(
            refused
                .expect_err("never named")
                .starts_with("interface 1:")
        );
        assert!(waited >= NAMING_DEADLINE);
    }
}
