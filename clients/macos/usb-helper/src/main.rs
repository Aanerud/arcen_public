// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Arcen privileged USB helper.
//!
//! This is the only Arcen macOS component that runs with root privilege, and it
//! exists so that Arcen Deck does not have to. It captures one exact, policy
//! approved USB input device and executes the control and interrupt transfers
//! Deck forwards from the host.
//!
//! See `docs/adr/0011-macos-privileged-usb-helper.md`. Tranche 1 (this file)
//! uses a root-owned Unix socket with peer-uid authentication and is started
//! deliberately by an administrator. Tranche 2 replaces the transport with an
//! `SMAppService` daemon publishing an XPC Mach service pinned by a
//! code-signing requirement, which is what removes the administrator step.
//!
//! Deliberate non-goals for this process: no async runtime, no network
//! transport, no UI, no media, no serialization framework. Every dependency
//! here is part of the root attack surface.

mod capture;
mod frame;
#[cfg(feature = "iousbhost")]
mod iousbhost;
mod proof;
mod registry;

use arcen_secure_dir::{DirPolicy, TrustedDir};
use arcen_usb_bridge::component_ipc::{
    read_opening, CaptureRequest, ComponentInfo, ComponentOpening, SilentDeck, SELECT_WAIT,
    TAG_INFO,
};
use arcen_usb_bridge::component_session::{
    serve_session, SessionEnd, SessionRevocation, SessionStop, UrbCodec,
};
use capture::{Backend, PhysicalDevice};
use frame::{encode_error, write_frame, TAG_ERROR};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// Default rendezvous path; the Deck and the launchd plist name the same one.
///
/// Not under `/var/run`: on macOS that is `root:daemon` 0775 without the sticky bit,
/// so a member of group `daemon` could replace entries there. Every ancestor
/// of this directory is `root:wheel` 0755 and the directory itself is root's
/// 0755 (the Deck must be able to reach the socket), so only root can create,
/// replace or remove anything on the path. `/Library/Application Support`
/// would also do (`root:admin` 0755), but `/private/var/db` is where macOS
/// keeps root daemons' state, next to the IOUSBHost capture marker
/// (`/private/var/db/arcen/state`). The helper creates and verifies the
/// directory at start ([`TrustedDir`]).
const DEFAULT_SOCKET: &str = "/private/var/db/arcen/run/usb-helper.sock";
/// Mode of the socket directory and of `/private/var/db/arcen` if the helper
/// creates it.
const SOCKET_DIRECTORY_MODE: u32 = 0o755;

/// Sessions served at once: one device each, every one with its own marker
/// slot for crash recovery.
const MAX_SESSIONS: usize = 17;

/// Version answers served at once to local users who are not this helper's
/// client now (another user holds the console): each reads one frame for at
/// most [`VERSION_ONLY_WAIT`].
const MAX_VERSION_ONLY: usize = 4;
/// How long such a connection may take to send its query.
const VERSION_ONLY_WAIT: Duration = Duration::from_secs(2);
static VERSION_ONLY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How long one socket write may block before the session is abandoned.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the helper waits for a client's **first** request before abandoning
/// the session.
///
/// Deliberately not a liveness deadline for an established session. A healthy
/// Hard USB session can be completely silent for as long as the operator leaves
/// the tablet alone: the shared exporter's interrupt hold
/// (`arcen_usb_bridge::hold_until_report`) keeps a submitted interrupt
/// transfer pending inside the helper until the device actually reports, so no
/// completion goes back to Deck and Deck sends nothing further. Applying this
/// deadline to an established session would disconnect an idle operator.
///
/// It exists only to bound the one case that has no legitimate form — a client
/// that connects, takes the device, and never asks for anything. Once a first
/// valid request arrives the deadline is removed, and liveness afterwards is
/// the socket's own business: a peer that goes away fails the pump's write,
/// which ends the session.
const FIRST_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// How often an established session checks that its user still owns the
/// console: a session of a user who switched away ends within this.
const CONSOLE_POLL: Duration = Duration::from_millis(500);

/// Who may use the helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientPolicy {
    /// `--allow-uid`: this uid, whoever is at the console.
    Fixed(u32),
    /// Whoever owns the console now. Fast user switching moves the console
    /// to another user: the helper follows it, so the user who switched
    /// away keeps no access to the captured device.
    Console,
}

impl ClientPolicy {
    /// Whether `uid` may connect or go on using the device, given the
    /// console's current owner. Root is never a client.
    fn permits(self, uid: u32, console_owner: impl FnOnce() -> u32) -> bool {
        uid != 0
            && match self {
                Self::Fixed(allowed) => uid == allowed,
                Self::Console => uid == console_owner(),
            }
    }
}

fn main() {
    // Nothing this root process creates is for anyone else. Set before any
    // thread exists, so the socket is unconnectable by others even for the
    // moment between its bind and its explicit mode.
    let _ = rustix::process::umask(arcen_secure_dir::mode(0o077));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse_args(&args) {
        Ok(options) => options,
        Err(error) => fail(&error),
    };
    let Options {
        socket_path,
        allowed_uid,
        backend,
        silent,
        action,
    } = options;
    match action {
        Action::Serve => {}
        Action::Probe => {
            probe(backend);
            return;
        }
        #[cfg(feature = "iousbhost")]
        Action::ProbeIoUsbHost => {
            match iousbhost::probe() {
                Ok(lines) => lines.iter().for_each(|line| println!("{line}")),
                Err(error) => fail(&error),
            }
            return;
        }
        Action::Help => {
            println!(
                "usage: arcen-usb-helper [--socket PATH] [--allow-uid UID] [--backend NAME] \
                 [--allow-unnamed-capture] [--probe]\n\n\
                 Runs the privileged Arcen USB capture helper. Must run as root.\n\
                 --probe captures and immediately releases the device, then exits.\n\
                 --allow-unnamed-capture gives a Deck that names no device (one from before\n\
                 device requests) the first attached tablet; without it, such a Deck is refused.\n\
                 --backend selects the capture backend (this build: {}; default {}).",
                Backend::available().join(", "),
                Backend::COMPILED_DEFAULT.name()
            );
            return;
        }
    }

    // SAFETY: `geteuid` reads process credentials and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if euid != 0 {
        fail("arcen-usb-helper must run as root; it exists so Deck does not have to");
    }

    // A helper that stopped while holding an IOUSBHost capture left a marker;
    // launchd restarts the daemon, and this gives the device back first.
    #[cfg(feature = "iousbhost")]
    iousbhost::recover_at_start();

    let policy = match allowed_uid {
        Some(0) => fail("refusing to authorize root as the client uid"),
        Some(uid) => ClientPolicy::Fixed(uid),
        None => ClientPolicy::Console,
    };

    eprintln!(
        "arcen-usb-helper: capture backend: {} (version {})",
        backend.name(),
        env!("CARGO_PKG_VERSION")
    );
    if silent == SilentDeck::FirstTablet {
        eprintln!(
            "arcen-usb-helper: --allow-unnamed-capture: a Deck that names no device gets the first tablet"
        );
    }
    let gate = proof::ProofGate::start();
    if let Err(error) = serve(Path::new(&socket_path), policy, backend, silent, &gate) {
        fail(&error);
    }
}

/// What one invocation does, decided only after every argument was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Serve,
    Probe,
    #[cfg(feature = "iousbhost")]
    ProbeIoUsbHost,
    Help,
}

#[derive(Debug, PartialEq, Eq)]
struct Options {
    socket_path: String,
    allowed_uid: Option<u32>,
    backend: Backend,
    /// What a Deck that names no device gets (`--allow-unnamed-capture`).
    silent: SilentDeck,
    action: Action,
}

/// Parses the whole command line before anything runs, so an option after
/// `--probe` (`--probe --backend libusb`) still applies to the probe and a
/// bad argument anywhere refuses the invocation. `--help` answers at once.
///
/// # Errors
///
/// Returns a message naming the bad or incomplete argument.
fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        socket_path: DEFAULT_SOCKET.to_owned(),
        allowed_uid: None,
        backend: Backend::COMPILED_DEFAULT,
        silent: SilentDeck::Refused,
        action: Action::Serve,
    };
    let mut values = args.iter();
    while let Some(argument) = values.next() {
        match argument.as_str() {
            "--socket" => {
                options.socket_path = values.next().ok_or("--socket requires a path")?.clone();
            }
            "--allow-uid" => {
                options.allowed_uid = Some(
                    values
                        .next()
                        .and_then(|value| value.parse().ok())
                        .ok_or("--allow-uid requires a numeric uid")?,
                );
            }
            "--backend" => {
                options.backend =
                    Backend::parse(values.next().ok_or("--backend requires a name")?)?;
            }
            "--allow-unnamed-capture" => options.silent = SilentDeck::FirstTablet,
            "--probe" => options.action = Action::Probe,
            #[cfg(feature = "iousbhost")]
            "--probe-iousbhost" => options.action = Action::ProbeIoUsbHost,
            "-h" | "--help" => {
                options.action = Action::Help;
                return Ok(options);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(options)
}

fn fail(message: &str) -> ! {
    eprintln!("arcen-usb-helper: {message}");
    std::process::exit(1);
}

/// Owner of the current console session (`loginwindow` gives `/dev/console`
/// to the user at the console, and back to root at the login window); root
/// when it cannot be read, which permits nobody.
fn console_owner_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/dev/console").map_or(0, |metadata| metadata.uid())
}

/// Captures and immediately releases, proving privilege and profile match
/// without opening a socket.
fn probe(backend: Backend) {
    match PhysicalDevice::capture(backend, &CaptureRequest::tablet(None, None), 0, &[]) {
        Ok((device, _, _)) => {
            let id = device.identity();
            println!(
                "arcen-usb-helper probe backend={} device={:04x}:{:04x} bcd={:04x} capture=ok",
                backend.name(),
                id.vendor_id,
                id.product_id,
                id.bcd_device
            );
            device.shutdown();
            drop(device);
            println!("arcen-usb-helper probe release=ok");
        }
        Err(error) => {
            eprintln!(
                "arcen-usb-helper probe backend={} failed: {error}",
                backend.name()
            );
            std::process::exit(1);
        }
    }
}

/// Splits a socket path into its directory and its entry name.
///
/// # Errors
///
/// Refuses a relative path, a path ending in `..`, or a name that is not
/// valid UTF-8.
fn socket_location(socket_path: &Path) -> Result<(PathBuf, String), String> {
    let invalid = || format!("{} is not a valid socket path", socket_path.display());
    if !socket_path.is_absolute() {
        return Err(format!("{} is not an absolute path", socket_path.display()));
    }
    let directory = socket_path.parent().ok_or_else(invalid)?;
    let name = socket_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?;
    arcen_secure_dir::check_entry_name(name)?;
    Ok((directory.to_path_buf(), name.to_owned()))
}

fn serve(
    socket_path: &Path,
    policy: ClientPolicy,
    backend: Backend,
    silent: SilentDeck,
    gate: &proof::ProofGate,
) -> Result<(), String> {
    // The directory is verified from `/` down and pinned, and the socket is
    // bound, given its mode and handed to the client uid relative to it: no
    // `chmod` or `chown` follows a path anyone but root could change, and a
    // stale entry is removed only if it is genuinely a socket.
    let (directory, name) = socket_location(socket_path)?;
    let directory = TrustedDir::create(
        &directory,
        DirPolicy {
            owner_uid: 0,
            mode: SOCKET_DIRECTORY_MODE,
        },
        SOCKET_DIRECTORY_MODE,
    )
    .map_err(|error| format!("socket directory {}: {error}", directory.display()))?;
    // The peer-uid check is the real gate. A fixed client gets a socket
    // only it can connect to; for the console's owner, who changes with
    // fast user switching, the socket stays root's (0666) so no user owns
    // the inode and can change its mode or ACL to keep the next one out.
    let listener = match policy {
        ClientPolicy::Fixed(uid) => directory.bind_socket(&name, uid),
        ClientPolicy::Console => directory.bind_socket_for_any_peer(&name),
    }
    .map_err(|error| format!("bind {}: {error}", socket_path.display()))?;

    match policy {
        ClientPolicy::Fixed(uid) => eprintln!(
            "arcen-usb-helper: listening on {} for uid {uid}",
            socket_path.display()
        ),
        ClientPolicy::Console => eprintln!(
            "arcen-usb-helper: listening on {} for the console user (now uid {})",
            socket_path.display(),
            console_owner_uid()
        ),
    }

    std::thread::scope(|scope| {
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(stream) => stream,
                Err(error) => {
                    eprintln!("arcen-usb-helper: accept failed: {error}");
                    continue;
                }
            };
            let uid = match peer_uid(&stream) {
                Ok(uid) if policy.permits(uid, console_owner_uid) => uid,
                // Not this helper's client now (another user holds the
                // console, or the login window does): a Deck of that user
                // may still ask which version runs, so that it does not
                // take a refusal for an outdated helper and restart the
                // daemon under the console's user. The version is answered;
                // nothing is captured.
                Ok(uid) if uid != 0 => {
                    match VersionOnlyTurn::take() {
                        Some(turn) => {
                            scope.spawn(move || {
                                let _turn = turn;
                                match answer_version_only(&stream, backend.name()) {
                                    Ok(true) => eprintln!(
                                        "arcen-usb-helper: version asked by uid {uid}, not the client now; answered, nothing captured"
                                    ),
                                    Ok(false) | Err(_) => eprintln!(
                                        "arcen-usb-helper: rejected connection from uid {uid}"
                                    ),
                                }
                            });
                        }
                        None => eprintln!("arcen-usb-helper: rejected connection from uid {uid}"),
                    }
                    continue;
                }
                Ok(uid) => {
                    eprintln!("arcen-usb-helper: rejected connection from uid {uid}");
                    continue;
                }
                Err(error) => {
                    eprintln!("arcen-usb-helper: could not read peer credentials: {error}");
                    continue;
                }
            };
            let Some(slot) = take_slot() else {
                eprintln!("arcen-usb-helper: refusing a connection: {MAX_SESSIONS} sessions run");
                let _ = write_frame(
                    &mut &stream,
                    TAG_ERROR,
                    &encode_error(&format!(
                        "the privileged USB helper already serves {MAX_SESSIONS} devices"
                    )),
                );
                continue;
            };
            let permitted = move || policy.permits(uid, console_owner_uid);
            let socket = NEXT_SOCKET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let caller = Caller { gate, socket, uid };
            scope.spawn(move || {
                if let Err(error) =
                    handle_client(&stream, backend, silent, permitted, slot, &caller)
                {
                    eprintln!("arcen-usb-helper: session ended: {error}");
                    let _ = write_frame(&mut &stream, TAG_ERROR, &encode_error(&error));
                }
                free_slot(slot);
                eprintln!("arcen-usb-helper: device released (session slot {slot})");
            });
        }
    });
    Ok(())
}

/// Numbers each accepted connection, so an identity proof is bound to the
/// one it was asked on.
static NEXT_SOCKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Who a connection is, for its identity proof (#712 R5-09).
struct Caller<'a> {
    gate: &'a proof::ProofGate,
    socket: u64,
    uid: u32,
}

/// One running session: its marker slot, and the registry ID of the device
/// it holds once captured.
#[derive(Debug, Clone, Copy)]
struct Session {
    slot: usize,
    registry_id: Option<u64>,
}

/// The running sessions. Captures run one at a time under this lock, so two
/// sessions never take one device.
static SESSIONS: Mutex<Vec<Session>> = Mutex::new(Vec::new());

fn sessions() -> std::sync::MutexGuard<'static, Vec<Session>> {
    SESSIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The lowest free marker slot, now taken.
fn take_slot() -> Option<usize> {
    let mut sessions = sessions();
    let slot =
        (0..MAX_SESSIONS).find(|slot| !sessions.iter().any(|session| session.slot == *slot))?;
    sessions.push(Session {
        slot,
        registry_id: None,
    });
    Some(slot)
}

fn free_slot(slot: usize) {
    sessions().retain(|session| session.slot != slot);
}

/// Revokes the session once `permitted` turns false, checking every
/// [`CONSOLE_POLL`] until `done` is dropped (an idle session sends no
/// request to check on), and shuts its socket down shortly after the notice.
fn revoke_when_not_permitted(
    stream: &UnixStream,
    permitted: impl Fn() -> bool + Send + 'static,
    revocation: Arc<SessionRevocation>,
) -> Result<std::sync::mpsc::Sender<()>, String> {
    let socket = stream
        .try_clone()
        .map_err(|error| format!("clone socket: {error}"))?;
    let (done, until) = std::sync::mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("session-owner".to_owned())
        .spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                until.recv_timeout(CONSOLE_POLL)
            {
                if !permitted() {
                    eprintln!("arcen-usb-helper: the client no longer owns the console; ending the session");
                    revocation.revoke("the device was released: the client no longer owns the console");
                    // The notice had its moment; a Deck that stopped reading
                    // loses the session anyway.
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = socket.shutdown(std::net::Shutdown::Both);
                    return;
                }
            }
        })
        .map_err(|error| format!("start the session-owner thread: {error}"))?;
    Ok(done)
}

/// Reads the connecting process's effective uid from the socket itself.
///
/// Uses `getpeereid`, never the peer's pid: a pid can be reused between the
/// check and its use, which is the classic local privilege-escalation race.
fn peer_uid(stream: &UnixStream) -> Result<u32, String> {
    use std::os::fd::AsRawFd;
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: both out-params are initialized locals, and the fd stays owned by
    // `stream` for the duration of the call.
    let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(uid)
}

/// A reader that checks, before every read, that its client still owns the
/// console: a user who switched away loses the device at once, not at the
/// next poll.
struct PermittedReader<'a, P: Fn() -> bool> {
    stream: &'a UnixStream,
    permitted: P,
    revocation: &'a SessionRevocation,
}

impl<P: Fn() -> bool> std::io::Read for PermittedReader<'_, P> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if !(self.permitted)() {
            self.revocation
                .revoke("the device was released: the client no longer owns the console");
            return Ok(0);
        }
        std::io::Read::read(&mut self.stream, buffer)
    }
}

/// Waits (up to the socket's read timeout) for the Deck's first byte
/// without taking it: `Ok(false)` when the Deck closed the connection.
fn peek_byte(stream: &UnixStream) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut first = [0_u8; 1];
    loop {
        // SAFETY: `first` is a live one-byte buffer for the whole call, and
        // the descriptor belongs to `stream`, which outlives it.
        let read = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                first.as_mut_ptr().cast(),
                first.len(),
                libc::MSG_PEEK,
            )
        };
        if read >= 0 {
            return Ok(read > 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// What the Deck asks for: a current Deck writes its request (a device,
/// or this helper's version) the moment it connects; an older one sends
/// nothing until the hello and gets the first attached tablet, as before.
fn read_request(stream: &UnixStream) -> Result<Option<ComponentOpening>, String> {
    stream
        .set_read_timeout(Some(SELECT_WAIT))
        .map_err(|error| format!("set socket read timeout: {error}"))?;
    let request = match peek_byte(stream) {
        Ok(true) => Some(read_opening(&mut &*stream)?),
        Ok(false) => return Err("the Deck closed the connection".to_owned()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            None
        }
        Err(error) => return Err(format!("read the Deck's request: {error}")),
    };
    stream
        .set_read_timeout(Some(FIRST_REQUEST_TIMEOUT))
        .map_err(|error| format!("set socket read timeout: {error}"))?;
    Ok(request)
}

/// One of [`MAX_VERSION_ONLY`] version answers to a local user who is not
/// the client now, given back when dropped.
struct VersionOnlyTurn;

impl VersionOnlyTurn {
    fn take() -> Option<Self> {
        use std::sync::atomic::Ordering;
        // Not `fetch_update` (deprecated by Rust 1.99) nor `try_update`
        // (stable only from 1.95, above the MSRV).
        let mut running = VERSION_ONLY.load(Ordering::Acquire);
        while running < MAX_VERSION_ONLY {
            match VERSION_ONLY.compare_exchange_weak(
                running,
                running + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(actual) => running = actual,
            }
        }
        None
    }
}

impl Drop for VersionOnlyTurn {
    fn drop(&mut self) {
        VERSION_ONLY.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Answers a version query ([`ComponentOpening::Query`]) with this helper's
/// version and its capture backend.
fn answer_version(stream: &UnixStream, backend: &str) -> Result<(), String> {
    let info = ComponentInfo {
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..ComponentInfo::legacy(backend)
    };
    write_frame(&mut &*stream, TAG_INFO, &info.encode())
        .map_err(|error| format!("answer the version: {error}"))
}

/// A connection from a local user who is not the client now: a version
/// query is answered and nothing else is (a device request gets no answer
/// and the connection closes). Returns whether it was a query.
fn answer_version_only(stream: &UnixStream, backend: &str) -> Result<bool, String> {
    stream
        .set_read_timeout(Some(VERSION_ONLY_WAIT))
        .and_then(|()| stream.set_write_timeout(Some(VERSION_ONLY_WAIT)))
        .map_err(|error| format!("set socket timeouts: {error}"))?;
    match read_opening(&mut &*stream) {
        Ok(ComponentOpening::Query) => answer_version(stream, backend).map(|()| true),
        Ok(ComponentOpening::Select(_)) | Err(_) => Ok(false),
    }
}

/// The device a Deck's connection captures: the one it named, or, for a Deck
/// that named none, what `silent` allows (#712 R5-09).
fn asked_for(
    request: Option<&CaptureRequest>,
    silent: SilentDeck,
) -> Result<CaptureRequest, String> {
    match request {
        Some(request) => Ok(request.clone()),
        None => silent.request().map_err(|refusal| {
            eprintln!("arcen-usb-helper: refusing a Deck that named no device");
            refusal.to_owned()
        }),
    }
}

/// Serves one Deck connection through the shared component session
/// (`arcen_usb_bridge::component_session`): the device it asked for is
/// captured, served, and released on every exit path.
fn handle_client(
    stream: &UnixStream,
    backend: Backend,
    silent: SilentDeck,
    permitted: impl Fn() -> bool + Clone + Send + 'static,
    slot: usize,
    caller: &Caller<'_>,
) -> Result<(), String> {
    let revocation = Arc::new(SessionRevocation::new());
    // Before the device is captured, so a session is never without it.
    let _revoke = revoke_when_not_permitted(stream, permitted.clone(), Arc::clone(&revocation))?;
    let request = match read_request(stream)? {
        // A Deck checking that the helper launchd runs is the one it ships
        // with: the version, and no capture.
        Some(ComponentOpening::Query) => {
            eprintln!("arcen-usb-helper: version asked (slot {slot})");
            return answer_version(stream, backend.name());
        }
        Some(ComponentOpening::Select(request)) => Some(request),
        None => None,
    };
    let asked = asked_for(request.as_ref(), silent)?;
    // Before anything is captured: only for the signed Deck of this user.
    caller.gate.prove(stream, caller.socket, caller.uid)?;
    eprintln!(
        "arcen-usb-helper: client connected (slot {slot}); {} with {}",
        request.as_ref().map_or_else(
            || "an older Deck, --allow-unnamed-capture: capturing the first tablet".to_owned(),
            |request| format!("capturing {}", request.describe())
        ),
        backend.name()
    );
    let (device, serial) = {
        // One capture at a time: the devices other sessions hold are known.
        let mut running = sessions();
        let held: Vec<u64> = running
            .iter()
            .filter_map(|session| session.registry_id)
            .collect();
        let (device, registry_id, serial) = PhysicalDevice::capture(backend, &asked, slot, &held)?;
        if let Some(session) = running.iter_mut().find(|session| session.slot == slot) {
            session.registry_id = registry_id;
        }
        (device, serial)
    };
    let identity = device.identity().clone();
    eprintln!(
        "arcen-usb-helper: captured {:04x}:{:04x} with {}",
        identity.vendor_id,
        identity.product_id,
        backend.name()
    );
    let exporter = Arc::new(device.into_exporter());
    let info = if request.is_some() {
        ComponentInfo {
            backend: backend.name().to_owned(),
            select: true,
            hold: true,
            serial,
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        }
    } else {
        ComponentInfo::legacy(backend.name())
    };
    let writer = stream
        .try_clone()
        .map_err(|error| format!("clone socket: {error}"))?;
    // A client that never reads would otherwise leave the writer blocked
    // forever, with the device held. These must succeed.
    writer
        .set_write_timeout(Some(WRITE_TIMEOUT))
        .map_err(|error| format!("set socket write timeout: {error}"))?;
    let abort_socket = stream
        .try_clone()
        .map_err(|error| format!("clone socket: {error}"))?;
    let abort: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = abort_socket.shutdown(std::net::Shutdown::Both);
    });
    let codec: Arc<dyn UrbCodec> = Arc::new(arcen_protocol::usb_component::ProtocolUrbCodec);
    let mut reader = PermittedReader {
        stream,
        permitted,
        revocation: &revocation,
    };
    let outcome = serve_session(
        &exporter,
        &codec,
        &info,
        &mut reader,
        writer,
        // A real client has asked for something: an established session may
        // be silent for as long as the device is idle.
        || {
            let _ = stream.set_read_timeout(None);
        },
        &SessionStop {
            abort,
            revocation: Arc::clone(&revocation),
        },
    );
    // The Deck's and the Pier's logs carry the same counters
    // (`usb.forward.summary`); this is the device's side of them.
    eprintln!(
        "arcen-usb-helper: forwarding counters {:04x}:{:04x}: {}",
        identity.vendor_id,
        identity.product_id,
        exporter.forward_counters().tokens()
    );
    // Dropping the last reference releases the device exactly once.
    drop(exporter);
    match outcome? {
        SessionEnd::Closed => Ok(()),
        SessionEnd::Refused(reason) | SessionEnd::Revoked(reason) => Err(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_who_is_not_the_client_gets_the_version_and_nothing_else() {
        use arcen_usb_bridge::component_ipc::{read_query_answer, TAG_QUERY, TAG_SELECT};
        let (mut deck, helper) = UnixStream::pair().expect("socket pair");
        write_frame(&mut deck, TAG_QUERY, &[]).expect("query");
        assert_eq!(answer_version_only(&helper, "iousbhost"), Ok(true));
        let info = read_query_answer(&mut deck).expect("the version is answered");
        assert_eq!(info.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));

        // A device request from such a user is not served: no answer at all.
        let (mut deck, helper) = UnixStream::pair().expect("socket pair");
        write_frame(&mut deck, TAG_SELECT, &[0; 4]).expect("request");
        assert_eq!(answer_version_only(&helper, "iousbhost"), Ok(false));
        drop(helper);
        assert!(read_query_answer(&mut deck).is_none());
    }

    #[test]
    fn version_only_answers_are_bounded() {
        let turns: Vec<_> = std::iter::from_fn(VersionOnlyTurn::take).take(10).collect();
        assert_eq!(turns.len(), MAX_VERSION_ONLY);
        assert!(VersionOnlyTurn::take().is_none());
        drop(turns);
        assert!(VersionOnlyTurn::take().is_some());
    }

    #[test]
    fn the_default_socket_lives_in_a_directory_only_root_can_change() {
        assert!(!DEFAULT_SOCKET.starts_with("/var/"));
        assert!(!DEFAULT_SOCKET.starts_with("/private/var/run"));
        assert_eq!(
            socket_location(Path::new(DEFAULT_SOCKET)),
            Ok((
                PathBuf::from("/private/var/db/arcen/run"),
                "usb-helper.sock".to_owned()
            ))
        );
        // `sun_path` holds 104 bytes.
        assert!(DEFAULT_SOCKET.len() < 104);
    }

    #[test]
    fn the_launchd_plist_starts_the_helper_on_the_default_socket() {
        let plist = include_str!("../../../../packaging/macos/tech.arcen.deck.usbhelper.plist");
        assert!(
            plist.contains(&format!("<string>{DEFAULT_SOCKET}</string>")),
            "the plist must pass --socket {DEFAULT_SOCKET}"
        );
        assert!(!plist.contains("/var/run/"));
    }

    #[test]
    fn the_backend_is_iousbhost_only_in_an_iousbhost_build() {
        if cfg!(feature = "iousbhost") {
            assert_eq!(Backend::COMPILED_DEFAULT.name(), "iousbhost");
            assert_eq!(Backend::available(), vec!["libusb", "iousbhost"]);
            assert_eq!(
                Backend::parse("iousbhost").map(Backend::name),
                Ok("iousbhost")
            );
        } else {
            assert_eq!(Backend::COMPILED_DEFAULT, Backend::Libusb);
            assert_eq!(Backend::available(), vec!["libusb"]);
            let refusal = Backend::parse("iousbhost").expect_err("not in this build");
            assert!(refusal.contains("this build has: libusb"), "{refusal}");
        }
        assert_eq!(Backend::parse("libusb"), Ok(Backend::Libusb));
        assert!(Backend::parse("rusb").is_err());
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|&argument| argument.to_owned()).collect()
    }

    #[test]
    fn probe_runs_after_every_argument_is_read() {
        let options = parse_args(&args(&["--probe", "--backend", "libusb"])).expect("valid");
        assert_eq!(options.action, Action::Probe);
        assert_eq!(options.backend, Backend::Libusb);
        let options = parse_args(&args(&["--backend", "libusb", "--probe"])).expect("valid");
        assert_eq!(
            (options.action, options.backend),
            (Action::Probe, Backend::Libusb)
        );
        let options = parse_args(&args(&["--probe"])).expect("valid");
        assert_eq!(options.backend, Backend::COMPILED_DEFAULT);
        // A bad argument after --probe refuses the run instead of being ignored.
        assert!(parse_args(&args(&["--probe", "--backend", "nope"])).is_err());
        assert!(parse_args(&args(&["--probe", "--bogus"])).is_err());
        assert!(parse_args(&args(&["--probe", "--backend"])).is_err());
        assert_eq!(
            parse_args(&args(&["--socket", "/x/y.sock", "--allow-uid", "501"])),
            Ok(Options {
                socket_path: "/x/y.sock".to_owned(),
                allowed_uid: Some(501),
                backend: Backend::COMPILED_DEFAULT,
                silent: SilentDeck::Refused,
                action: Action::Serve,
            })
        );
    }

    #[test]
    fn the_console_policy_follows_the_console_and_never_admits_root() {
        let console = ClientPolicy::Console;
        assert!(console.permits(501, || 501));
        // Fast user switching: uid 502 now owns the console, 501 is out.
        assert!(!console.permits(501, || 502));
        assert!(console.permits(502, || 502));
        // The login window (console owned by root) admits nobody.
        assert!(!console.permits(0, || 0));
        assert!(!console.permits(501, || 0));
        let fixed = ClientPolicy::Fixed(501);
        assert!(fixed.permits(501, || 502));
        assert!(!fixed.permits(502, || 502));
        assert!(!ClientPolicy::Fixed(0).permits(0, || 0));
        assert_eq!(
            parse_args(&args(&[])).map(|options| options.allowed_uid),
            Ok(None)
        );
    }

    /// A Deck that names no device captures nothing unless the helper was
    /// started for older Decks (#712 R5-09).
    #[test]
    fn a_deck_that_names_no_device_captures_nothing_by_default() {
        let options = parse_args(&args(&[])).expect("valid");
        assert_eq!(options.silent, SilentDeck::Refused);
        assert_eq!(
            asked_for(None, options.silent),
            Err(arcen_usb_bridge::component_ipc::SILENT_DECK_REFUSED.to_owned())
        );
        let named = CaptureRequest::tablet(Some((0x056a, 0x0027)), None);
        assert_eq!(asked_for(Some(&named), options.silent), Ok(named.clone()));
        let options = parse_args(&args(&["--allow-unnamed-capture"])).expect("valid");
        assert_eq!(
            asked_for(None, options.silent),
            Ok(CaptureRequest::tablet(None, None))
        );
    }

    #[test]
    fn socket_paths_must_be_absolute_with_a_plain_name() {
        assert!(socket_location(Path::new("usb-helper.sock")).is_err());
        assert!(socket_location(Path::new("/private/var/db/arcen/run/..")).is_err());
        assert!(socket_location(Path::new("/")).is_err());
    }
}
