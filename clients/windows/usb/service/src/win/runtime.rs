// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The service's work: recover at start, then serve verified Deck
//! connections, one device each and several at once — claim the prepared
//! device the Deck asked for (`component_ipc::TAG_SELECT`; an older Deck
//! that names none is refused, unless an administrator chose to give it the
//! tablet the service picks: `component_ipc::SilentDeck`, #791), bridge it
//! through the shared exporter and session, and put it back when the Deck
//! goes away.
//!
//! Each session holds a lease of the shared
//! `arcen_usb_bridge::component_lease` policy, granted for the console
//! session and user verified at accept. Session notifications
//! ([`session_changed`]), a console poll, the client's exit and a stop
//! revoke it; the session then tells the Deck why, stops serving, cancels
//! its transfers and gives the tablet its own driver back. A screen lock by
//! the same user keeps the lease. The lease is watched from the grant: a
//! revocation or the request deadline cancels the read of the Deck's
//! request, and a claim checks the lease under the journal lock and again
//! once the device is bound (`OpeningPhase`, #715 R6-02).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arcen_usb_bridge::component_ipc::{
    CaptureKind, CaptureRequest, ComponentInfo, PROOF_REFUSED, SELECT_WAIT, SilentDeck, TAG_ERROR,
    encode_error, read_select, write_frame,
};
use arcen_usb_bridge::component_lease::{
    Lease, LeaseAuthority, OpeningPhase, Revocation, SessionChange,
};
use arcen_usb_bridge::component_session::{
    SessionEnd, SessionRevocation, SessionStop, UrbCodec, serve_session,
};
use arcen_usb_bridge::winusb_package::{ClaimChoice, choose_instance, instance_serial};
use arcen_usb_bridge::{CapturedUsbDevice, ReleaseReason, UsbExporter};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;

use super::claim::{self, Journal, Package};
use super::pipe::{self, Arrival, ClientPolicy, Connection};
use super::winusb::WinUsbDevice;
use crate::codec::ProtocolUrbCodec;

/// How long a connected Deck may stay silent before its first request.
const FIRST_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a session's watcher looks at the console and the client.
const WATCH_STEP: Duration = Duration::from_millis(50);
/// How long a revoked session may take to deliver its notice before the
/// stream is aborted anyway (a Deck that stopped reading).
const NOTICE_GRACE: Duration = Duration::from_millis(300);

/// The component's leases.
static AUTHORITY: Mutex<LeaseAuthority> = Mutex::new(LeaseAuthority::new());
/// The served sessions' leases and revocations, for the control handler.
static CURRENT: Mutex<Vec<(u64, Arc<SessionRevocation>)>> = Mutex::new(Vec::new());
/// The running service's log, for revocations from the control handler.
static LEASE_LOG: std::sync::OnceLock<Log> = std::sync::OnceLock::new();

fn authority() -> std::sync::MutexGuard<'static, LeaseAuthority> {
    AUTHORITY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn current() -> std::sync::MutexGuard<'static, Vec<(u64, Arc<SessionRevocation>)>> {
    CURRENT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Ends the served sessions that hold `revoked`'s leases.
fn revoke_current(revoked: Vec<(Lease, Revocation)>) {
    for (lease, revocation) in revoked {
        revoke_one(lease, revocation);
    }
}

fn revoke_one(lease: Lease, revocation: Revocation) {
    let session = current()
        .iter()
        .find(|(id, _)| *id == lease.id)
        .map(|(_, session)| Arc::clone(session));
    let reason = revocation.to_string();
    if let Some(log) = LEASE_LOG.get() {
        log.line(&format!(
            "lease {} (console session {}) revoked: {reason}",
            lease.id, lease.console_session
        ));
    }
    if let Some(session) = session {
        session.revoke(&reason);
    }
}

/// A `SERVICE_CONTROL_SESSIONCHANGE` notification (`WTS_*` code, session).
pub(crate) fn session_changed(event: u32, session: u32) {
    let change = SessionChange::from_wts(event, session);
    let revoked = authority().on_change(change);
    revoke_current(revoked);
}
/// The file in the component root by which an administrator gives a Deck
/// that names no device the first tablet, as before #791.
pub(crate) const ALLOW_UNNAMED_CAPTURE: &str = "allow-unnamed-capture";
/// The log is cut in half when it grows past this.
const LOG_LIMIT: u64 = 1024 * 1024;

/// Where the service keeps its state, and who may connect.
#[derive(Debug, Clone)]
pub(crate) struct Config {
    pub(crate) root: PathBuf,
    pub(crate) policy: ClientPolicy,
    /// What a Deck that names no device gets: refused, unless an
    /// administrator chose the first tablet (`allow-unnamed-capture`).
    pub(crate) silent: SilentDeck,
    /// Lab only: serve an emulated tablet instead of claiming one.
    pub(crate) emulate: bool,
    /// Also print log lines (console mode).
    pub(crate) echo: bool,
}

impl Config {
    /// The installed configuration: the component root, the Deck
    /// executables listed in `allowed-clients.txt` (one path per line;
    /// written by the installer) or the default install path, and, only
    /// when an administrator put the file `allow-unnamed-capture` there,
    /// the first tablet for a Deck that names no device (#791).
    pub(crate) fn installed(root: PathBuf) -> Self {
        let unnamed = root.join(ALLOW_UNNAMED_CAPTURE);
        let silent = if unnamed.exists() && super::common::require_trusted(&unnamed).is_ok() {
            SilentDeck::FirstTablet
        } else {
            SilentDeck::Refused
        };
        let list = root.join("allowed-clients.txt");
        // Only an administrator's list is honoured; otherwise the default.
        let trusted = list.exists() && super::common::require_trusted(&list).is_ok();
        let mut allowed: Vec<PathBuf> = trusted
            .then(|| std::fs::read_to_string(&list).ok())
            .flatten()
            .map(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        if allowed.is_empty() {
            let program_files = std::env::var_os("ProgramFiles")
                .map_or_else(|| PathBuf::from(r"C:\Program Files"), PathBuf::from);
            allowed.push(
                program_files
                    .join("Arcen")
                    .join("Deck")
                    .join("arcen-deck.exe"),
            );
        }
        Self {
            root,
            policy: ClientPolicy {
                allowed_images: allowed,
                #[cfg(feature = "lab-emulate")]
                any_session: false,
            },
            silent,
            emulate: false,
            echo: false,
        }
    }

    pub(crate) fn journal(&self) -> Journal {
        Journal::new(self.root.join("journal.json"))
    }

    pub(crate) fn packages(&self) -> PathBuf {
        self.root.join("packages")
    }
}

/// A bounded, append-only log beside the journal.
#[derive(Clone)]
pub(crate) struct Log {
    path: PathBuf,
    echo: bool,
    lock: Arc<Mutex<()>>,
}

impl Log {
    pub(crate) fn new(root: &Path, echo: bool) -> Self {
        Self {
            path: root.join("service.log"),
            echo,
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub(crate) fn line(&self, text: &str) {
        let _guard = self.lock.lock();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let line = format!("{stamp} {text}\r\n");
        if self.echo {
            eprint!("{line}");
        }
        if std::fs::metadata(&self.path).is_ok_and(|meta| meta.len() > LOG_LIMIT) {
            if let Ok(old) = std::fs::read(&self.path) {
                let _ = std::fs::write(&self.path, &old[old.len() / 2..]);
            }
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// Recovers, then serves Decks until `stop` is raised.
pub(crate) fn run(config: &Config, stop: &AtomicBool) {
    let log = Log::new(&config.root, config.echo);
    let _ = LEASE_LOG.set(log.clone());
    log.line(&format!(
        "arcen-usb-service {} starting; allowed Deck: {:?}",
        env!("CARGO_PKG_VERSION"),
        config.policy.allowed_images
    ));
    log.line(&match super::signer::own_publisher() {
        Ok(Some(publisher)) => {
            format!("release-signed by {publisher}: serving only a Deck it signed")
        }
        Ok(None) => "unsigned service: Decks are checked by user and path only".to_owned(),
        Err(error) => format!("{error}: serving no Deck until it can be verified"),
    });
    if config.silent == SilentDeck::FirstTablet {
        log.line(&format!(
            "{ALLOW_UNNAMED_CAPTURE}: a Deck that names no device gets the first tablet"
        ));
    }
    for line in claim::recover(&config.journal()) {
        log.line(&line);
    }
    // One thread per connection (one device each); the scope waits for every
    // session to give its device back before the service stops.
    std::thread::scope(|scope| {
        while !stop.load(Ordering::SeqCst) {
            match pipe::accept(&config.policy, stop, || authority().generation()) {
                Ok(connection) => {
                    let handle = connection.handle();
                    if stop.load(Ordering::SeqCst) {
                        handle.abort();
                        pipe::forget_active(&handle);
                        break;
                    }
                    log.line(&format!(
                        "Deck connected: pid {} {}",
                        connection.client_pid,
                        connection.client_image.display()
                    ));
                    let log = log.clone();
                    scope.spawn(move || {
                        serve_one(config, &log, &connection);
                        pipe::forget_active(&handle);
                        log.line("Deck disconnected; device released");
                    });
                }
                Err(refusal) => {
                    log.line(&refusal);
                    if refusal.contains("another process may own the name") {
                        // Never fight for the pipe name: a squatter means the
                        // service must not serve at all.
                        std::thread::sleep(Duration::from_secs(5));
                    }
                }
            }
        }
        log.line("arcen-usb-service stopping; waiting for sessions to give their devices back");
    });
    log.line("arcen-usb-service stopped");
}

/// Ends a blocked `accept` or a running session so the loop can see
/// `stop`; a session is revoked and ends through its normal path, which
/// restores the tablet's driver.
pub(crate) fn wake() {
    // Served sessions end through their revocation (the Deck reads the
    // notice; the watcher disconnects a Deck that does not); the wait for
    // the next Deck is ended outright.
    let revoked = authority().revoke_any(Revocation::ComponentStopping);
    revoke_current(revoked);
    pipe::abort_listening();
}

fn refuse(connection: &Connection, log: &Log, reason: &str) {
    log.line(&format!("refused: {reason}"));
    let _ = write_frame(&mut connection.writer(), TAG_ERROR, &encode_error(reason));
    // Not a disconnect: the Deck reads the reason before the handle closes.
    connection.handle().cancel();
}

fn serve_one(config: &Config, log: &Log, connection: &Connection) {
    // Nothing is captured on a Windows that may not use the component
    // (not x64, or Windows 10 while it is not qualified there), whoever
    // installed it there.
    if let Some(reason) = super::common::system_refusal() {
        return refuse(connection, log, &reason);
    }
    // Before the lease: only the Deck this service's publisher signed.
    if let Err(reason) = &connection.signed {
        log.line(&format!("not the signed Deck: {reason}"));
        return refuse(connection, log, PROOF_REFUSED);
    }
    // The lease comes first: nothing touches the tablet for a Deck whose
    // console moved while it was verified.
    let revocation = Arc::new(SessionRevocation::new());
    // Granted and published under one AUTHORITY guard (lock order
    // AUTHORITY → CURRENT; nothing takes them the other way round), so a
    // notification cannot revoke the lease before the session can hear it.
    let granted = {
        let mut authority = authority();
        let granted = authority.grant(connection.generation, connection.console_session);
        if let Ok(lease) = &granted {
            current().push((lease.id, Arc::clone(&revocation)));
        }
        granted
    };
    let lease = match granted {
        Ok(lease) => lease,
        Err(refusal) => return refuse(connection, log, &refusal),
    };
    log.line(&format!(
        "lease {} granted for console session {}",
        lease.id, lease.console_session
    ));
    serve_leased(config, log, connection, lease, &revocation);
    authority().release(lease.id);
    current().retain(|(id, _)| *id != lease.id);
}

/// What a connection captured.
struct Captured {
    device: Box<dyn CapturedUsbDevice>,
    /// Forwarded through its HID view (not a tablet).
    forwarded: bool,
    /// Its serial number, when it has one.
    serial: Option<String>,
}

fn serve_leased(
    config: &Config,
    log: &Log,
    connection: &Connection,
    lease: Lease,
    revocation: &Arc<SessionRevocation>,
) {
    let handle = connection.handle();
    let stop = SessionStop {
        // After a revocation notice, only cancel our own I/O so the Deck can
        // still read the notice; the handle closes when the session ends.
        abort: {
            let revocation = Arc::clone(revocation);
            Arc::new(move || {
                if revocation.is_revoked() {
                    handle.cancel();
                } else {
                    handle.abort();
                }
            })
        },
        revocation: Arc::clone(revocation),
    };
    let phase = Mutex::new(OpeningPhase::Request);
    let cleared = AtomicBool::new(false);
    let finished = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Watched from the lease on, so a revocation, the request deadline or
        // a stop also ends the opening's read (#715 R6-02).
        scope.spawn(|| watch(connection, lease, &stop, &phase, &cleared, &finished));
        // Set however the session ends (a panic included), or the scope
        // would wait for the watcher forever with the tablet claimed.
        let _finish = Finish(&finished);
        open_and_serve(config, log, connection, lease, &stop, &phase, &cleared);
    });
}

fn set_phase(phase: &Mutex<OpeningPhase>, next: OpeningPhase) {
    *phase
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
}

/// `Ok` while lease `lease` is held and not revoked; otherwise the reason
/// the Deck is given.
fn still_held(lease: Lease, revocation: &SessionRevocation) -> Result<(), String> {
    if let Some(reason) = revocation.reason() {
        return Err(reason);
    }
    if authority().holds(lease.id) {
        Ok(())
    } else {
        Err("the tablet was released: this Deck's lease is no longer valid".to_owned())
    }
}

/// The connection was refused or ended before it named a device.
struct Ended;

/// The Deck's device request, or `None` for a Deck that names none where
/// an administrator allows it.
fn read_request(
    config: &Config,
    log: &Log,
    connection: &Connection,
    lease: Lease,
    revocation: &SessionRevocation,
) -> Result<Option<CaptureRequest>, Ended> {
    // A current Deck names the device first. One that names none (an older
    // Deck) is served as the shared `SilentDeck` policy says: refused,
    // unless an administrator chose the first tablet (#791).
    let refusal = match connection.arrival_within(SELECT_WAIT, || revocation.is_revoked()) {
        Arrival::Data => match read_select(&mut connection.reader()) {
            Ok(request) => return Ok(Some(request)),
            Err(error) => revocation.reason().unwrap_or(error),
        },
        Arrival::Silent => match config.silent.request() {
            Ok(_) => return Ok(None),
            Err(refusal) => refusal.to_owned(),
        },
        Arrival::Closed => {
            log.line(&format!(
                "lease {}: the Deck went away before naming a device",
                lease.id
            ));
            return Err(Ended);
        }
        Arrival::Interrupted => revocation.reason().unwrap_or_else(|| "stopped".to_owned()),
    };
    refuse(connection, log, &refusal);
    Err(Ended)
}

fn open_and_serve(
    config: &Config,
    log: &Log,
    connection: &Connection,
    lease: Lease,
    stop: &SessionStop,
    phase: &Mutex<OpeningPhase>,
    cleared: &AtomicBool,
) {
    let revocation = &stop.revocation;
    let Ok(request) = read_request(config, log, connection, lease, revocation) else {
        return;
    };
    log.line(&format!(
        "lease {}: {}",
        lease.id,
        request.as_ref().map_or_else(
            || format!("names no device, {ALLOW_UNNAMED_CAPTURE}: the attached tablet"),
            |request| format!("asks for {}", request.describe())
        )
    ));
    set_phase(phase, OpeningPhase::Claim);
    let captured = if config.emulate {
        emulated(request.as_ref())
    } else {
        claim_requested(config, log, request.as_ref(), || {
            still_held(lease, revocation)
        })
    };
    let Captured {
        device,
        forwarded,
        serial,
    } = match captured {
        Ok(captured) => captured,
        Err(error) => return refuse(connection, log, &error),
    };
    // A revocation that raced the bind gives the device back at once: its
    // release hook restores the driver (#715 R6-02).
    if let Err(reason) = still_held(lease, revocation) {
        let outcome = device.release(ReleaseReason::UserSwitch);
        log.line(&format!(
            "lease {}: revoked while binding; device given back ({outcome:?})",
            lease.id
        ));
        return refuse(connection, log, &reason);
    }
    let admitted = if forwarded {
        UsbExporter::forwarded(device)
    } else {
        UsbExporter::new(device)
    };
    let exporter = match admitted {
        Ok(exporter) => Arc::new(exporter),
        Err((refusal, outcome)) => {
            return refuse(
                connection,
                log,
                &format!(
                    "the attached device may not be forwarded: {refusal} (release: {outcome:?})"
                ),
            );
        }
    };
    let codec: Arc<dyn UrbCodec> = Arc::new(ProtocolUrbCodec);
    let backend = if config.emulate { "emulated" } else { "winusb" };
    let info = if request.is_some() {
        ComponentInfo {
            backend: backend.to_owned(),
            select: true,
            hold: true,
            serial,
            version: None,
        }
    } else {
        ComponentInfo::legacy(backend)
    };
    set_phase(phase, OpeningPhase::Serving);
    let outcome = serve_session(
        &exporter,
        &codec,
        &info,
        &mut connection.reader(),
        connection.writer(),
        || cleared.store(true, Ordering::Release),
        stop,
    );
    match outcome {
        Ok(SessionEnd::Closed) => {}
        Ok(SessionEnd::Refused(reason)) => log.line(&format!("session refused: {reason}")),
        Ok(SessionEnd::Revoked(reason)) => log.line(&format!("session revoked: {reason}")),
        Err(error) => log.line(&format!("session failed to start: {error}")),
    }
    // The Deck's and the Pier's logs carry the same counters
    // (`usb.forward.summary`); this is the device's side of them.
    log.line(&format!(
        "forwarding counters route={backend}: {}",
        exporter.forward_counters().tokens()
    ));
    // The last reference: the exporter releases the device, whose release
    // hook restores the tablet's own driver.
    drop(exporter);
}

/// Raises the session's `finished` flag when dropped.
struct Finish<'a>(&'a AtomicBool);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Watches one session from its lease until it finishes: while the request
/// is read, the shared opening rule (a revocation or the request deadline
/// cancels the read; `OpeningPhase::cancels_io`); once serving, the
/// first-request deadline; throughout, the console (a poll that backs up
/// session notifications and is the only signal in console mode) and the
/// verified client process; and a serving session revoked but not ended
/// within [`NOTICE_GRACE`] (its I/O is cancelled, then, after three times
/// that, the client is disconnected).
fn watch(
    connection: &Connection,
    lease: Lease,
    stop: &SessionStop,
    phase: &Mutex<OpeningPhase>,
    cleared: &AtomicBool,
    finished: &AtomicBool,
) {
    let leased = std::time::Instant::now();
    let mut serving_since = None;
    let mut revoked_at = None;
    let mut aborted = false;
    let mut disconnected = false;
    while !finished.load(Ordering::Acquire) {
        let current = *phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // At every step: a cancel reaches only I/O already pending.
        if current.cancels_io(leased.elapsed(), stop.revocation.is_revoked()) {
            connection.handle().cancel();
        }
        if current == OpeningPhase::Serving {
            let since = *serving_since.get_or_insert_with(std::time::Instant::now);
            if !cleared.load(Ordering::Acquire)
                && since.elapsed() >= FIRST_REQUEST_TIMEOUT
                && !aborted
            {
                (stop.abort)();
                aborted = true;
            }
        }
        // SAFETY: no arguments.
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        // Each guard is dropped before the session is revoked.
        let moved = authority().on_console_observed(console);
        revoke_current(moved);
        if connection.client_exited() {
            let exited = authority().revoke(lease.id, Revocation::ClientExited);
            revoke_current(exited.into_iter().collect());
        }
        // Fail closed: a lease the authority no longer holds ends the
        // session even if its revocation was never delivered.
        let held = authority().holds(lease.id);
        if !held && !stop.revocation.is_revoked() {
            stop.revocation
                .revoke("the tablet was released: this Deck's lease is no longer valid");
        }
        if stop.revocation.is_revoked() && current == OpeningPhase::Serving {
            let since = *revoked_at.get_or_insert_with(std::time::Instant::now);
            if since.elapsed() >= NOTICE_GRACE && !aborted {
                (stop.abort)();
                aborted = true;
            }
            if since.elapsed() >= NOTICE_GRACE * 3 && !disconnected {
                connection.handle().abort();
                disconnected = true;
            }
        }
        std::thread::sleep(WATCH_STEP);
    }
}

/// Claims the attached, prepared device `request` names (no request: the
/// first attached tablet, an administrator's choice), and nothing else
/// (`winusb_package::choose_instance`), while `leased` says the lease holds.
fn claim_requested(
    config: &Config,
    log: &Log,
    request: Option<&CaptureRequest>,
    leased: impl Fn() -> Result<(), String>,
) -> Result<Captured, String> {
    let journal = config.journal();
    // Recovery, the choice and the claim run under the journal's one lock,
    // so concurrent sessions never pick the same instance or lose a record.
    // A crashed session's claim is undone first; a live session's is kept.
    let mut held = claim::exclusive();
    if claim::has_stale_claims(&held, &journal) {
        for line in claim::recover_held(&mut held, &journal) {
            log.line(&line);
        }
    }
    // The wait for the lock may have outlived the lease: nothing is bound
    // for a revoked one (#715 R6-02).
    leased()?;
    let request = request
        .cloned()
        .unwrap_or_else(|| CaptureRequest::tablet(None, None));
    let models = Package::prepared_models(&config.packages());
    let attached = super::devices::present_usb_instances()?;
    let claimed: Vec<String> = journal
        .load()?
        .claims
        .iter()
        .map(|claim| claim.instance_id.clone())
        .collect();
    let tablets = if request.ids.is_none() {
        super::devices::pen_tablet_models()
    } else {
        Vec::new()
    };
    let (instance, model) = match choose_instance(&request, &attached, &models, &claimed, &tablets)
    {
        ClaimChoice::Claim { instance_id, model } => (instance_id, model),
        refused => {
            return Err(refused
                .refusal()
                .unwrap_or_else(|| "no device to claim".to_owned()));
        }
    };
    let package = Package::load(&config.packages(), model)?;
    log.line(&format!("claiming {instance}"));
    let path = claim::claim(&mut held, &journal, &package, &instance)?;
    drop(held);
    let hook_log = log.clone();
    let hook_instance = instance.clone();
    let hook_journal = journal.clone();
    let hook: super::winusb::ReleaseHook = Box::new(move |reason| {
        let outcome = claim::release(&hook_journal, &hook_instance);
        hook_log.line(&format!(
            "released {hook_instance} ({reason}): {}",
            outcome
                .as_ref()
                .map_or_else(String::as_str, |()| "driver restored")
        ));
        outcome
    });
    let forwarded = request.kind == CaptureKind::Device;
    WinUsbDevice::open(&path, (model.vendor_id, model.product_id), forwarded, hook)
        .map(|device| Captured {
            device: Box::new(device),
            forwarded,
            serial: instance_serial(&instance).map(str::to_owned),
        })
        .inspect_err(|_| {
            // Opening failed after the swap: put the device back now.
            let _ = claim::release(&journal, &instance);
        })
}

/// Lab only: the emulated device a request names (`gamepad`,
/// `resolve-panel`, `dualsense-ids`; `arcen_usb_bridge::EmulatedHidKind`),
/// played on a loop, or for a tablet request the emulated Intuos5 (or, with
/// `ARCEN_USB_EMULATE_DEVICE=generic-pen`, a generic pen).
#[cfg(feature = "lab-emulate")]
fn emulated(request: Option<&CaptureRequest>) -> Result<Captured, String> {
    if let Some(request) = request.filter(|request| request.kind == CaptureKind::Device) {
        let kind = arcen_usb_bridge::EmulatedHidKind::ALL
            .into_iter()
            .find(|kind| {
                let id = kind.identity();
                request.names(id.vendor_id, id.product_id, Some(kind.serial()))
            })
            .ok_or("no emulated device has these ids")?;
        let (device, handle) = arcen_usb_bridge::SyntheticDevice::emulate(kind.device())
            .map_err(|error| format!("emulated {}: {error:?}", kind.name()))?;
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(3));
                for step in kind.script() {
                    if !handle.deliver_when_polled(
                        kind.input_endpoint(),
                        step.report,
                        Duration::from_secs(30),
                    ) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
            }
        });
        return Ok(Captured {
            device: Box::new(device),
            forwarded: true,
            serial: Some(kind.serial().to_owned()),
        });
    }
    emulated_tablet().map(|device| Captured {
        device,
        forwarded: false,
        serial: None,
    })
}

#[cfg(not(feature = "lab-emulate"))]
fn emulated(request: Option<&CaptureRequest>) -> Result<Captured, String> {
    let _ = request;
    Err("this build has no emulated device".to_owned())
}

/// Lab only: `ARCEN_USB_EMULATE_DEVICE=generic-pen` serves a standard HID
/// pen no host has a dedicated reader for (Q-16) instead of the Intuos5.
#[cfg(feature = "lab-emulate")]
fn emulated_tablet() -> Result<Box<dyn CapturedUsbDevice>, String> {
    if std::env::var("ARCEN_USB_EMULATE_DEVICE").as_deref() == Ok("generic-pen") {
        return emulated_generic_pen();
    }
    let (device, handle) =
        arcen_usb_bridge::SyntheticDevice::emulate(arcen_usb_bridge::WacomIntuos5::default())
            .map_err(|error| format!("emulated tablet: {error:?}"))?;
    // A lab stroke every few seconds, delivered only when the host polls.
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(3));
            for step in arcen_usb_bridge::intuos5_scripted_stroke() {
                if !handle.deliver_when_polled(
                    arcen_usb_bridge::INTUOS5_PEN_IN,
                    step.report.encode().to_vec(),
                    Duration::from_secs(30),
                ) {
                    return;
                }
                std::thread::sleep(arcen_usb_bridge::SCRIPTED_MINIMUM_INTERVAL);
            }
        }
    });
    Ok(Box::new(device))
}

#[cfg(feature = "lab-emulate")]
fn emulated_generic_pen() -> Result<Box<dyn CapturedUsbDevice>, String> {
    let (device, handle) =
        arcen_usb_bridge::SyntheticDevice::emulate(arcen_usb_bridge::GenericPenTablet::default())
            .map_err(|error| format!("emulated generic pen: {error:?}"))?;
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(3));
            for step in arcen_usb_bridge::generic_pen_scripted_stroke() {
                if !handle.deliver_when_polled(
                    arcen_usb_bridge::GENERIC_PEN_IN,
                    step.state.encode().to_vec(),
                    Duration::from_secs(30),
                ) {
                    return;
                }
                std::thread::sleep(arcen_usb_bridge::SCRIPTED_MINIMUM_INTERVAL);
            }
        }
    });
    Ok(Box::new(device))
}
