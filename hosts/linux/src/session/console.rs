// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Joining the user's console session (ADR 0025): the Linux adapter.
//!
//! Every decision is `arcen_session::console_session`'s. This module only
//! reads what the system says (logind's sessions, a session's processes and
//! X authority, evdev and udev, RandR) and does what the decisions ask:
//! complete a remote-first sign-in through GDM's login screen, keep the
//! desk's monitors blank and its input disabled while a Deck is attached,
//! and hand the console back locked. Nothing here starts an X server or a
//! desktop, and nothing ends the user's session.

use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use arcen_session::console_session::{
    self as model, greeter_token, logind_read, ConsoleNotice, ConsoleRefusal, ConsoleSessionFact,
    ForeignService, InputDeviceFact, SessionRead, SessionsUnreadable,
};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use x11rb::connection::Connection as _;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::rust_connection::{DefaultStream, RustConnection};

use crate::logging::target;

const LOGINCTL: &str = "/usr/bin/loginctl";
const BUSCTL: &str = "/usr/bin/busctl";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
/// What a console decision reads of every logind session.
const SESSION_PROPERTIES: &str =
    "Id,User,Name,Seat,VTNr,TTY,Class,Type,State,Active,Remote,Service,LockedHint,Leader,Desktop";
const MAX_ENVIRON_BYTES: u64 = 256 * 1024;
const MAX_XAUTHORITY_BYTES: u64 = 64 * 1024;
/// Where the launcher records what it changed on the console, so a Pier
/// that lost its launcher can still hand the console back.
pub(crate) const PRIVACY_JOURNAL: &str = "/run/arcen/console-privacy.json";
/// Where the launcher of a joined Wayland session records the session it
/// may bring forward or unlock (S4b), so a Pier that lost its launcher
/// locks it.
pub(crate) const WAYLAND_JOIN_JOURNAL: &str = "/run/arcen/console-wayland-join.json";
/// The record of a stranded login screen's replacement in progress (#622,
/// shared `login_screen::ReplacementRecord`): a Pier stopped mid-way (a
/// restart, an upgrade, a crash) finishes it at its next start.
pub(crate) const LOGIN_SCREEN_REPLACEMENT_JOURNAL: &str =
    "/run/arcen/login-screen-replacement.json";
/// How long a remote-first sign-in may take from token to a running
/// session of the user.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long, after a remote-first sign-in, GDM may take to finish the login
/// screen that took it (it ends a few seconds after the session starts).
const SIGN_IN_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the signed-in session must stay in front, with that login
/// screen gone, before it counts as settled (GDM puts a new login screen
/// in front about a second after the old one ends when it loses the race).
const SIGN_IN_SETTLE: Duration = Duration::from_secs(2);
/// A display manager that keeps its login screen: the session counts as
/// settled after this long in front.
const SIGN_IN_KEEPS_GREETER: Duration = Duration::from_secs(8);
/// How often the signed-in session is brought back in front of a new login
/// screen before the sign-in gives up.
const SIGN_IN_BRING_FORWARD_ATTEMPTS: u32 = 3;
/// How long a remote-first sign-in waits for the login screen's shell
/// (GDM restarted, or a login screen brought to its terminal).
const LOGIN_SCREEN_READY: Duration = Duration::from_secs(15);
/// How often a sign-in brings a login screen that lost its terminal switch
/// to its terminal.
const LOGIN_SCREEN_BRING_ATTEMPTS: u32 = 2;
/// A login screen's shell takes the sign-in token only once its login
/// dialog listens; one that started a moment ago may not yet. While the
/// token is unspent it is given again after this long.
const TOKEN_RESEND_AFTER: Duration = Duration::from_secs(5);
/// How long a login screen that dropped a sign-in is given to fail the
/// conversation it restarted with the spent token, show the failure and
/// reset (GNOME shows a message for about a second, then starts over),
/// before it is handed the sign-in again.
const HAND_AGAIN_AFTER: Duration = Duration::from_secs(3);
const TOKEN_RESENDS: u32 = 3;
/// How often the Pier looks for a login screen left without its terminal.
const LOGIN_SCREEN_WATCH_TICK: Duration = Duration::from_secs(2);
/// How long a joined session's X display may take to answer (a session the
/// login screen just started).
const DISPLAY_TIMEOUT: Duration = Duration::from_secs(15);
/// How long handing back waits for the lock screen before the monitors
/// come back regardless.
const LOCK_SCREEN_TIMEOUT: Duration = Duration::from_secs(4);

pub(crate) fn safe_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 64
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

async fn bounded_output(command: Command) -> Option<std::process::Output> {
    bounded_output_within(command, COMMAND_TIMEOUT).await
}

pub(crate) async fn bounded_output_within(
    mut command: Command,
    timeout: Duration,
) -> Option<std::process::Output> {
    command
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    match tokio::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) if output.status.success() => Some(output),
        _ => None,
    }
}

/// Every logind session, as facts, or why logind's answer cannot be used
/// (`console_session::logind_read`). An unreadable answer is never an
/// empty list: only a complete read proves that nobody holds a session.
pub(crate) async fn read_sessions() -> SessionRead {
    read_sessions_from(&[LOGINCTL], COMMAND_TIMEOUT).await
}

/// `loginctl` is the program and any arguments that come before its own
/// (a test runs a script through `/bin/sh`).
async fn read_sessions_from(loginctl: &[&str], timeout: Duration) -> SessionRead {
    let read = async {
        let listed = list_sessions(loginctl, timeout).await?;
        let mut described = Vec::with_capacity(listed.len());
        for session in &listed {
            described.push(describe_session(loginctl, timeout, &session.id).await);
        }
        // A session that could not be described may have ended meanwhile:
        // only logind's next list can say so.
        let relisted = if described.iter().any(Option::is_none) {
            Some(list_sessions(loginctl, timeout).await?)
        } else {
            None
        };
        logind_read::assemble(&listed, &described, relisted.as_deref())
    }
    .await;
    if let Err(unreadable) = &read {
        tracing::debug!(
            target: target::SESSION,
            logind = unreadable.token(),
            "logind's sessions could not be read; nothing is decided from them"
        );
    }
    read
}

async fn list_sessions(
    loginctl: &[&str],
    timeout: Duration,
) -> Result<Vec<logind_read::ListedSession>, SessionsUnreadable> {
    let mut list = loginctl_command(loginctl);
    list.args(["list-sessions", "--no-legend", "--no-pager"]);
    let output = bounded_output_within(list, timeout)
        .await
        .ok_or(SessionsUnreadable::ListFailed)?;
    let text = String::from_utf8(output.stdout).map_err(|_| SessionsUnreadable::ListGarbled)?;
    logind_read::parse_session_list(&text)
}

fn loginctl_command(loginctl: &[&str]) -> Command {
    let (program, before) = loginctl.split_first().unwrap_or((&LOGINCTL, &[]));
    let mut command = Command::new(program);
    command.args(before);
    command
}

/// What `loginctl show-session` prints for `session_id`, or `None` when
/// it failed, timed out or printed something that is not text.
async fn describe_session(
    loginctl: &[&str],
    timeout: Duration,
    session_id: &str,
) -> Option<String> {
    if !safe_session_id(session_id) {
        return None;
    }
    let mut show = loginctl_command(loginctl);
    show.args(["show-session", session_id]);
    for property in SESSION_PROPERTIES.split(',') {
        show.args(["-p", property]);
    }
    let output = bounded_output_within(show, timeout).await?;
    String::from_utf8(output.stdout).ok()
}

pub(crate) async fn session_fact(session_id: &str) -> Option<ConsoleSessionFact> {
    session_fact_from(&SYSTEM_LOGIND, session_id).await
}

async fn session_fact_from(logind: &Logind<'_>, session_id: &str) -> Option<ConsoleSessionFact> {
    let description = describe_session(logind.loginctl, logind.timeout, session_id).await?;
    ConsoleSessionFact::from_properties(&description).filter(|fact| fact.id == session_id)
}

/// Where the adapter asks logind (a test stands in its own `loginctl` and
/// state directory).
struct Logind<'a> {
    /// The program and any arguments before `loginctl`'s own.
    loginctl: &'a [&'a str],
    /// The directory where logind keeps a state file for every session.
    sessions_dir: &'a str,
    timeout: Duration,
}

const SYSTEM_LOGIND: Logind<'static> = Logind {
    loginctl: &[LOGINCTL],
    sessions_dir: LOGIND_SESSIONS,
    timeout: COMMAND_TIMEOUT,
};

/// The system service a cgroup path (`/proc/<pid>/cgroup`) puts a process
/// in: the first `<name>.service` below `system.slice`, or `None` (a user
/// session's scope, the user's own manager, the root slice).
fn system_service_unit(cgroup: &str) -> Option<String> {
    cgroup.lines().find_map(|line| {
        // cgroup v2 (`0::/path`) or the systemd hierarchy of v1.
        let path = line
            .strip_prefix("0::")
            .or_else(|| line.split_once(":name=systemd:").map(|(_, path)| path))?;
        let mut components = path.split('/').skip_while(|c| *c != "system.slice").skip(1);
        components
            .find(|component| component.ends_with(".service"))
            .map(str::to_owned)
    })
}

fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after) = stat.rsplit_once(')')?;
    after.split_whitespace().nth(1)?.parse().ok()
}

fn process_name(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|comm| comm.trim().to_owned())
}

/// The system service a process started by systemd belongs to: its
/// `INVOCATION_ID` (set by systemd for every service process) matched
/// against systemd's own record of each unit's current invocation
/// (`/run/systemd/units/invocation:<unit>`).
fn invoked_unit(pid: u32) -> Option<String> {
    let invocation = environ_value(pid, "INVOCATION_ID")?;
    if invocation.len() != 32 || !invocation.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    std::fs::read_dir("/run/systemd/units")
        .ok()?
        .flatten()
        .find_map(|entry| {
            let name = entry
                .file_name()
                .to_str()?
                .strip_prefix("invocation:")?
                .to_owned();
            let target = std::fs::read_link(entry.path()).ok()?;
            (name.ends_with(".service") && target.to_str() == Some(invocation.as_str()))
                .then_some(name)
        })
}

/// What the host says started `fact`'s session: its PAM service, and the
/// system service of its leader or of the leader's nearest ancestor in
/// one, with that process's name. Read only to name another
/// remote-desktop service in a refusal and in the Pier's log.
pub(crate) fn foreign_service(fact: &ConsoleSessionFact) -> ForeignService {
    let mut pid = fact.leader;
    let mut starter = None;
    for _ in 0..16 {
        if pid <= 1 {
            break;
        }
        if let Some(unit) = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .ok()
            .as_deref()
            .and_then(system_service_unit)
        {
            starter = Some((unit, process_name(pid)));
            break;
        }
        let Some(parent) = parent_pid(pid) else {
            break;
        };
        if parent == 1 {
            // Started by systemd itself (a service with `PAMName=`): logind
            // moved it into the session's scope, and its unit is the one
            // whose invocation it belongs to.
            starter = invoked_unit(pid).map(|unit| (unit, process_name(pid)));
            break;
        }
        pid = parent;
    }
    let (unit, process) = starter.map_or((None, None), |(unit, process)| (Some(unit), process));
    ForeignService::new(&fact.service, unit.as_deref(), process.as_deref())
}

/// The notice for `refusal` of a sign-in of `uid`: when another
/// remote-desktop service holds the workstation, it names that service as
/// the host reports it, and logs what it found.
pub(crate) fn notice_for(refusal: ConsoleRefusal, read: &SessionRead, uid: u32) -> ConsoleNotice {
    let sessions = match read {
        Ok(sessions) => sessions,
        Err(unreadable) => {
            tracing::warn!(
                target: target::SESSION,
                reason_class = refusal.token(),
                logind = unreadable.token(),
                "logind's sessions could not be read; the sign-in is refused, never taken for nobody signed in"
            );
            return refusal.into();
        }
    };
    if refusal == ConsoleRefusal::SignInOtherProduct {
        let unit = super::login_session::display_manager_target();
        let description = unit
            .as_deref()
            .and_then(super::login_session::unit_description);
        // Recorded at every profile: which fact kept Arcen's own login
        // session from starting beside the product.
        let proof = super::login_session::console_host_for_sign_in().login_session_proof;
        tracing::error!(
            target: target::SESSION,
            reason_class = refusal.token(),
            display_manager_unit = unit.as_deref().unwrap_or("unknown"),
            display_manager_description = description.as_deref().unwrap_or("unknown"),
            login_session_proof = proof.token(),
            "another remote-desktop product is the display manager and keeps GDM's login screen off the console, and Arcen's own login session cannot start beside it; sign in with the product first"
        );
        return ConsoleNotice::sign_in_other_product(unit.as_deref(), description.as_deref());
    }
    if refusal != ConsoleRefusal::OtherUserOtherProduct {
        return refusal.into();
    }
    let Some(holder) = model::other_product_holder(sessions, uid) else {
        return refusal.into();
    };
    let service = foreign_service(holder);
    tracing::warn!(
        target: target::SESSION,
        reason_class = refusal.token(),
        holder_session = %holder.id,
        holder_uid = holder.uid,
        holder_vt = holder.vtnr,
        holder_leader = holder.leader,
        pam_service = service.pam_service().unwrap_or("unknown"),
        unit = service.unit().unwrap_or("unknown"),
        process = service.process().unwrap_or("unknown"),
        "another remote-desktop service holds this workstation"
    );
    ConsoleNotice::naming(refusal, Some(service))
}

/// Whether a process's `/proc/<pid>/cgroup` places it in `uid`'s session
/// `session_id`, read from the root of the hierarchy (shared
/// [`arcen_session::login_cgroup::LoginCgroup`]), never by a suffix that a
/// cgroup elsewhere can end with (#713 R3-08).
fn in_session_scope(cgroup: &str, uid: u32, session_id: &str) -> bool {
    arcen_session::login_cgroup::LoginCgroup::parse(cgroup)
        .is_some_and(|login| login.is_in_session(uid, session_id))
}

/// One process logind assigns to a session.
struct SessionProcess {
    pid: u32,
    uid: u32,
    comm: String,
}

/// The processes of `uid` in `session_id`'s own scope
/// (`/user.slice/user-<uid>.slice/session-<id>.scope`), read from `/proc`:
/// the session's processes, not anything a user started elsewhere (a user
/// can name a scope of their own manager `session-<id>.scope`, but not
/// place it there).
fn session_processes(session_id: &str, uid: u32) -> Vec<SessionProcess> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut processes = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let base = entry.path();
        let Ok(cgroup) = std::fs::read_to_string(base.join("cgroup")) else {
            continue;
        };
        if !in_session_scope(&cgroup, uid, session_id) {
            continue;
        }
        let Ok(metadata) = std::fs::metadata(&base) else {
            continue;
        };
        if metadata.uid() != uid {
            continue;
        }
        let comm = std::fs::read_to_string(base.join("comm"))
            .map(|comm| comm.trim().to_owned())
            .unwrap_or_default();
        processes.push(SessionProcess {
            pid,
            uid: metadata.uid(),
            comm,
        });
    }
    processes.sort_by_key(|process| process.pid);
    processes
}

/// `XDG_SESSION_DESKTOP` as the user's processes in the session's scope
/// have it (GDM 40 does not give logind the session's desktop).
pub(crate) fn session_environ_desktop(session_id: &str, uid: u32) -> Option<String> {
    session_environ(session_id, uid, "XDG_SESSION_DESKTOP")
}

/// `key` as the first of the user's processes in the session's own scope
/// that has it sees it.
pub(crate) fn session_environ(session_id: &str, uid: u32, key: &str) -> Option<String> {
    session_processes(session_id, uid)
        .iter()
        .find_map(|process| environ_value(process.pid, key))
}

fn environ_value(pid: u32, key: &str) -> Option<String> {
    use std::io::Read as _;
    let file = std::fs::File::open(format!("/proc/{pid}/environ")).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_ENVIRON_BYTES).read_to_end(&mut bytes).ok()?;
    let prefix = format!("{key}=");
    bytes
        .split(|byte| *byte == 0)
        .filter_map(|entry| std::str::from_utf8(entry).ok())
        .find_map(|entry| entry.strip_prefix(&prefix).map(str::to_owned))
}

/// A joined session's X display and the authority to open it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionDisplay {
    pub(crate) display: String,
    pub(crate) number: u32,
    pub(crate) xauthority: PathBuf,
    /// The session's user: the authority file and the X server answering on
    /// the socket are proved against it when the display is opened.
    /// `None` only in a journal an older launcher wrote: the file's owner
    /// stands in for it then.
    #[serde(default)]
    pub(crate) uid: Option<u32>,
}

/// Display numbers a test serves from a socket of its own, not from the
/// system's X socket directory.
#[cfg(test)]
static TEST_X_SOCKETS: std::sync::Mutex<std::collections::BTreeMap<u32, PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn socket_path(number: u32) -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_X_SOCKETS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&number)
    {
        return path.clone();
    }
    PathBuf::from(format!("/tmp/.X11-unix/X{number}"))
}

fn trusted_xauthority(path: &Path, uid: u32) -> bool {
    path.is_absolute()
        && std::fs::symlink_metadata(path).is_ok_and(|metadata| {
            model::xauthority_trustworthy(
                metadata.file_type().is_file(),
                metadata.uid(),
                metadata.mode(),
                uid,
            )
        })
}

/// The display of `session_id` as its own processes (owned by `uid`) see
/// it: `DISPLAY` and `XAUTHORITY` (or `~/.Xauthority`, which desktops
/// started outside the display manager use), checked for a local socket and an authority file only the user
/// or root can write.
pub(crate) fn find_session_display(
    session_id: &str,
    uid: u32,
    home: &Path,
) -> Option<SessionDisplay> {
    for process in session_processes(session_id, uid) {
        let Some(display) = environ_value(process.pid, "DISPLAY") else {
            continue;
        };
        let Some(number) = model::local_display_number(&display) else {
            continue;
        };
        let xauthority = environ_value(process.pid, "XAUTHORITY")
            .map_or_else(|| home.join(".Xauthority"), PathBuf::from);
        let socket = std::fs::symlink_metadata(socket_path(number))
            .is_ok_and(|metadata| metadata.file_type().is_socket());
        if socket && trusted_xauthority(&xauthority, uid) {
            return Some(SessionDisplay {
                display: format!(":{number}"),
                number,
                xauthority,
                uid: Some(uid),
            });
        }
    }
    None
}

/// The local X display `display` (`:N`) as the Pier opens it for the
/// session of `uid`: with the authority file `xauthority`, which [`connect`]
/// proves on the opened file, and only to an X server the socket's peer
/// credentials prove. `uid` is `None` only where no session user is known:
/// the file's owner stands in for it then.
///
/// # Errors
///
/// When `display` is not a local display or no authority file is named.
pub(crate) fn session_display(
    display: &str,
    xauthority: Option<&Path>,
    uid: Option<u32>,
) -> Result<SessionDisplay, String> {
    let number = model::local_display_number(display)
        .ok_or_else(|| format!("X display {display:?} is not a local display"))?;
    let xauthority = xauthority
        .ok_or_else(|| format!("X display {display:?} has no authority file"))?
        .to_path_buf();
    Ok(SessionDisplay {
        display: format!(":{number}"),
        number,
        xauthority,
        uid,
    })
}

/// Waits for the session's display to exist and answer. The deadline bounds
/// the X handshake too: each attempt runs off the runtime and is abandoned,
/// its socket shut down, when the deadline passes.
pub(crate) async fn wait_for_session_display(
    session_id: &str,
    uid: u32,
    home: &Path,
) -> Option<(SessionDisplay, u8)> {
    wait_for_display_until(tokio::time::Instant::now() + DISPLAY_TIMEOUT, || {
        find_session_display(session_id, uid, home)
    })
    .await
}

async fn wait_for_display_until(
    deadline: tokio::time::Instant,
    mut find: impl FnMut() -> Option<SessionDisplay>,
) -> Option<(SessionDisplay, u8)> {
    loop {
        if let Some(display) = find() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            if let Ok(depth) = super::console_layout::root_depth_within(&display, remaining).await {
                return Some((display, depth));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Opens the session's X display as root with the session's own cookie.
///
/// The authority file is opened without following a link and proved on the
/// opened file (a regular file of the user's or root's, writable by nobody
/// else); the cookie is sent only to an X server the shared
/// `x_server_peer_trustworthy` admits, proved by the socket's peer
/// credentials: the session's processes name the file and the display, and
/// anyone may listen on a display number nobody serves.
pub(crate) fn connect(display: &SessionDisplay) -> Result<RustConnection, String> {
    connect_reporting(display, |_| {})
}

/// [`connect`], handing `on_socket` the X socket before the handshake, so a
/// caller that gives up waiting can shut it down and wake a thread blocked
/// on an X server that accepted the connection but never answers.
pub(crate) fn connect_reporting(
    display: &SessionDisplay,
    on_socket: impl FnOnce(&std::os::unix::net::UnixStream),
) -> Result<RustConnection, String> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    // Non-blocking: a FIFO put where the authority file was would block
    // the open itself, before the file type is checked (a regular file's
    // reads ignore the flag).
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC | nix::libc::O_NONBLOCK)
        .open(&display.xauthority)
        .map_err(|error| format!("open X authority: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("X authority: {error}"))?;
    let session_uid = display.uid.unwrap_or_else(|| metadata.uid());
    if !model::xauthority_trustworthy(
        metadata.file_type().is_file(),
        metadata.uid(),
        metadata.mode(),
        session_uid,
    ) {
        return Err("the X authority file is not the session's".to_owned());
    }
    let mut cookie = Vec::new();
    (&mut file)
        .take(MAX_XAUTHORITY_BYTES)
        .read_to_end(&mut cookie)
        .map_err(|error| format!("read X authority: {error}"))?;
    let cookie = model::mit_magic_cookie(&cookie, display.number);
    let stream = connect_without_waiting(&socket_path(display.number))
        .map_err(|error| format!("connect X socket: {error}"))?;
    let peer = nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::PeerCredentials)
        .map_err(|error| format!("X socket peer: {error}"))?;
    if !model::x_server_peer_trustworthy(peer.uid(), metadata.uid(), session_uid) {
        return Err(format!(
            "the X socket :{} is not served by the session's X server",
            display.number
        ));
    }
    on_socket(&stream);
    let (stream, _) =
        DefaultStream::from_unix_stream(stream).map_err(|error| format!("X stream: {error}"))?;
    let (name, data) = match cookie {
        Some(data) => (b"MIT-MAGIC-COOKIE-1".to_vec(), data),
        None => (Vec::new(), Vec::new()),
    };
    RustConnection::connect_to_stream_with_auth_info(stream, 0, name, data)
        .map_err(|error| format!("X setup: {error}"))
}

/// Writes the X authority of an X server the Pier starts: one
/// [`model::xauthority_entry`] for display `number`, in a file created
/// exclusively (`0600`, never through a link, never into a file already
/// there), handed to `owner` (`uid`, `gid`) on its descriptor before the
/// cookie is written. No helper process ever sees the cookie, and the
/// entry's bytes are wiped once written.
///
/// # Errors
///
/// When the file exists, cannot be created or written, or cannot be handed
/// to `owner`.
pub(crate) fn write_xauthority(
    path: &Path,
    number: u32,
    cookie: &[u8; 16],
    owner: Option<(u32, u32)>,
) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(path)?;
    if let Some((uid, gid)) = owner {
        nix::unistd::fchown(
            std::os::fd::AsRawFd::as_raw_fd(&file),
            Some(nix::unistd::Uid::from_raw(uid)),
            Some(nix::unistd::Gid::from_raw(gid)),
        )
        .map_err(std::io::Error::other)?;
    }
    let entry = zeroize::Zeroizing::new(model::xauthority_entry(number, cookie));
    file.write_all(&entry)?;
    file.sync_all()
}

/// Connects to a local socket without waiting for a listener that does not
/// accept: a full backlog (a squatter that listens and never accepts) is
/// an error at once, never a thread blocked in `connect` beyond any bound.
fn connect_without_waiting(path: &Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    use nix::sys::socket::{connect, socket, AddressFamily, SockFlag, SockType, UnixAddr};
    use std::os::fd::AsRawFd as _;
    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    let address = UnixAddr::new(path)?;
    match connect(fd.as_raw_fd(), &address) {
        Ok(()) => {}
        Err(nix::errno::Errno::EAGAIN) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "the X socket accepts no connection",
            ))
        }
        Err(error) => return Err(error.into()),
    }
    let stream = std::os::unix::net::UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Writes a root-only journal (`0600`, atomically renamed into place) in a
/// directory only root may write; the console privacy and layout journals
/// both live under `/run/arcen`.
pub(crate) fn write_root_journal(path: &Path, text: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::DirBuilderExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    // `/run` is emptied at boot; the tmpfiles rule recreates the
    // directory, and a host without it gets it here.
    let dir = path.parent().ok_or("journal has no directory")?;
    match std::fs::DirBuilder::new().mode(0o755).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.to_string()),
    }
    if std::fs::symlink_metadata(dir)
        .map(|metadata| !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0)
        .unwrap_or(true)
    {
        return Err("its directory is not root's alone".to_owned());
    }
    let temporary = path.with_extension("json.new");
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&temporary)
        .map_err(|error| error.to_string())?;
    file.write_all(text)
        .and_then(|()| file.sync_all())
        .map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, path).map_err(|error| error.to_string())
}

/// Reads a journal [`write_root_journal`] wrote: a root-owned regular file
/// of at most 4 MiB, never through a link.
pub(crate) fn read_root_journal(path: &Path) -> Option<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.uid() != 0 || metadata.len() > 4 << 20 {
        return None;
    }
    std::fs::read(path).ok()
}

/// The gamma ramps of one CRTC before Arcen blanked it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SavedGamma {
    crtc: u32,
    red: Vec<u16>,
    green: Vec<u16>,
    blue: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PrivacyJournal {
    session_id: String,
    display: SessionDisplay,
    gamma: Vec<SavedGamma>,
    /// The desk's input devices (`/dev/input/event*`) the session's X
    /// server was told to ignore (XInput `Device Enabled` 0) because the
    /// session could not be secured: unlike a grab, that outlives the
    /// launcher and the Pier, and only a recovery that secured the session
    /// enables them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    x_disabled: Vec<String>,
}

impl PrivacyJournal {
    fn write(&self) -> Result<(), String> {
        let text = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        write_root_journal(Path::new(PRIVACY_JOURNAL), &text)
            .map_err(|error| format!("console privacy journal: {error}"))
    }

    fn read() -> Option<Self> {
        serde_json::from_slice(&read_root_journal(Path::new(PRIVACY_JOURNAL))?).ok()
    }

    fn remove() {
        let _ = std::fs::remove_file(PRIVACY_JOURNAL);
    }
}

/// The desk's monitors, blanked by zero gamma ramps on every CRTC. NvFBC
/// and XShm read the framebuffer before the ramps, so the Deck's picture
/// is unaffected (lab-proven, ADR 0025).
struct BlankedOutputs {
    connection: RustConnection,
    root: u32,
    journal: PrivacyJournal,
}

impl BlankedOutputs {
    fn blank(display: &SessionDisplay, session_id: &str) -> Result<Self, String> {
        let connection = connect(display)?;
        let root = connection
            .setup()
            .roots
            .first()
            .map(|screen| screen.root)
            .ok_or("X server has no screen")?;
        // A journal an earlier attachment left (never handed back) holds
        // the monitors' own ramps: they are kept, not replaced by the zero
        // ramps they show now.
        let inherited = PrivacyJournal::read().filter(|previous| previous.display == *display);
        let inherited_journal = inherited.is_some();
        let (gamma, x_disabled) = inherited
            .map(|previous| (previous.gamma, previous.x_disabled))
            .unwrap_or_default();
        let mut blanked = Self {
            connection,
            root,
            journal: PrivacyJournal {
                session_id: session_id.to_owned(),
                display: display.clone(),
                gamma,
                x_disabled,
            },
        };
        if let Err(error) = blanked.enforce() {
            // Half blank is not private: give back what this attachment
            // took. A journal it inherited belongs to a console that was
            // never secured: it stays (blank, devices disabled) for the
            // Pier's recovery.
            if !inherited_journal {
                restore_gamma(&blanked.connection, &blanked.journal.gamma);
                PrivacyJournal::remove();
            }
            return Err(error);
        }
        Ok(blanked)
    }

    fn crtcs(&self) -> Result<Vec<u32>, String> {
        Ok(self
            .connection
            .randr_get_screen_resources_current(self.root)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?
            .crtcs)
    }

    /// Blanks every CRTC that is not blank, saving (and journalling) the
    /// ramps of any CRTC seen for the first time, and proves the result.
    /// Returns how many CRTCs it had to blank.
    fn enforce(&mut self) -> Result<usize, String> {
        let mut changed = 0;
        for crtc in self.crtcs()? {
            let current = self
                .connection
                .randr_get_crtc_gamma(crtc)
                .map_err(|error| error.to_string())?
                .reply()
                .map_err(|error| error.to_string())?;
            if current.red.is_empty() {
                let info = self
                    .connection
                    .randr_get_crtc_info(crtc, 0)
                    .map_err(|error| error.to_string())?
                    .reply()
                    .map_err(|error| error.to_string())?;
                if info.mode != 0 {
                    return Err(format!("active CRTC {crtc} has no readable gamma ramp"));
                }
                continue;
            }
            let blank = current.red.iter().all(|v| *v == 0)
                && current.green.iter().all(|v| *v == 0)
                && current.blue.iter().all(|v| *v == 0);
            if !self.journal.gamma.iter().any(|saved| saved.crtc == crtc) {
                // A ramp that is already zero was blanked by an earlier
                // attachment that never handed back: restore to linear.
                let saved = if blank {
                    linear_ramp(crtc, current.red.len())
                } else {
                    SavedGamma {
                        crtc,
                        red: current.red.clone(),
                        green: current.green.clone(),
                        blue: current.blue.clone(),
                    }
                };
                self.journal.gamma.push(saved);
                self.journal.write()?;
            }
            if blank {
                continue;
            }
            let zeros = vec![0_u16; current.red.len()];
            self.connection
                .randr_set_crtc_gamma(crtc, &zeros, &zeros, &zeros)
                .map_err(|error| error.to_string())?
                .check()
                .map_err(|error| error.to_string())?;
            let proof = self
                .connection
                .randr_get_crtc_gamma(crtc)
                .map_err(|error| error.to_string())?
                .reply()
                .map_err(|error| error.to_string())?;
            if proof.red.len() != zeros.len()
                || proof
                    .red
                    .iter()
                    .chain(&proof.green)
                    .chain(&proof.blue)
                    .any(|v| *v != 0)
            {
                return Err(format!("CRTC {crtc} did not take a blank gamma ramp"));
            }
            changed += 1;
        }
        Ok(changed)
    }

    fn restore(self) {
        restore_gamma(&self.connection, &self.journal.gamma);
        // Devices that stay disabled keep their journal: the Pier's
        // recovery tries them again.
        if enable_x_devices(&self.connection, &self.journal.x_disabled) {
            PrivacyJournal::remove();
        }
    }

    /// Tells the session's X server to ignore the desk's devices `nodes`
    /// and journals them, so the desk stays unusable after this process
    /// is gone (until a recovery secures the session).
    fn disable_x_devices(&mut self, nodes: &[String]) -> Result<usize, String> {
        let changed = set_x_devices_enabled(&self.connection, nodes, false)?;
        let mut added = 0;
        for node in changed {
            if !self.journal.x_disabled.contains(&node) {
                self.journal.x_disabled.push(node);
                added += 1;
            }
        }
        if added > 0 {
            self.journal.write()?;
        }
        Ok(added)
    }
}

/// Sets XInput's `Device Enabled` on every slave device of the X server
/// whose `Device Node` is one of `nodes`, proves it, and returns the
/// nodes it set.
fn set_x_devices_enabled(
    connection: &RustConnection,
    nodes: &[String],
    enabled: bool,
) -> Result<Vec<String>, String> {
    set_x_devices_enabled_unless(
        connection,
        nodes,
        enabled,
        &std::sync::atomic::AtomicBool::new(false),
    )
}

/// [`set_x_devices_enabled`], changing nothing more once `stop` is set.
pub(crate) fn set_x_devices_enabled_unless(
    connection: &RustConnection,
    nodes: &[String],
    enabled: bool,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<Vec<String>, String> {
    use x11rb::protocol::xinput::{
        ConnectionExt as _, DeviceType, XIChangePropertyAux, XIGetPropertyItems,
    };
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
    if nodes.is_empty() {
        return Ok(Vec::new());
    }
    let error = |error: &dyn std::fmt::Display| error.to_string();
    connection
        .xinput_xi_query_version(2, 0)
        .map_err(|e| error(&e))?
        .reply()
        .map_err(|e| error(&e))?;
    let atom = |name: &[u8]| -> Result<u32, String> {
        Ok(connection
            .intern_atom(true, name)
            .map_err(|e| error(&e))?
            .reply()
            .map_err(|e| error(&e))?
            .atom)
    };
    let node_atom = atom(b"Device Node")?;
    let enabled_atom = atom(b"Device Enabled")?;
    if node_atom == 0 || enabled_atom == 0 {
        return Err("the X server names no input device properties".to_owned());
    }
    let read8 = |device: u16, property: u32| -> Option<Vec<u8>> {
        let reply = connection
            .xinput_xi_get_property(device, false, property, AtomEnum::ANY.into(), 0, 64)
            .ok()?
            .reply()
            .ok()?;
        match reply.items {
            XIGetPropertyItems::Data8(bytes) => Some(bytes),
            _ => None,
        }
    };
    let devices = connection
        .xinput_xi_query_device(0_u16)
        .map_err(|e| error(&e))?
        .reply()
        .map_err(|e| error(&e))?;
    let value = u8::from(enabled);
    let mut changed = Vec::new();
    for info in devices.infos {
        if ![
            DeviceType::SLAVE_POINTER,
            DeviceType::SLAVE_KEYBOARD,
            DeviceType::FLOATING_SLAVE,
        ]
        .contains(&info.type_)
        {
            continue;
        }
        let Some(node) = read8(info.deviceid, node_atom) else {
            continue;
        };
        let node = String::from_utf8_lossy(node.split(|b| *b == 0).next().unwrap_or_default())
            .into_owned();
        if !nodes.contains(&node) {
            continue;
        }
        if stop.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("stopped".to_owned());
        }
        connection
            .xinput_xi_change_property(
                info.deviceid,
                PropMode::REPLACE,
                enabled_atom,
                AtomEnum::INTEGER.into(),
                1,
                &XIChangePropertyAux::Data8(vec![value]),
            )
            .map_err(|e| error(&e))?
            .check()
            .map_err(|e| error(&e))?;
        if read8(info.deviceid, enabled_atom).and_then(|v| v.first().copied()) != Some(value) {
            return Err(format!(
                "X input device {node} did not take Device Enabled {value}"
            ));
        }
        changed.push(node);
    }
    let _ = connection.flush();
    Ok(changed)
}

/// Enables the journalled desk devices again; `false` when the X server
/// refused (they stay disabled, and journalled).
fn enable_x_devices(connection: &RustConnection, nodes: &[String]) -> bool {
    match set_x_devices_enabled(connection, nodes, true) {
        Ok(enabled) => {
            if !enabled.is_empty() {
                tracing::info!(
                    target: target::INPUT,
                    devices = enabled.len(),
                    "the desk's input devices are enabled in the session's X server again"
                );
            }
            true
        }
        Err(error) => {
            tracing::error!(
                target: target::INPUT,
                %error,
                "the desk's input devices could not be enabled in the session's X server again"
            );
            false
        }
    }
}

/// Every evdev node a person at the desk could drive the desktop with
/// ([`model::disables_while_attached`]).
fn desk_device_nodes() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    let mut nodes: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            (name.starts_with("event")
                && input_device_fact(name).is_some_and(model::disables_while_attached))
            .then(|| entry.path().to_string_lossy().into_owned())
        })
        .collect();
    nodes.sort();
    nodes
}

fn linear_ramp(crtc: u32, size: usize) -> SavedGamma {
    let step = |index: usize| -> u16 {
        if size <= 1 {
            return u16::MAX;
        }
        u16::try_from(index * usize::from(u16::MAX) / (size - 1)).unwrap_or(u16::MAX)
    };
    let ramp: Vec<u16> = (0..size).map(step).collect();
    SavedGamma {
        crtc,
        red: ramp.clone(),
        green: ramp.clone(),
        blue: ramp,
    }
}

fn restore_gamma(connection: &RustConnection, saved: &[SavedGamma]) {
    for ramp in saved {
        let result = connection
            .randr_set_crtc_gamma(ramp.crtc, &ramp.red, &ramp.green, &ramp.blue)
            .map_err(|error| error.to_string())
            .and_then(|cookie| cookie.check().map_err(|error| error.to_string()));
        if let Err(error) = result {
            tracing::error!(
                target: target::SESSION,
                crtc = ramp.crtc,
                %error,
                "a console monitor's own gamma could not be restored"
            );
        }
    }
    let _ = connection.flush();
}

/// The desk's own keyboards, mice, touch and tablets, grabbed (EVIOCGRAB)
/// so their events reach nobody. The kernel releases a grab when its
/// descriptor closes, so a launcher that dies gives the desk its input back
/// by itself.
#[derive(Default)]
struct GrabbedInput {
    devices: Vec<(PathBuf, u64, evdev::Device)>,
}

/// udev's classes of a keyboard or a pointer, as opposed to a device with
/// a few keys, buttons or switches (`ID_INPUT_KEY`, `ID_INPUT_SWITCH`).
const KEYBOARD_OR_POINTER_CLASSES: [&str; 7] = [
    "ID_INPUT_KEYBOARD",
    "ID_INPUT_MOUSE",
    "ID_INPUT_TOUCHPAD",
    "ID_INPUT_TABLET",
    "ID_INPUT_TOUCHSCREEN",
    "ID_INPUT_POINTINGSTICK",
    "ID_INPUT_TRACKBALL",
];

fn input_device_fact(event: &str) -> Option<InputDeviceFact> {
    let class = Path::new("/sys/class/input").join(event);
    let device = std::fs::canonicalize(class.join("device")).ok()?;
    let dev = std::fs::read_to_string(class.join("dev")).ok()?;
    let udev = std::fs::read_to_string(format!("/run/udev/data/c{}", dev.trim())).ok()?;
    let bustype = std::fs::read_to_string(class.join("device/id/bustype")).unwrap_or_default();
    Some(device_fact_from(&device, &udev, &bustype))
}

/// One device's facts from its sysfs path (`/sys/class/input/eventN/device`
/// resolved), its udev database record (`/run/udev/data/c<major>:<minor>`)
/// and its `id/bustype` (hexadecimal).
fn device_fact_from(device: &Path, udev: &str, bustype: &str) -> InputDeviceFact {
    let property = |key: &str| {
        udev.lines()
            .filter_map(|line| line.strip_prefix("E:"))
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .map(str::to_owned)
    };
    let set = |key: &&str| property(key).as_deref() == Some("1");
    let keyboard_or_pointer = KEYBOARD_OR_POINTER_CLASSES.iter().any(set);
    InputDeviceFact {
        virtual_device: device.starts_with("/sys/devices/virtual"),
        console_seat: property("ID_SEAT").is_none_or(|seat| seat == model::CONSOLE_SEAT),
        // Only Arcen's own udev rule marks a bridged device (a tag and
        // libinput ignoring it); a device's own strings (model, serial) are
        // never trusted for this.
        bridged: property("ID_INPUT.tags").is_some_and(|tags| {
            tags.split(',')
                .any(|tag| tag == arcen_usb_bridge::bridge_seat::XORG_BRIDGE_TAG)
        }) && property("LIBINPUT_IGNORE_DEVICE").as_deref() == Some("1"),
        drives_desktop: keyboard_or_pointer || set(&"ID_INPUT_KEY"),
        keyboard_or_pointer,
        // Unreadable reads as bus 0: never the platform bus, so it cannot
        // excuse a device.
        bus: u16::from_str_radix(bustype.trim(), 16).unwrap_or(0),
    }
}

/// Whether `event`'s device carries Arcen's virtual input vendor (Arcen's
/// own injectors).
fn arcen_input_device(event: &str) -> bool {
    std::fs::read_to_string(
        Path::new("/sys/class/input")
            .join(event)
            .join("device/id/vendor"),
    )
    .ok()
    .and_then(|vendor| u16::from_str_radix(vendor.trim(), 16).ok())
        == Some(arcen_input::virtual_device::VIRTUAL_INPUT_VENDOR_ID)
}

/// The kernel's interfaces for input devices made in user space, by their
/// node names and fixed misc-device numbers (`UINPUT_MINOR`, `UHID_MINOR`).
const USER_SPACE_INPUT_NODES: [(&str, u32, u32, model::UserSpaceInputInterface); 2] = [
    ("uinput", 10, 223, model::UserSpaceInputInterface::Uinput),
    ("uhid", 10, 239, model::UserSpaceInputInterface::Uhid),
];

/// A process holding a user-space input interface open.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InputCreator {
    pid: u32,
    comm: String,
    /// `/proc/<pid>/exe` as the link reads (`… (deleted)` after an update
    /// replaced the file); `None` when unreadable.
    exe: Option<String>,
    /// Which interfaces it holds.
    holds: model::HeldInterfaces,
    /// Its real user ID (`/proc/<pid>/status`); `None` when unreadable.
    uid: Option<u32>,
    /// What was read about it when its executable names a driver at the
    /// desk (shared `local_input_driver_name`); `None` otherwise.
    driver: Option<model::LocalDriverFacts>,
}

/// An executable path without the kernel's ` (deleted)` suffix.
fn executable_path(link: &str) -> &str {
    link.strip_suffix(" (deleted)").unwrap_or(link)
}

/// Whether `creator` is one of Arcen's own processes: the Pier and every
/// helper it starts run this one executable (also after an update replaced
/// the file under a running session). Read from the links' text only, so a
/// holder's executable on a hung network mount cannot stall the check.
fn arcen_creator(creator: &InputCreator, own_exe: Option<&str>) -> bool {
    matches!(
        (creator.exe.as_deref(), own_exe),
        (Some(theirs), Some(ours)) if executable_path(theirs) == executable_path(ours)
    )
}

/// Whether `creator` is a driver for hardware at the desk (shared
/// `local_input_driver`: its name, run by root from root's file).
fn local_driver(creator: &InputCreator) -> bool {
    match (creator.exe.as_deref(), creator.driver) {
        (Some(exe), Some(facts)) => model::local_input_driver(exe, facts),
        _ => false,
    }
}

/// Whether `creator` cannot be another remote-desktop product's: Arcen's
/// own process, or a driver for hardware at the desk.
fn not_a_remote_product(creator: &InputCreator, own_exe: Option<&str>) -> bool {
    arcen_creator(creator, own_exe) || local_driver(creator)
}

/// Who among the processes found holding a user-space input interface
/// (`None`: they could not all be read) could have made a device made
/// through `interface` (`None`: any of them).
fn creators_from(
    holders: Option<&[InputCreator]>,
    own_exe: Option<&str>,
    interface: Option<model::UserSpaceInputInterface>,
) -> model::UserSpaceInputCreators {
    match holders {
        None => model::UserSpaceInputCreators::Unknown,
        Some(holders)
            if holders
                .iter()
                .filter(|holder| holder.holds.could_make(interface))
                .all(|holder| not_a_remote_product(holder, own_exe)) =>
        {
            model::UserSpaceInputCreators::ArcenOnly
        }
        Some(_) => model::UserSpaceInputCreators::Other,
    }
}

/// A device number's major and minor (glibc's `gnu_dev_major`/`minor`).
const fn device_major_minor(rdev: u64) -> (u32, u32) {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "glibc's encoding keeps both numbers within 32 bits"
    )]
    let major = (((rdev >> 32) & 0xffff_f000) | ((rdev >> 8) & 0x0000_0fff)) as u32;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "glibc's encoding keeps both numbers within 32 bits"
    )]
    let minor = (((rdev >> 12) & 0xffff_ff00) | (rdev & 0x0000_00ff)) as u32;
    (major, minor)
}

/// Which user-space input interface descriptor `fd` (a `/proc/<pid>/fd/<n>`
/// link reading `target`) is open on, if any: by the node's name, then
/// proved by its device number (`rdev`, of the opened file), so a node
/// elsewhere (a chroot) still counts and nothing else is ever stat'ed.
fn held_user_space_input(
    fd: &Path,
    target: &Path,
    rdev: &dyn Fn(&Path) -> std::io::Result<u64>,
) -> std::io::Result<Option<model::UserSpaceInputInterface>> {
    let Some(name) = target.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let Some(&(_, major, minor, interface)) = USER_SPACE_INPUT_NODES
        .iter()
        .find(|(node, _, _, _)| *node == name)
    else {
        return Ok(None);
    };
    Ok((device_major_minor(rdev(fd)?) == (major, minor)).then_some(interface))
}

/// What a process at `/proc/<pid>` (`base`) is, for shared
/// `local_input_driver`: whether all its user IDs are root's (its
/// `status`), and the owner and mode of the file it runs, through
/// `/proc/<pid>/exe` itself (the running file, also after an update
/// deleted it; never a path that may since name another). `statx` with
/// `AT_STATX_DONT_SYNC`: a file on a stalled network mount is answered from
/// the cache, so the check cannot hang on it.
fn driver_facts(base: &Path) -> model::LocalDriverFacts {
    use rustix::fs::{statx, AtFlags, StatxFlags, CWD};
    let runs_as_root = std::fs::read_to_string(base.join("status"))
        .ok()
        .is_some_and(|status| root_user_ids(&status));
    let executable = statx(
        CWD,
        base.join("exe"),
        AtFlags::STATX_DONT_SYNC,
        StatxFlags::TYPE | StatxFlags::MODE | StatxFlags::UID | StatxFlags::GID,
    )
    .ok()
    .map(|stat| model::ExecutableOwner {
        uid: stat.stx_uid,
        gid: stat.stx_gid,
        mode: u32::from(stat.stx_mode),
    });
    model::LocalDriverFacts {
        runs_as_root,
        executable,
    }
}

/// Whether a `/proc/<pid>/status` names root for all four user IDs (real,
/// effective, saved, file system).
fn root_user_ids(status: &str) -> bool {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .is_some_and(|ids| {
            let ids: Vec<&str> = ids.split_whitespace().collect();
            ids.len() == 4 && ids.iter().all(|id| *id == "0")
        })
}

/// The kernel's `O_PATH` open flag (`asm-generic/fcntl.h`, octal).
const O_PATH: u32 = 0o10_000_000;

/// Whether a `/proc/<pid>/fdinfo/<fd>` text says the descriptor was opened
/// with `O_PATH` (its `flags:` line, octal). Unparsable text is not proof.
fn fdinfo_path_only(fdinfo: &str) -> bool {
    fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("flags:"))
        .and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok())
        .is_some_and(|flags| flags & O_PATH != 0)
}

/// Whether descriptor `fd` (`/proc/<pid>/fd/<n>`) of the process at `base`
/// was opened with `O_PATH`; an fdinfo that cannot be read is not proof.
fn path_only_descriptor(base: &Path, fd: &Path) -> bool {
    fd.file_name()
        .and_then(|name| std::fs::read_to_string(base.join("fdinfo").join(name)).ok())
        .is_some_and(|fdinfo| fdinfo_path_only(&fdinfo))
}

/// The real user ID a `/proc/<pid>/status` names (its `Uid:` line's first
/// field).
fn real_user_id(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|ids| ids.split_whitespace().next())
        .and_then(|id| id.parse().ok())
}

/// Every process under `proc_root` holding `/dev/uinput` or `/dev/uhid`
/// open; `None` when a process's descriptors could not be read (a process
/// or descriptor that ended meanwhile is skipped). `driver` reads what
/// shared `local_input_driver` needs, only for a process whose executable
/// names a driver at the desk.
fn user_space_input_holders(
    proc_root: &Path,
    rdev: &dyn Fn(&Path) -> std::io::Result<u64>,
    driver: &dyn Fn(&Path) -> model::LocalDriverFacts,
) -> Option<Vec<InputCreator>> {
    let gone = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    let mut holders = Vec::new();
    for entry in std::fs::read_dir(proc_root).ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let base = entry.path();
        let descriptors = match std::fs::read_dir(base.join("fd")) {
            Ok(descriptors) => descriptors,
            Err(error) if gone(&error) => continue,
            Err(_) => return None,
        };
        let mut holds = model::HeldInterfaces::default();
        for descriptor in descriptors {
            let fd = match descriptor {
                Ok(descriptor) => descriptor.path(),
                Err(error) if gone(&error) => continue,
                Err(_) => return None,
            };
            let held = match std::fs::read_link(&fd)
                .and_then(|target| held_user_space_input(&fd, &target, rdev))
            {
                Ok(held) => held,
                Err(error) if gone(&error) => None,
                Err(_) => return None,
            };
            // A descriptor opened with O_PATH names the node but can neither
            // make a device nor write events through it.
            if held.is_some() && path_only_descriptor(&base, &fd) {
                continue;
            }
            match held {
                Some(model::UserSpaceInputInterface::Uinput) => holds.uinput = true,
                Some(model::UserSpaceInputInterface::Uhid) => holds.uhid = true,
                None => {}
            }
            if holds.uinput && holds.uhid {
                break;
            }
        }
        if !holds.could_make(None) {
            continue;
        }
        let exe = std::fs::read_link(base.join("exe"))
            .ok()
            .map(|link| link.to_string_lossy().into_owned());
        let comm = std::fs::read_to_string(base.join("comm"))
            .map(|comm| comm.trim().to_owned())
            .unwrap_or_default();
        let driver = exe
            .as_deref()
            .filter(|exe| model::local_input_driver_name(exe))
            .map(|_| driver(&base));
        let uid = std::fs::read_to_string(base.join("status"))
            .ok()
            .and_then(|status| real_user_id(&status));
        holders.push(InputCreator {
            pid,
            comm,
            exe,
            holds,
            uid,
            driver,
        });
    }
    holders.sort_by_key(|holder| holder.pid);
    Some(holders)
}

/// A short account of the user-space input creators outside Arcen that
/// could have made a device made through `interface`, for the log
/// (`comm[pid]`, or that they could not be read). One named like a driver
/// at the desk that is not one (not run by root from root's file)
/// says so, so the log shows why it still counts.
fn outside_creators(
    holders: Option<&[InputCreator]>,
    own_exe: Option<&str>,
    interface: Option<model::UserSpaceInputInterface>,
) -> String {
    let Some(holders) = holders else {
        return "user-space input creators unreadable".to_owned();
    };
    let through = match interface {
        Some(model::UserSpaceInputInterface::Uinput) => "uinput",
        Some(model::UserSpaceInputInterface::Uhid) => "uhid",
        None => "uinput/uhid",
    };
    format!(
        "created through {through} by {}",
        outside_holder_names(holders, own_exe, interface)
    )
}

/// The holders among `holders` that could have made a device made
/// through `interface` and are neither Arcen's nor a driver at the desk
/// (`comm[pid]`, comma-separated).
fn outside_holder_names(
    holders: &[InputCreator],
    own_exe: Option<&str>,
    interface: Option<model::UserSpaceInputInterface>,
) -> String {
    let names: Vec<String> = holders
        .iter()
        .filter(|holder| holder.holds.could_make(interface))
        .filter(|holder| !not_a_remote_product(holder, own_exe))
        .map(|holder| {
            let note = if holder.driver.is_some() {
                " (named like a driver at the desk, but not run by root from root's file)"
            } else {
                ""
            };
            format!("{}[{}]{note}", holder.comm, holder.pid)
        })
        .collect();
    names.join(", ")
}

/// The holders among `holders` that are neither Arcen's nor a driver at
/// the desk, for a log every profile records: each one's executable's file
/// name (never its directory, which may be someone's home), its user ID
/// and what it holds, comma-separated.
fn outside_holder_accounts(holders: &[InputCreator], own_exe: Option<&str>) -> String {
    let accounts: Vec<String> = holders
        .iter()
        .filter(|holder| holder.holds.could_make(None))
        .filter(|holder| !not_a_remote_product(holder, own_exe))
        .map(|holder| {
            let name = holder.exe.as_deref().map_or("unreadable", |exe| {
                let path = executable_path(exe);
                path.rsplit('/').next().unwrap_or(path)
            });
            let uid = holder
                .uid
                .map_or_else(|| "unreadable".to_owned(), |uid| uid.to_string());
            let held = match (holder.holds.uinput, holder.holds.uhid) {
                (true, true) => "uinput, uhid",
                (true, false) => "uinput",
                _ => "uhid",
            };
            format!("{name} (uid {uid}; {held})")
        })
        .collect();
    accounts.join(", ")
}

/// Who holds `/dev/uinput` or `/dev/uhid` now, asked when no keyboard or
/// pointer of another product's client exists (shared
/// `ForeignClient::from_input`): anyone outside Arcen and the desk's
/// drivers means the product has not let go of the desktop yet. With the
/// holders named for the log when that is so.
fn user_space_input_holders_now() -> (model::UserSpaceInputCreators, Option<String>) {
    let holders = user_space_input_holders(
        Path::new("/proc"),
        &|fd| std::fs::metadata(fd).map(|metadata| metadata.rdev()),
        &driver_facts,
    );
    let own_exe = std::fs::read_link("/proc/self/exe")
        .ok()
        .map(|link| link.to_string_lossy().into_owned());
    let who = creators_from(holders.as_deref(), own_exe.as_deref(), None);
    let detail = match (who, holders.as_deref()) {
        (model::UserSpaceInputCreators::ArcenOnly, _) => None,
        (_, None) => Some(
            "no keyboard or pointer of its client; who holds uinput/uhid could not be read"
                .to_owned(),
        ),
        (_, Some(holders)) => Some(format!(
            "no keyboard or pointer of its client; still held open by {}",
            outside_holder_accounts(holders, own_exe.as_deref())
        )),
    };
    (who, detail)
}

/// Which user-space input interface could have made `event`'s device
/// (shared `UserSpaceInputInterface::of_device`, from its sysfs path).
fn device_interface(event: &str) -> Option<model::UserSpaceInputInterface> {
    let device =
        std::fs::canonicalize(Path::new("/sys/class/input").join(event).join("device")).ok()?;
    model::UserSpaceInputInterface::of_device(device.to_str()?)
}

/// The name of a keyboard or pointer of another remote-desktop product's
/// connected client, if one exists (shared `another_products_client_input`):
/// a parentless keyboard or pointer that is not Arcen's, not a firmware
/// device, while a process outside Arcen and the desk's drivers holds the
/// interface that made it (`/dev/uinput` or `/dev/uhid`). Only asked about
/// a desktop another product owns: there, that product's client is using
/// it now.
fn another_products_client_now() -> Option<String> {
    another_products_client_read().unwrap_or(None)
}

/// [`another_products_client_now`], telling a sysfs input class that cannot
/// be read apart from one that shows no client of another product.
pub(crate) fn another_products_client_read() -> std::io::Result<Option<String>> {
    let entries = std::fs::read_dir("/sys/class/input")?;
    let mut creators: Option<(Option<Vec<InputCreator>>, Option<String>)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(event) = name.to_str().filter(|name| name.starts_with("event")) else {
            continue;
        };
        let Some(fact) = input_device_fact(event) else {
            continue;
        };
        let arcen = arcen_input_device(event);
        // Who creates input in user space is read only once a device could
        // be another product's at all (a host with none never scans /proc).
        if !model::remote_client_input_candidate(fact, arcen) {
            continue;
        }
        let (holders, own_exe) = creators.get_or_insert_with(|| {
            (
                user_space_input_holders(
                    Path::new("/proc"),
                    &|fd| std::fs::metadata(fd).map(|metadata| metadata.rdev()),
                    &driver_facts,
                ),
                std::fs::read_link("/proc/self/exe")
                    .ok()
                    .map(|link| link.to_string_lossy().into_owned()),
            )
        });
        let interface = device_interface(event);
        let who = creators_from(holders.as_deref(), own_exe.as_deref(), interface);
        if model::another_products_client_input(fact, arcen, who) {
            let device_name = std::fs::read_to_string(entry.path().join("device/name"))
                .map(|name| name.trim().to_owned())
                .unwrap_or_default();
            return Ok(Some(format!(
                "{event} ({device_name}; bus {:#06x}; {})",
                fact.bus,
                outside_creators(holders.as_deref(), own_exe.as_deref(), interface)
            )));
        }
    }
    Ok(None)
}

/// [`another_products_client_now`] off the async runtime (it reads sysfs,
/// udev and, once a device could be another product's, every process's
/// descriptors). A check that could not run counts as a client: one remote
/// product at a time is kept when in doubt. A product that is still
/// leaving (shared `ForeignClient::Leaving`) is not a client here: only
/// [`foreign_client`], for the layout, asks about it.
#[allow(
    clippy::disallowed_methods,
    reason = "plain file reads that finish; nothing is left running when the caller stops waiting"
)]
pub(crate) async fn another_products_client() -> Option<String> {
    match tokio::task::spawn_blocking(another_products_client_now).await {
        Ok(device) => device,
        Err(error) => Some(format!("the check could not run: {error}")),
    }
}

/// Whether another product's client is attached now, typed for the shared
/// guest layout decision (`console_session::guest_layout`), with the device,
/// the processes that still hold the user-space input interfaces, or the
/// reason the check did not complete. Unreadable holders of `/dev/uinput`
/// or `/dev/uhid` count as attached beside a device that could be the
/// client's ([`another_products_client_now`]) and as still leaving without
/// one (shared `ForeignClient::from_input`); a check that could not run is
/// unknown.
#[allow(
    clippy::disallowed_methods,
    reason = "plain file reads that finish; nothing is left running when the caller stops waiting"
)]
pub(crate) async fn foreign_client() -> (model::guest_layout::ForeignClient, Option<String>) {
    use model::guest_layout::ForeignClient;
    let now = || match another_products_client_now() {
        Some(device) => (ForeignClient::Attached, Some(device)),
        None => {
            let (holders, detail) = user_space_input_holders_now();
            (ForeignClient::from_input(false, holders), detail)
        }
    };
    match tokio::task::spawn_blocking(now).await {
        Ok(answer) => answer,
        Err(error) => (
            ForeignClient::Unknown,
            Some(format!("the check could not run: {error}")),
        ),
    }
}

impl GrabbedInput {
    /// Grabs every device of the desk not grabbed yet; returns how many it
    /// grabbed now.
    ///
    /// # Errors
    ///
    /// Every device it could not open or grab (each other one is grabbed).
    fn grab_new(&mut self) -> Result<usize, String> {
        let entries = std::fs::read_dir("/dev/input").map_err(|error| error.to_string())?;
        let mut grabbed = 0;
        let mut failures = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    failures.push(format!("read input directory entry: {error}"));
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| name.starts_with("event")) else {
                continue;
            };
            let path = entry.path();
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    failures.push(format!("inspect {}: {error}", path.display()));
                    continue;
                }
            };
            if !metadata.file_type().is_char_device() {
                continue;
            }
            let rdev = metadata.rdev();
            if self
                .devices
                .iter()
                .any(|(known, known_rdev, _)| *known == path && *known_rdev == rdev)
            {
                continue;
            }
            let Some(fact) = input_device_fact(name) else {
                failures.push(format!(
                    "input classification unreadable for {}",
                    path.display()
                ));
                continue;
            };
            if !model::disables_while_attached(fact) {
                continue;
            }
            // One device that cannot be grabbed never stops the others.
            let mut device = match evdev::Device::open(&path) {
                Ok(device) => device,
                Err(error) => {
                    failures.push(format!("open {}: {error}", path.display()));
                    continue;
                }
            };
            if let Err(error) = device.grab() {
                failures.push(format!("grab {}: {error}", path.display()));
                continue;
            }
            tracing::info!(
                target: target::INPUT,
                device = %path.display(),
                name = device.name().unwrap_or("unnamed"),
                "the desk's input device is disabled while a Deck is attached"
            );
            self.devices.push((path, rdev, device));
            grabbed += 1;
        }
        // A device that went away (unplugged) is forgotten.
        self.devices.retain(|(path, rdev, _)| {
            std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.rdev() == *rdev)
        });
        if failures.is_empty() {
            Ok(grabbed)
        } else {
            Err(failures.join("; "))
        }
    }

    fn release(&mut self) {
        for (_, _, mut device) in self.devices.drain(..) {
            let _ = device.ungrab();
        }
    }
}

impl Drop for GrabbedInput {
    fn drop(&mut self) {
        self.release();
    }
}

/// The console made private for an attached Deck: desk input disabled,
/// desk monitors blank.
#[derive(Default)]
pub(crate) struct ConsolePrivacy {
    input: GrabbedInput,
    outputs: Option<BlankedOutputs>,
    /// A session was brought to the desk's monitors and not yet handed
    /// back secure.
    brought_forward: bool,
    /// The Deck's layout on the console's outputs (ADR 0025 §6), restored
    /// before the monitors are shown again.
    layout: Option<super::console_layout::AppliedLayout>,
    /// The Deck is held for its resume ([`Self::hold_layout`]): its layout
    /// (or, on Arcen's own login session, the desk kept dark) is kept
    /// through the hand-back (shared `connect_layout::layout_hand_back`).
    held_for_resume: bool,
    /// What happens to the Deck's layout when the Deck leaves (shared
    /// `guest_layout::layout_departure`): another product's desktop keeps
    /// it ([`Self::leave_layout_on_departure`]).
    layout_departure: model::guest_layout::LayoutDeparture,
    /// The console's X screen is resized to the Deck's layout (Arcen's own
    /// login session, shared `connect_layout::resizes_screen`;
    /// [`Self::size_screen_to_layout`]).
    screen_follows_layout: bool,
    /// Which layout the Deck's hand-back restores (shared
    /// `connect_layout::own_layout`; [`Self::restore_layout_as_created`]).
    own_layout: model::connect_layout::OwnLayout,
    /// Arcen's own login session this sign-in created (its display and
    /// session), from the moment its display is known: when the Deck leaves
    /// with no layout held (none was asked for, or it failed and was put
    /// back), the desk recorded before the session took the GPU is still
    /// set back (#520, #570).
    desk_target: Option<(SessionDisplay, String)>,
    /// The session agent's audio lease (the desk's speakers silent while a
    /// Deck is attached), given back with the desk ([`DetachStep::RestoreAudio`]).
    ///
    /// [`DetachStep::RestoreAudio`]: arcen_session::console_session::DetachStep::RestoreAudio
    audio: Option<super::agent::ConsoleAudioControl>,
    /// The agent holds the lease now.
    audio_held: bool,
    /// The agent's end is an orderly one: this launcher is being stopped
    /// (a service stop stops the agent with it, and the agent releases its
    /// lease on that stop), or the agent exited successfully. Only then is
    /// an agent that cannot answer known to have given the sound back.
    agent_end_orderly: bool,
    /// The administrator turned desk privacy off (`privacy.desk = "off"`):
    /// the joined session's desk has its monitors and input while the Deck
    /// is attached ([`Self::show_desk`]). Anything that makes the desk
    /// private again (a hand-back, a resume, a failure) ends it.
    desk_live: bool,
    /// This attachment's desk privacy (ADR 0025 §5, shared
    /// `DeskPrivacyState`): a measure that fails refuses the attachment
    /// only when the administrator requires privacy (or no plan was given:
    /// recovery and the guards fail closed); otherwise the rest goes on and
    /// the shortfall is reported ([`Self::desk_status`]).
    plan: Option<arcen_session::console_session::desk_privacy::DeskPrivacyState>,
    /// Made private for an attached Deck ([`Self::arm`]), however much of
    /// it held: its departure hands the console back (locked) even when no
    /// monitor could be blanked.
    attached: bool,
    /// What a required desk could no longer keep private while the Deck
    /// is attached ([`Self::enforce`]): the attachment ends
    /// ([`Self::required_lost`]).
    lost: Option<arcen_session::console_session::desk_privacy::DeskPrivacyRefusal>,
    /// Every desk input device was grabbed, none left ungrabbed
    /// ([`GrabbedInput::grab_new`] answered `Ok`), as of the last grab. The
    /// grab covers keyboards, mice, touchpads, tablets and touchscreens
    /// ([`KEYBOARD_OR_POINTER_CLASSES`]); [`Self::enforce`] keeps looking for
    /// a device plugged in. Never set by a failed or absent grab.
    input_proved: bool,
    /// The desk's monitors read back blank on every CRTC of the session's
    /// display, as of the last proof ([`BlankedOutputs::enforce`]). Never
    /// set by an absent display or a failed blank.
    screens_dark: bool,
}

impl ConsolePrivacy {
    /// The console's privacy for one attachment: `desk_live` when desk
    /// privacy is off for it (the administrator's or the Deck's choice),
    /// `desk_required` when the administrator requires it.
    pub(crate) fn for_attachment(desk_live: bool, desk_required: bool) -> Self {
        let mut privacy = Self::default();
        privacy.replan(desk_live, desk_required);
        privacy
    }

    /// Plans the desk's privacy afresh for a returning Deck, whose own
    /// choice may differ from the last one's: what fell short before is
    /// forgotten (the reattachment makes the desk private again and records
    /// anew).
    pub(crate) fn replan(&mut self, desk_live: bool, desk_required: bool) {
        use arcen_session::console_session::desk_privacy::{DeskPrivacyPlan, DeskPrivacyState};
        let plan = if desk_required {
            DeskPrivacyPlan::Required
        } else if desk_live {
            DeskPrivacyPlan::DeckVisible
        } else {
            DeskPrivacyPlan::BestEffort
        };
        self.plan = Some(DeskPrivacyState::new(plan));
        self.lost = None;
        self.screens_dark = false;
        self.input_proved = false;
    }

    /// What a required desk could not keep private since this attachment
    /// was planned: the Deck's attachment ends with its reason (shared
    /// `DeskPrivacyRefusal::deck_reason`) and the console is handed back
    /// locked, as on Windows and macOS (ADR 0025 §5).
    pub(crate) fn required_lost(
        &self,
    ) -> Option<arcen_session::console_session::desk_privacy::DeskPrivacyRefusal> {
        self.lost
    }

    /// What the desk has actually proved before a transition that may show
    /// the signed-in desktop on its monitors: the displays read back blank
    /// ([`Self::screens_dark`]); or, for a transition that only shows a lock
    /// screen (`locked_until_isolated`: the session is locked now and is
    /// unlocked only after isolation, the launcher's order), that; or
    /// nothing. An absent display or a failed blank is nothing.
    pub(crate) fn pre_exposure(
        &self,
        locked_until_isolated: bool,
    ) -> arcen_session::console_session::desk_privacy::PreExposureEvidence {
        use arcen_session::console_session::desk_privacy::PreExposureEvidence;
        if self.screens_dark {
            PreExposureEvidence::IsolatedBeforeTransition
        } else if locked_until_isolated {
            PreExposureEvidence::LockedUntilIsolated
        } else {
            PreExposureEvidence::Unproved
        }
    }

    /// The shared gate (`DeskPrivacyState::admit_before_exposure`) before any
    /// transition that may expose the signed-in desktop at the desk: bringing
    /// a session forward, a sign-in, a returning Deck's reattach, an unlock.
    /// `exposure` is what the desk proved ([`Self::pre_exposure`], or the
    /// Wayland read of the monitors that show the session); the input is what
    /// the grab proved. A required desk refuses before anything is
    /// transitioned; a best-effort one goes on and keeps the gap, reported
    /// to the Deck for this attachment even once the desk is later made
    /// private. A desk that is live (the Deck's or the administrator's
    /// choice) has nothing to prove.
    ///
    /// # Errors
    ///
    /// [`ConsoleRefusal::PrivacyUnavailable`] when privacy is required (or no
    /// plan was given) and a proof is missing: nothing was transitioned.
    pub(crate) fn admit_before_exposure(
        &mut self,
        exposure: arcen_session::console_session::desk_privacy::PreExposureEvidence,
    ) -> Result<(), ConsoleRefusal> {
        use arcen_session::console_session::desk_privacy::{
            LocalInputCoverage, PreExposureEvidence,
        };
        let input = if self.input_proved {
            LocalInputCoverage::AllLocalInputs
        } else {
            LocalInputCoverage::Unproved
        };
        let Some(plan) = self.plan.as_mut() else {
            // No plan (recovery, the guards) fails closed.
            return if exposure != PreExposureEvidence::Unproved && input.verdict().is_ok() {
                Ok(())
            } else {
                Err(ConsoleRefusal::PrivacyUnavailable)
            };
        };
        let before = plan.status();
        let outcome = plan.admit_before_exposure(exposure, input);
        let after = plan.status();
        match outcome {
            Ok(()) => {
                if after != before && after.is_warning() {
                    tracing::warn!(
                        target: target::SESSION,
                        status = after.token(),
                        "desk privacy: isolation was not proved before the session may show on the desk; the session continues and the Deck is told (privacy.desk = \"required\" refuses instead)"
                    );
                }
                Ok(())
            }
            Err(refusal) => {
                tracing::error!(
                    target: target::SESSION,
                    cause = refusal.token(),
                    "desk privacy is required (privacy.desk) and was not proved before the session may show on the desk; nothing is shown"
                );
                Err(ConsoleRefusal::PrivacyUnavailable)
            }
        }
    }

    /// One measure that could not be applied: recorded for a best-effort
    /// desk (logged once per change) until the measure holds again
    /// ([`Self::enforce`] retries it every second), refused otherwise.
    ///
    /// # Errors
    ///
    /// [`ConsoleRefusal::PrivacyUnavailable`] when privacy is required, or
    /// no plan was given.
    pub(crate) fn fell_short(
        &mut self,
        refusal: arcen_session::console_session::desk_privacy::DeskPrivacyRefusal,
    ) -> Result<(), ConsoleRefusal> {
        self.watched(refusal.part(), Err(refusal))
            .map_err(|_| ConsoleRefusal::PrivacyUnavailable)
    }

    /// One verdict on one part of the desk (shared
    /// `DeskPrivacyState::watched_part`), logged when it changes the desk's
    /// status.
    fn watched(
        &mut self,
        part: arcen_session::console_session::desk_privacy::DeskPart,
        verdict: Result<(), arcen_session::console_session::desk_privacy::DeskPrivacyRefusal>,
    ) -> Result<(), arcen_session::console_session::desk_privacy::DeskPrivacyRefusal> {
        let Some(plan) = self.plan.as_mut() else {
            return verdict;
        };
        let before = plan.status();
        if part == arcen_session::console_session::desk_privacy::DeskPart::Input && verdict.is_ok()
        {
            plan.observe_input_coverage(
                arcen_session::console_session::desk_privacy::LocalInputCoverage::AllLocalInputs,
            )?;
        }
        let outcome = plan.watched_part(part, verdict);
        let after = plan.status();
        if outcome.is_ok() && after != before {
            if after.is_warning() {
                tracing::warn!(
                    target: target::SESSION,
                    status = after.token(),
                    "desk privacy: part of the desk could not be made private; the session continues and the Deck is told (privacy.desk = \"required\" refuses instead)"
                );
            } else {
                tracing::info!(
                    target: target::SESSION,
                    status = after.token(),
                    "desk privacy: the desk is private again"
                );
            }
        }
        outcome
    }

    /// What this attachment's desk kept private, for the Deck.
    pub(crate) fn desk_status(
        &self,
    ) -> Option<arcen_session::console_session::desk_privacy::DeskPrivacyStatus> {
        self.plan
            .as_ref()
            .map(arcen_session::console_session::desk_privacy::DeskPrivacyState::status)
    }

    /// For an administrator who turned desk privacy off: once the session
    /// is joined (and after each resume), the desk gets its monitors (their
    /// own ramps, exactly as journalled) and input back. The session stays
    /// "armed" so the Deck's departure still locks it before anything else
    /// (`DETACH_STEPS`); a session that will not lock is made private again.
    pub(crate) fn show_desk(&mut self) {
        if let Some(outputs) = self.outputs.as_ref() {
            restore_gamma(&outputs.connection, &outputs.journal.gamma);
        }
        self.input.release();
        self.input_proved = false;
        self.screens_dark = false;
        self.desk_live = true;
        tracing::warn!(
            target: target::SESSION,
            "desk privacy is off (privacy.desk): the desk's monitors and input stay live while the Deck is attached"
        );
    }

    /// Ends [`Self::show_desk`]: the next [`Self::enforce`] blanks the
    /// monitors and disables the desk's input again.
    fn end_live_desk(&mut self) {
        self.desk_live = false;
    }

    /// Disables the desk's input (before a remote-first sign-in, so nobody
    /// at the desk can use the session the login screen is about to
    /// start).
    pub(crate) fn disable_input(&mut self) -> Result<(), ConsoleRefusal> {
        self.desk_live = false;
        match self.input.grab_new() {
            Ok(_) => {
                self.input_proved = true;
                let _ = self.watched(
                    arcen_session::console_session::desk_privacy::DeskPart::Input,
                    Ok(()),
                );
                Ok(())
            }
            Err(error) => {
                tracing::warn!(target: target::SESSION, %error, "the desk's input could not be disabled");
                self.input_proved = false;
                self.fell_short(
                    arcen_session::console_session::desk_privacy::DeskPrivacyRefusal::InputBlockUnavailable,
                )
            }
        }
    }

    /// Makes the console private: input disabled, monitors blank. A Deck
    /// is attached again: the next hand-back's failed lock starts its own
    /// grace ([`model::UNLOCKED_GRACE`]).
    pub(crate) fn arm(
        &mut self,
        display: &SessionDisplay,
        session_id: &str,
    ) -> Result<(), ConsoleRefusal> {
        self.attached = true;
        self.disable_input()?;
        self.blank(display, session_id)?;
        UnlockedSince::clear();
        Ok(())
    }

    /// Blanks the desk's monitors (proving them blank again when they
    /// already are).
    pub(crate) fn blank(
        &mut self,
        display: &SessionDisplay,
        session_id: &str,
    ) -> Result<(), ConsoleRefusal> {
        use arcen_session::console_session::desk_privacy::DeskPrivacyRefusal;
        self.desk_live = false;
        if let Some(outputs) = self.outputs.as_mut() {
            // Already blank: prove it again (a VT switch, a monitor that
            // came back).
            if let Err(error) = outputs.enforce() {
                tracing::warn!(target: target::SESSION, %error, "the desk's monitors could not be kept blank");
                self.screens_dark = false;
                return self.fell_short(DeskPrivacyRefusal::DisplaysNotDark);
            }
        } else {
            match BlankedOutputs::blank(display, session_id) {
                Ok(outputs) => self.outputs = Some(outputs),
                Err(error) => {
                    tracing::warn!(target: target::SESSION, %error, "the desk's monitors could not be blanked");
                    self.screens_dark = false;
                    return self.fell_short(DeskPrivacyRefusal::DisplaysNotDark);
                }
            }
        }
        self.screens_dark = true;
        let _ = self.watched(
            arcen_session::console_session::desk_privacy::DeskPart::Screens,
            Ok(()),
        );
        Ok(())
    }

    /// Keeps it private: a monitor turned on, a colour daemon that reset a
    /// ramp, a keyboard plugged in.
    /// Each part's outcome is recorded ([`Self::desk_status`]): a part that
    /// fails is reported, and reported again once it holds. A required desk
    /// that fails here is kept as [`Self::required_lost`], which ends the
    /// attachment.
    pub(crate) fn enforce(&mut self) {
        use arcen_session::console_session::desk_privacy::{DeskPart, DeskPrivacyRefusal};
        if self.desk_live {
            return;
        }
        if let Some(outputs) = self.outputs.as_mut() {
            let screens = match outputs.enforce() {
                Ok(0) => Ok(()),
                Ok(count) => {
                    tracing::warn!(
                        target: target::SESSION,
                        crtcs = count,
                        "a desk monitor came back on while a Deck is attached; blanked again"
                    );
                    Ok(())
                }
                Err(error) => {
                    tracing::error!(
                        target: target::SESSION,
                        %error,
                        "the desk's monitors could not be kept blank"
                    );
                    self.screens_dark = false;
                    Err(DeskPrivacyRefusal::DisplaysNotDark)
                }
            };
            self.screens_dark = screens.is_ok();
            let screens = self.watched(DeskPart::Screens, screens);
            self.keep_lost(screens);
        }
        let input = self.input.grab_new().map(drop).map_err(|error| {
            tracing::error!(target: target::SESSION, %error, "a desk input device could not be disabled");
            DeskPrivacyRefusal::InputBlockUnavailable
        });
        self.input_proved = input.is_ok();
        let input = self.watched(DeskPart::Input, input);
        self.keep_lost(input);
    }

    /// Keeps the first part a planned (required) desk lost; with no plan
    /// (recovery, the guards) nothing is attached to end.
    fn keep_lost(
        &mut self,
        verdict: Result<(), arcen_session::console_session::desk_privacy::DeskPrivacyRefusal>,
    ) {
        if let Err(refusal) = verdict {
            if self.plan.is_some() && self.lost.is_none() {
                tracing::error!(
                    target: target::SESSION,
                    cause = refusal.token(),
                    "desk privacy is required (privacy.desk) and the desk is no longer private; the Deck's attachment ends and the console is handed back locked"
                );
                self.lost = Some(refusal);
            }
        }
    }

    /// Lays the console out for the Deck (its monitors already blank),
    /// then blanks any CRTC the layout lit at once.
    pub(crate) async fn apply_layout(
        &mut self,
        display: &SessionDisplay,
        session_id: &str,
        uid: u32,
        requests: &[arcen_outputs::console_layout::ConsoleHeadRequest],
    ) -> Result<(), super::console_layout::LayoutFailure> {
        self.held_for_resume = false;
        if self.own_layout == model::connect_layout::OwnLayout::AsCreated {
            // Journalled again before anything changes (a hand-back since
            // may have forgotten it): a launcher that dies from here on
            // leaves the desk owed to the Pier's recovery (#520).
            super::console_layout::note_desk_hand_back(display, session_id);
        }
        if let Some(previous) = self.layout.take() {
            // A layout that stays keeps its journal: the next one is laid
            // over it and the record of the layout before stays the first.
            if !previous.leaves_decks() {
                previous.restore().await;
                self.enforce();
            }
        }
        let departure = self.layout_departure;
        let sizing = if self.screen_follows_layout {
            arcen_outputs::console_layout::ScreenSizing::FollowLayout
        } else {
            arcen_outputs::console_layout::ScreenSizing::Keep
        };
        let own = self.own_layout;
        let work = async {
            super::console_layout::wait_for_desktop_settled(uid).await;
            let mut applied =
                super::console_layout::apply(display, session_id, requests, departure, sizing, own)
                    .await?;
            let settled = applied.settle().await;
            if settled.is_ok() {
                applied.note_settled_windows();
                applied.note_proven();
            }
            match settled {
                Ok(0) => {}
                Ok(times) => tracing::info!(
                    target: target::SESSION,
                    times,
                    "the console's layout was applied again while the desktop settled"
                ),
                Err(failure) => {
                    applied.restore().await;
                    return Err(failure);
                }
            }
            Ok(applied)
        };
        let applied = self.enforcing_while(work).await;
        // A head the layout switched on (or a restore switched back on)
        // starts with its own ramps.
        self.enforce();
        let applied = applied?;
        tracing::debug!(target: target::SESSION, heads = applied.plan().heads.len(), "console layout held");
        self.layout = Some(applied);
        Ok(())
    }

    /// Runs `work` while keeping the desk private: the monitors are proved
    /// blank (and the desk's input grabbed) every 250 ms until it is done.
    async fn enforcing_while<T>(&mut self, work: impl std::future::Future<Output = T>) -> T {
        tokio::pin!(work);
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                result = &mut work => return result,
                _ = tick.tick() => self.enforce(),
            }
        }
    }

    /// For a returning Deck: the layout held through its absence is proved
    /// (and applied again if the desktop changed it), or laid out afresh
    /// when none is held; before the session is unlocked.
    pub(crate) async fn refresh_layout(
        &mut self,
        display: &SessionDisplay,
        session_id: &str,
        uid: u32,
        requests: &[arcen_outputs::console_layout::ConsoleHeadRequest],
    ) -> Result<(), super::console_layout::LayoutFailure> {
        self.held_for_resume = false;
        let Some(layout) = self.layout.take() else {
            return self.apply_layout(display, session_id, uid, requests).await;
        };
        let settled = self.enforcing_while(layout.settle()).await;
        self.enforce();
        match settled {
            Ok(_) => {
                self.layout = Some(layout);
                Ok(())
            }
            Err(failure) => {
                self.enforcing_while(layout.restore()).await;
                self.enforce();
                Err(failure)
            }
        }
    }

    /// Keeps the Deck's layout (on Arcen's own login session, the desk kept
    /// dark beside the Deck's heads) through the hand-back of a Deck that is
    /// held for its resume (the console stays in it, locked, until the hold
    /// ends and the launcher leaves, or the Deck returns).
    pub(crate) fn hold_layout(&mut self) {
        self.held_for_resume = true;
    }

    /// Ends a resume hold: the next hand-back restores the console's layout.
    pub(crate) fn release_layout_hold(&mut self) {
        self.held_for_resume = false;
    }

    /// The Deck's layout, once laid, stays when the Deck leaves (another
    /// product's desktop, ADR 0025 §8). Set before the layout is laid.
    pub(crate) fn leave_layout_on_departure(&mut self) {
        self.layout_departure = model::guest_layout::LayoutDeparture::LeaveDecks;
    }

    /// The console's X screen follows the Deck's layout (Arcen's own login
    /// session, ADR 0025 §10): a later Deck's larger or rotated layout gets
    /// a screen that holds it. Set before the layout is laid.
    pub(crate) fn size_screen_to_layout(&mut self) {
        self.screen_follows_layout = true;
    }

    /// The sign-in that created Arcen's own login session (shared
    /// `connect_layout::own_layout`), once its display is known: the
    /// hand-back restores the layout the session was created with, and
    /// sets the desk back whether or not a layout is ever laid (#570).
    pub(crate) fn restore_layout_as_created(&mut self, display: &SessionDisplay, session_id: &str) {
        self.own_layout = model::connect_layout::OwnLayout::AsCreated;
        self.desk_target = Some((display.clone(), session_id.to_owned()));
        super::console_layout::note_desk_hand_back(display, session_id);
    }

    /// What the hand-back does with the console's layout now (shared
    /// `connect_layout::layout_hand_back`).
    fn layout_hand_back(&self) -> model::connect_layout::LayoutHandBack {
        model::connect_layout::layout_hand_back(
            self.own_layout,
            self.layout.is_some(),
            self.held_for_resume,
        )
    }

    /// Puts the console's own layout back (journalled; a failure leaves the
    /// journal for the Pier's recovery), or keeps the Deck's on a desktop
    /// that keeps it; on Arcen's own login session, sets the desk back as it
    /// was before the session took the GPU (#520), also when no layout was
    /// laid (#570). A layout held for a resume stays. Callers lock the
    /// session first.
    pub(crate) async fn restore_layout(&mut self) {
        use model::connect_layout::LayoutHandBack;
        match self.layout_hand_back() {
            LayoutHandBack::Hold | LayoutHandBack::Nothing => {}
            LayoutHandBack::Depart => {
                if let Some(layout) = self.layout.take() {
                    layout.depart().await;
                }
                // Handed back (a layout journal left for the recovery
                // carries the desk itself): nothing more is owed to it.
                if self.desk_target.is_some() {
                    super::console_layout::forget_desk_hand_back();
                }
            }
            LayoutHandBack::SetBackDesk => {
                let Some((display, session_id)) = self.desk_target.as_ref() else {
                    return;
                };
                // One that could not be set back stays owed: the Pier's
                // recovery tries again once the launcher has left.
                if super::console_layout::set_back_desk(display, session_id).await {
                    super::console_layout::forget_desk_hand_back();
                }
            }
        }
    }

    pub(crate) fn restore_outputs(&mut self) {
        self.screens_dark = false;
        if let Some(outputs) = self.outputs.take() {
            outputs.restore();
        }
    }

    pub(crate) fn release_input(&mut self) {
        self.input.release();
        self.input_proved = false;
    }

    /// The session agent's audio lease, held from the agent's start.
    pub(crate) fn hold_audio_with(&mut self, control: Option<super::agent::ConsoleAudioControl>) {
        self.audio_held = control.is_some();
        self.audio = control;
    }

    /// The agent's end is orderly ([`Self::agent_end_orderly`]): the
    /// launcher is being stopped, or the agent exited successfully.
    pub(crate) fn expect_agent_end(&mut self) {
        self.agent_end_orderly = true;
    }

    /// Gives the desk its sound back: the agent ends its lease, so the
    /// default sink and mutes are the desk's own again. `None` when no
    /// lease was held.
    pub(crate) async fn restore_audio(&mut self) -> Option<AudioRelease> {
        if !self.audio_held {
            return None;
        }
        let control = self.audio.as_mut()?;
        self.audio_held = false;
        let outcome = audio_release(
            control.release().await,
            control.agent_ended(),
            self.agent_end_orderly,
        );
        match outcome {
            AudioRelease::Confirmed => tracing::info!(
                target: target::AUDIO,
                "the desk's sound is given back: Arcen's audio lease ended"
            ),
            // A service stop ends the agent before the launcher asks, and the
            // agent releases its lease on that stop (#464).
            AudioRelease::EndedWithAgent => tracing::info!(
                target: target::AUDIO,
                "the session agent has ended in order, and gave the desk its sound back as it did"
            ),
            AudioRelease::Unconfirmed => tracing::error!(
                target: target::AUDIO,
                "the session agent did not confirm giving the desk its sound back; it is restored when the agent ends"
            ),
        }
        Some(outcome)
    }

    /// Silences the desk again for a returning Deck. Whether the agent
    /// holds the lease with the evidence the operator's policy requires (a
    /// console without an audio link has nothing to take).
    pub(crate) async fn retake_audio(&mut self) -> bool {
        let Some(control) = self.audio.as_mut() else {
            return true;
        };
        if self.audio_held {
            return true;
        }
        self.audio_held = control.hold().await;
        self.audio_held
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.outputs.is_some() || self.attached
    }

    /// Whether any desk input device is still grabbed (an attachment that
    /// failed between disabling the input and blanking the monitors).
    pub(crate) fn holds_input(&self) -> bool {
        !self.input.devices.is_empty()
    }

    /// Whether the console must still be handed back before the launcher
    /// may leave: blank, holding the desk's input, or showing a session
    /// this launcher brought forward.
    pub(crate) fn needs_hand_back(&self) -> bool {
        self.is_armed() || self.holds_input() || self.brought_forward || self.layout.is_some()
    }

    /// Records that a session is about to be (or was) put on the desk's
    /// monitors by this launcher: it is handed back before the launcher
    /// leaves.
    pub(crate) fn mark_brought_forward(&mut self) {
        self.brought_forward = true;
    }

    pub(crate) fn is_brought_forward(&self) -> bool {
        self.brought_forward
    }

    /// For a session that cannot be secured: the session's X server is
    /// told to ignore the desk's devices (grabbed now, and any other the
    /// desk has), journalled, so the desk stays unusable however this
    /// launcher ends. Only a recovery that secured the session undoes it.
    pub(crate) fn keep_desk_disabled_beyond_launcher(&mut self) {
        let Some(outputs) = self.outputs.as_mut() else {
            tracing::error!(
                target: target::SESSION,
                "the session's display is unknown; the desk's input stays disabled only while this launcher runs"
            );
            return;
        };
        let mut nodes: Vec<String> = self
            .input
            .devices
            .iter()
            .map(|(path, _, _)| path.to_string_lossy().into_owned())
            .collect();
        for node in desk_device_nodes() {
            if !nodes.contains(&node) {
                nodes.push(node);
            }
        }
        match outputs.disable_x_devices(&nodes) {
            Ok(0) => {}
            Ok(count) => tracing::warn!(
                target: target::SESSION,
                devices = count,
                "the session could not be secured; the desk's input is disabled in its X server until it is"
            ),
            Err(error) => tracing::error!(
                target: target::SESSION,
                %error,
                "the desk's input could not be disabled in the session's X server"
            ),
        }
    }
}

impl Drop for ConsolePrivacy {
    /// The kernel would release the grabs anyway. The monitors stay blank
    /// and journalled: only [`hand_back`] or the Pier's [`recover_console`]
    /// show them again, after the session is locked.
    fn drop(&mut self) {
        self.release_input();
    }
}

/// Locks a console session and waits, bounded, for its lock screen.
pub(crate) async fn lock_session(session_id: &str) -> bool {
    if !safe_session_id(session_id) {
        return false;
    }
    let mut lock = Command::new(LOGINCTL);
    lock.args(["lock-session", session_id]);
    if bounded_output(lock).await.is_none() {
        tracing::error!(target: target::SESSION, session_id, "the console session could not be locked");
        return false;
    }
    let deadline = tokio::time::Instant::now() + LOCK_SCREEN_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if session_fact(session_id)
            .await
            .is_some_and(|fact| fact.locked)
        {
            tracing::info!(target: target::SESSION, session_id, "console session locked");
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tracing::warn!(
        target: target::SESSION,
        session_id,
        "the console session did not report its lock screen in time"
    );
    false
}

/// Brings a session waiting behind the login screen to the foreground.
pub(crate) async fn activate_session(session_id: &str) -> bool {
    if !safe_session_id(session_id) {
        return false;
    }
    let mut activate = Command::new(BUSCTL);
    activate.args([
        "call",
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        "ActivateSessionOnSeat",
        "ss",
        session_id,
        model::CONSOLE_SEAT,
    ]);
    if bounded_output(activate).await.is_none() {
        return false;
    }
    for _ in 0..25 {
        if session_fact(session_id)
            .await
            .is_some_and(|fact| fact.active)
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

/// Asks GDM for a login screen on a new virtual terminal ("switch
/// user"): the session moves to the background, where only its own
/// password brings it back.
async fn switch_to_login_screen() -> bool {
    let mut switch = Command::new(BUSCTL);
    switch.args([
        "call",
        "org.gnome.DisplayManager",
        "/org/gnome/DisplayManager/LocalDisplayFactory",
        "org.gnome.DisplayManager.LocalDisplayFactory",
        "CreateTransientDisplay",
    ]);
    bounded_output(switch).await.is_some()
}

/// What logind says about a session, owned (see [`model::SessionLookup`]).
pub(crate) enum SessionState {
    Known {
        fact: Box<ConsoleSessionFact>,
        display_alive: bool,
    },
    Unknown,
    Failed,
}

impl SessionState {
    pub(crate) fn lookup(&self) -> model::SessionLookup<'_> {
        match self {
            Self::Known {
                fact,
                display_alive,
            } => model::SessionLookup::Known {
                fact,
                display_alive: *display_alive,
            },
            Self::Unknown => model::SessionLookup::Unknown,
            Self::Failed => model::SessionLookup::Failed,
        }
    }

    fn hand_back(&self) -> model::UnlockedHandBack {
        model::unlocked_hand_back(self.lookup())
    }

    fn hand_back_after(&self, unlocked_for: Duration) -> model::UnlockedHandBack {
        model::unlocked_hand_back_after(self.lookup(), unlocked_for)
    }
}

/// Where logind keeps a state file for every session it knows.
const LOGIND_SESSIONS: &str = "/run/systemd/sessions";

/// Asks logind about `session_id`; a session it cannot describe is gone
/// only when its state file is gone too (a failed or slow `loginctl` proves
/// nothing).
pub(crate) async fn session_state(session_id: &str) -> SessionState {
    session_state_from(&SYSTEM_LOGIND, session_id).await
}

/// Whether logind says the desktop session `session_id` is locked
/// (`LockedHint`, which an X11 and a Wayland desktop both set when they lock
/// the screen, the session itself going on); `None` when logind does not
/// answer. One `loginctl` call.
pub(crate) async fn session_locked(session_id: &str) -> Option<bool> {
    session_fact_from(&SYSTEM_LOGIND, session_id)
        .await
        .map(|fact| fact.locked)
}

async fn session_state_from(logind: &Logind<'_>, session_id: &str) -> SessionState {
    match session_presence_from(logind, session_id).await {
        SessionState::Known { fact, .. } if fact.origin() == model::ConsoleOrigin::Arcen => {
            let display_alive = session_display_alive(logind, session_id).await;
            SessionState::Known {
                fact,
                display_alive,
            }
        }
        state => state,
    }
}

/// [`session_state`] without asking whether the session's X server
/// answers (`display_alive` is then `true`: not ruled out): one
/// `loginctl` call, and a look at logind's state file only when that call
/// gave no answer.
async fn session_presence_from(logind: &Logind<'_>, session_id: &str) -> SessionState {
    if let Some(fact) = session_fact_from(logind, session_id).await {
        return SessionState::Known {
            fact: Box::new(fact),
            display_alive: true,
        };
    }
    if !safe_session_id(session_id) {
        return SessionState::Failed;
    }
    let sessions_dir = Path::new(logind.sessions_dir);
    match std::fs::symlink_metadata(sessions_dir.join(session_id)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && sessions_dir.is_dir() => {
            SessionState::Unknown
        }
        _ => SessionState::Failed,
    }
}

/// One look at the session a launcher joined, for its watch
/// (`console_session::session_watch`): a look logind did not answer is
/// told apart from a session it no longer has.
pub(crate) async fn watch_joined(
    watch: &mut model::session_watch::SessionWatch,
    session_id: &str,
) -> model::session_watch::WatchStep {
    watch_joined_from(&SYSTEM_LOGIND, watch, session_id).await
}

async fn watch_joined_from(
    logind: &Logind<'_>,
    watch: &mut model::session_watch::SessionWatch,
    session_id: &str,
) -> model::session_watch::WatchStep {
    // The watch never consults the display: one `loginctl` call per look.
    let state = session_presence_from(logind, session_id).await;
    let step = watch.observe(state.lookup());
    if matches!(state, SessionState::Failed) {
        tracing::debug!(
            target: target::SESSION,
            session_id,
            unanswered = watch.unanswered(),
            "logind did not answer about the joined console session"
        );
    }
    step
}

/// Whether the X server of `session_id` (logind `Display=`) still accepts
/// connections; `true` whenever that cannot be ruled out.
async fn session_display_alive(logind: &Logind<'_>, session_id: &str) -> bool {
    let mut show = loginctl_command(logind.loginctl);
    show.args(["show-session", session_id, "-p", "Display", "--value"]);
    let Some(output) = bounded_output_within(show, logind.timeout).await else {
        return true;
    };
    let display = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let Some(number) = model::local_display_number(&display) else {
        return true;
    };
    let path = format!("/tmp/.X11-unix/X{number}");
    if std::os::unix::net::UnixStream::connect(&path).is_ok() {
        return true;
    }
    {
        use std::os::linux::net::SocketAddrExt as _;
        if let Ok(address) = std::os::unix::net::SocketAddr::from_abstract_name(path.as_bytes()) {
            if std::os::unix::net::UnixStream::connect_addr(&address).is_ok() {
                return true;
            }
        }
    }
    false
}

/// Whether `session_id` may be shown at the desk again: locked, gone, or
/// another product's session no longer in the foreground. A session that
/// will not lock is sent behind a login screen; a display manager's stays
/// private there until it locks (a key chord would switch to it), and
/// Arcen's own login session, and one logind could not describe, are never
/// given back unlocked ([`model::UnlockedHandBack::KeepPrivate`]).
pub(crate) async fn secure_session(session_id: &str) -> bool {
    if lock_session(session_id).await {
        UnlockedSince::clear();
        forget_kept_private_report();
        return true;
    }
    let unlocked_for = UnlockedSince::of(session_id);
    let secured = secure_unlocked(session_id, unlocked_for).await;
    if secured {
        UnlockedSince::clear();
        forget_kept_private_report();
    }
    secured
}

/// When Arcen first failed to lock a console session (root-only, survives
/// launchers and Pier restarts), for [`model::UNLOCKED_GRACE`].
#[derive(Debug, Serialize, Deserialize)]
struct UnlockedSince {
    session_id: String,
    since: u64,
}

impl UnlockedSince {
    const PATH: &'static str = "/run/arcen/console-unlocked.json";

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs())
    }

    /// How long `session_id` has stayed unlocked; starts the clock now
    /// for a session not seen before.
    fn of(session_id: &str) -> Duration {
        let now = Self::now();
        let recorded = read_root_journal(Path::new(Self::PATH))
            .and_then(|text| serde_json::from_slice::<Self>(&text).ok())
            .filter(|record| record.session_id == session_id && record.since <= now);
        if let Some(record) = recorded {
            return Duration::from_secs(now - record.since);
        }
        let record = Self {
            session_id: session_id.to_owned(),
            since: now,
        };
        if let Ok(text) = serde_json::to_vec(&record) {
            let _ = write_root_journal(Path::new(Self::PATH), &text);
        }
        Duration::ZERO
    }

    fn clear() {
        let _ = std::fs::remove_file(Self::PATH);
    }
}

/// What securing a session that did not lock needs of the console
/// ([`secure_unlocked_with`]); the live one is [`LiveUnlocked`].
trait UnlockedConsole {
    async fn hand_back(
        &mut self,
        session_id: &str,
        unlocked_for: Duration,
    ) -> model::UnlockedHandBack;
    /// Whether GDM may be asked for a login screen on this host.
    fn login_screen(&mut self) -> model::LoginScreen;
    async fn switch_to_login_screen(&mut self) -> bool;
}

/// The console itself: logind, systemd, GDM.
struct LiveUnlocked;

impl UnlockedConsole for LiveUnlocked {
    async fn hand_back(
        &mut self,
        session_id: &str,
        unlocked_for: Duration,
    ) -> model::UnlockedHandBack {
        session_state(session_id)
            .await
            .hand_back_after(unlocked_for)
    }

    fn login_screen(&mut self) -> model::LoginScreen {
        super::login_session::console_host().login_screen
    }

    async fn switch_to_login_screen(&mut self) -> bool {
        switch_to_login_screen().await
    }
}

/// The session whose lock failure on a host where GDM may not be asked for
/// a login screen was last reported: recorded once, not on every retry.
static KEPT_PRIVATE_REPORTED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// A later lock failure is reported again.
fn forget_kept_private_report() {
    *KEPT_PRIVATE_REPORTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

async fn secure_unlocked(session_id: &str, unlocked_for: Duration) -> bool {
    secure_unlocked_with(&mut LiveUnlocked, session_id, unlocked_for).await
}

async fn secure_unlocked_with(
    console: &mut impl UnlockedConsole,
    session_id: &str,
    unlocked_for: Duration,
) -> bool {
    match console.hand_back(session_id, unlocked_for).await {
        model::UnlockedHandBack::Gone | model::UnlockedHandBack::InBackground => return true,
        model::UnlockedHandBack::KeepPrivate => return false,
        model::UnlockedHandBack::BehindLoginScreen => {}
    }
    // Asked only now: a session that would be put behind a login screen.
    let login_screen = console.login_screen();
    if model::UnlockedHandBack::BehindLoginScreen.on(login_screen)
        != model::UnlockedHandBack::BehindLoginScreen
    {
        let mut reported = KEPT_PRIVATE_REPORTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reported.as_deref() != Some(session_id) {
            *reported = Some(session_id.to_owned());
            tracing::error!(
                target: target::SESSION,
                session_id,
                login_screen = login_screen.token(),
                "the console session did not lock, and another remote-desktop product runs this workstation's sign-in, so GDM is not asked for a login screen; the desk stays private and the lock is retried"
            );
        }
        return false;
    }
    if console.switch_to_login_screen().await {
        for _ in 0..20 {
            match console.hand_back(session_id, unlocked_for).await {
                model::UnlockedHandBack::Gone | model::UnlockedHandBack::InBackground => {
                    tracing::warn!(
                        target: target::SESSION,
                        session_id,
                        "the console session did not lock; a login screen covers it instead"
                    );
                    return true;
                }
                model::UnlockedHandBack::KeepPrivate => {
                    tracing::warn!(
                        target: target::SESSION,
                        session_id,
                        "the console session did not lock; the login screen is in front and the session stays private behind it until it locks (at most a minute)"
                    );
                    return false;
                }
                model::UnlockedHandBack::BehindLoginScreen => {}
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    false
}

/// Whether `session_id` is Arcen's own login session, which a host without
/// a display manager cannot lock: kept private by design, not a failure.
pub(crate) async fn kept_private_by_design(session_id: &str) -> bool {
    session_fact(session_id)
        .await
        .is_some_and(|fact| fact.origin() == model::ConsoleOrigin::Arcen)
}

/// Ends a session nobody has seen yet (Arcen's own login session that
/// could not be made private): its processes are stopped by logind.
pub(crate) async fn terminate_session(session_id: &str) -> bool {
    if !safe_session_id(session_id) {
        return false;
    }
    let mut terminate = Command::new(LOGINCTL);
    terminate.args(["terminate-session", session_id]);
    if bounded_output(terminate).await.is_none() {
        return false;
    }
    for _ in 0..50 {
        if matches!(
            session_state(session_id).await.hand_back(),
            model::UnlockedHandBack::Gone
        ) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

/// [`secure_session`], keeping the desk private every second meanwhile
/// (securing can take seconds; a keyboard plugged in then is grabbed, a
/// monitor turned on blanked).
async fn secure_keeping_private(privacy: &mut ConsolePrivacy, session_id: &str) -> bool {
    let secure = secure_session(session_id);
    tokio::pin!(secure);
    let mut tick = tokio::time::interval(UNUSABLE_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            secured = &mut secure => return secured,
            _ = tick.tick() => privacy.enforce(),
        }
    }
}

/// Hands the console back in [`model::DETACH_STEPS`] order; the session
/// lives on. Nothing is shown or given back before the session is secure
/// ([`secure_session`]): if it is not, the desk stays private and `false`
/// is returned so the caller tries again.
/// What came of giving the desk its sound back ([`ConsolePrivacy::restore_audio`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioRelease {
    /// The agent said it ended its lease.
    Confirmed,
    /// The agent has exited in an orderly end (a stop, or a successful
    /// exit), releasing its lease as it did.
    EndedWithAgent,
    /// The agent did not answer, or ended otherwise (a crash): the desk
    /// may still be silent.
    Unconfirmed,
}

/// [`AudioRelease`] from the agent's answer, whether it has exited, and
/// whether its end was orderly. An agent that crashed is never taken to
/// have given the sound back: nothing restores the desk's sink when it
/// dies.
pub(crate) const fn audio_release(
    confirmed: bool,
    agent_ended: bool,
    orderly: bool,
) -> AudioRelease {
    if confirmed {
        AudioRelease::Confirmed
    } else if agent_ended && orderly {
        AudioRelease::EndedWithAgent
    } else {
        AudioRelease::Unconfirmed
    }
}

pub(crate) async fn hand_back(privacy: &mut ConsolePrivacy, session_id: &str) -> bool {
    // A desk shown while attached (privacy.desk = "off") is made private
    // while the session locks, as any other: a session that will not lock
    // is never left open at the desk.
    privacy.end_live_desk();
    for step in model::DETACH_STEPS {
        match step {
            model::DetachStep::LockSession => {
                if !secure_keeping_private(privacy, session_id).await {
                    if kept_private_by_design(session_id).await {
                        tracing::info!(
                            target: target::SESSION,
                            session_id,
                            "the login session stays private: without a display manager it has no lock screen, so its monitors stay blank and the desk's input disabled until its account signs in through Arcen again or signs out"
                        );
                    } else {
                        tracing::error!(
                            target: target::SESSION,
                            session_id,
                            "the console session could not be locked; the desk stays blank and its input disabled"
                        );
                    }
                    // From the first failure on, also beyond this launcher:
                    // a grab ends with the process, however it ends.
                    privacy.keep_desk_disabled_beyond_launcher();
                    return false;
                }
            }
            // `lock_session` already waited for the lock screen.
            model::DetachStep::AwaitLockScreen => {}
            // The console's own layout comes back first, while the monitors
            // are still blank; then their own ramps.
            model::DetachStep::RestoreOutputs => {
                privacy.restore_layout().await;
                privacy.restore_outputs();
            }
            model::DetachStep::RestoreAudio => {
                privacy.restore_audio().await;
            }
            model::DetachStep::ReleaseInput => privacy.release_input(),
        }
    }
    privacy.brought_forward = false;
    privacy.attached = false;
    tracing::info!(
        target: target::SESSION,
        session_id,
        "the console is handed back to the desk locked; the session continues"
    );
    true
}

/// Hands the console back after a launcher that did not: called by the
/// Pier when a console launcher has exited, at service start, and every
/// [`RECOVERY_RETRY`] while a console stays unsecured
/// ([`guard_unsecured_console`]). Restores the journalled monitors' own
/// ramps and the desk's devices once their session is secure; while it
/// cannot be, the desk is kept unusable: its monitors blank again and its
/// devices (newly plugged ones too) disabled in the session's X server.
/// Returns whether nothing is left to recover.
pub(crate) async fn recover_console() -> bool {
    let _recovery = RECOVERY.lock().await;
    recover(false).await
}

/// One recovery at a time, and none while a console launcher is handed
/// the gate ([`console_gate`] waits for a recovery in progress).
static RECOVERY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Callers hold [`RECOVERY`].
async fn recover(retry: bool) -> bool {
    let joined = recover_wayland_join().await;
    recover_with(&mut LiveRecovery, retry).await && joined
}

/// The joined Wayland session a launcher journalled before it touched it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WaylandJoinJournal {
    session_id: String,
}

/// Records, before anything of it is touched, the joined Wayland session
/// this launcher may bring forward or unlock.
///
/// # Errors
///
/// When the journal cannot be written: the session is then not touched.
pub(crate) fn journal_wayland_join(session_id: &str) -> Result<(), String> {
    let text = serde_json::to_vec(&WaylandJoinJournal {
        session_id: session_id.to_owned(),
    })
    .map_err(|error| error.to_string())?;
    write_root_journal(Path::new(WAYLAND_JOIN_JOURNAL), &text)
}

/// Forgets the journal once the session is handed back (locked).
pub(crate) fn forget_wayland_join() {
    let _ = std::fs::remove_file(WAYLAND_JOIN_JOURNAL);
}

/// Locks a joined Wayland session whose launcher did not hand it back
/// (or puts it behind the login screen); the journal stays, and
/// [`guard_unsecured_console`] retries, while it cannot be secured.
/// Returns whether nothing is left to recover.
async fn recover_wayland_join() -> bool {
    let Some(journal) = read_root_journal(Path::new(WAYLAND_JOIN_JOURNAL))
        .and_then(|text| serde_json::from_slice::<WaylandJoinJournal>(&text).ok())
    else {
        return true;
    };
    let done = match session_state(&journal.session_id).await {
        SessionState::Unknown => true,
        SessionState::Known { fact, .. } if fact.state == "closing" => true,
        // Locked, or else put behind the login screen, as a hand-back is.
        SessionState::Known { .. } => secure_session(&journal.session_id).await,
        SessionState::Failed => false,
    };
    tracing::warn!(
        target: target::SESSION,
        session_id = %journal.session_id,
        locked = done,
        "a joined Wayland session's launcher did not hand it back; it is locked"
    );
    if done {
        forget_wayland_join();
    }
    done
}

/// What recovering a console left by a launcher that did not hand it back
/// does to the console ([`recover_with`]); the live one is
/// [`LiveRecovery`].
trait ConsoleRecovery {
    fn read_journal(&mut self) -> Option<PrivacyJournal>;
    /// The session of a layout journal with no privacy journal beside it.
    fn layout_session(&mut self) -> Option<String>;
    /// Blanks the journalled monitors again and disables the desk's
    /// devices; never restores anything.
    fn keep_desk_unusable(&mut self, journal: &mut PrivacyJournal);
    /// Locks the session (proved), keeping the desk unusable meanwhile.
    async fn secure(&mut self, session_id: &str, journal: Option<&mut PrivacyJournal>) -> bool;
    async fn kept_private_by_design(&mut self, session_id: &str) -> bool;
    /// Restores the console's own layout (and windows).
    async fn restore_layout(&mut self);
    /// Gives the monitors their own ramps and the desk its devices;
    /// `false` when a device stayed disabled.
    fn give_back(&mut self, journal: &PrivacyJournal) -> bool;
    fn remove_journal(&mut self);
}

/// Recovers a console a launcher left private or laid out: the session is
/// secured (locked) before anything is given back, and while it cannot be,
/// the desk stays unusable and the journal stays. Returns whether nothing
/// is left to recover.
async fn recover_with(host: &mut impl ConsoleRecovery, retry: bool) -> bool {
    let Some(mut journal) = host.read_journal() else {
        // Monitors already shown again but the layout not restored (the
        // launcher died between the two): the session is secured first.
        if let Some(session_id) = host.layout_session() {
            if host.secure(&session_id, None).await {
                host.restore_layout().await;
            }
        }
        return true;
    };
    // Unusable first: securing the session can take seconds, and nothing
    // grabs the desk's devices while no launcher runs.
    host.keep_desk_unusable(&mut journal);
    if !retry {
        tracing::warn!(
            target: target::SESSION,
            session_id = %journal.session_id,
            "a console was left private by a launcher that did not hand it back; locking it and restoring its monitors"
        );
    }
    let session_id = journal.session_id.clone();
    if !host.secure(&session_id, Some(&mut journal)).await {
        if !retry {
            if host.kept_private_by_design(&session_id).await {
                tracing::info!(
                    target: target::SESSION,
                    session_id = %session_id,
                    "the login session stays private (no lock screen without a display manager) until its account signs in through Arcen again or signs out"
                );
            } else {
                tracing::error!(
                    target: target::SESSION,
                    session_id = %session_id,
                    "the console session could not be locked; its monitors stay blank and the desk's input disabled until it is (retried every 10 s; or sign the session out)"
                );
            }
        }
        host.keep_desk_unusable(&mut journal);
        return false;
    }
    // The layout while the monitors are still blank (ADR 0025 §6).
    host.restore_layout().await;
    if !host.give_back(&journal) {
        return false;
    }
    host.remove_journal();
    tracing::info!(
        target: target::SESSION,
        session_id = %session_id,
        "the console left private is secured and handed back to the desk"
    );
    true
}

/// The console itself: X, logind, the root journals.
struct LiveRecovery;

impl ConsoleRecovery for LiveRecovery {
    fn read_journal(&mut self) -> Option<PrivacyJournal> {
        PrivacyJournal::read()
    }

    fn layout_session(&mut self) -> Option<String> {
        super::console_layout::journalled_session()
    }

    fn keep_desk_unusable(&mut self, journal: &mut PrivacyJournal) {
        keep_desk_unusable(journal);
    }

    async fn secure(&mut self, session_id: &str, journal: Option<&mut PrivacyJournal>) -> bool {
        let Some(journal) = journal else {
            return secure_session(session_id).await;
        };
        let secure = secure_session(session_id);
        tokio::pin!(secure);
        let mut tick = tokio::time::interval(UNUSABLE_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tokio::select! {
                secured = &mut secure => break secured,
                _ = tick.tick() => keep_desk_unusable(journal),
            }
        }
    }

    async fn kept_private_by_design(&mut self, session_id: &str) -> bool {
        kept_private_by_design(session_id).await
    }

    async fn restore_layout(&mut self) {
        super::console_layout::recover().await;
    }

    fn give_back(&mut self, journal: &PrivacyJournal) -> bool {
        match connect(&journal.display) {
            Ok(connection) => {
                restore_gamma(&connection, &journal.gamma);
                enable_x_devices(&connection, &journal.x_disabled)
            }
            Err(error) => {
                tracing::warn!(
                    target: target::SESSION,
                    %error,
                    "the console's display is gone; nothing to restore"
                );
                true
            }
        }
    }

    fn remove_journal(&mut self) {
        PrivacyJournal::remove();
    }
}

/// Blanks the journalled display again and disables the desk's devices in
/// its X server, journalling what it changed; never restores anything.
fn keep_desk_unusable(journal: &mut PrivacyJournal) {
    let Ok(connection) = connect(&journal.display) else {
        return;
    };
    let mut changed = false;
    if let Some(root) = connection.setup().roots.first().map(|screen| screen.root) {
        let crtcs = connection
            .randr_get_screen_resources_current(root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.crtcs)
            .unwrap_or_default();
        for crtc in crtcs {
            let Some(current) = connection
                .randr_get_crtc_gamma(crtc)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
            else {
                continue;
            };
            let blank = current
                .red
                .iter()
                .chain(&current.green)
                .chain(&current.blue)
                .all(|v| *v == 0);
            if !journal.gamma.iter().any(|saved| saved.crtc == crtc) {
                journal.gamma.push(if blank {
                    linear_ramp(crtc, current.red.len())
                } else {
                    SavedGamma {
                        crtc,
                        red: current.red.clone(),
                        green: current.green.clone(),
                        blue: current.blue.clone(),
                    }
                });
                changed = true;
            }
            if !blank && !current.red.is_empty() {
                let zeros = vec![0_u16; current.red.len()];
                let _ = connection
                    .randr_set_crtc_gamma(crtc, &zeros, &zeros, &zeros)
                    .map(|cookie| cookie.check());
                tracing::warn!(
                    target: target::SESSION,
                    crtc,
                    "a monitor of the unsecured console came back on; blanked again"
                );
            }
        }
    }
    match set_x_devices_enabled(&connection, &desk_device_nodes(), false) {
        Ok(nodes) => {
            for node in nodes {
                if !journal.x_disabled.contains(&node) {
                    tracing::warn!(
                        target: target::SESSION,
                        device = %node,
                        "the desk's input device is disabled in the unsecured console's X server"
                    );
                    journal.x_disabled.push(node);
                    changed = true;
                }
            }
        }
        Err(error) => tracing::error!(
            target: target::SESSION,
            %error,
            "the desk's input could not be disabled in the unsecured console's X server"
        ),
    }
    if changed {
        if let Err(error) = journal.write() {
            tracing::error!(target: target::SESSION, %error, "the console privacy journal could not be updated");
        }
    }
}

/// How often the Pier retries a console it could not secure.
const RECOVERY_RETRY: Duration = Duration::from_secs(10);
/// How often, meanwhile, it keeps the desk unusable (as a launcher's
/// `enforce` does): a re-plugged keyboard, a monitor turned on.
const UNUSABLE_TICK: Duration = Duration::from_secs(1);

/// One console launcher, or one recovery, at a time: a launcher holds it
/// from its open request to the end of its own clean-up, so a recovery
/// never touches a console a launcher is using.
static CONSOLE_GATE: std::sync::LazyLock<std::sync::Arc<tokio::sync::Mutex<()>>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(tokio::sync::Mutex::new(())));

/// The launcher process that holds [`CONSOLE_GATE`] (0: none, or not
/// spawned yet).
static GATE_HOLDER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Its start time (`/proc/<pid>/stat` field 22), so a reused pid is not
/// taken for it.
static GATE_HOLDER_START: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A process's state letter and start time from `/proc/<pid>/stat`.
fn process_state(pid: u32) -> Option<(String, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = after.split_whitespace().collect();
    // After the command: state is field 3, start time field 22.
    Some((fields.first()?.to_string(), fields.get(19)?.parse().ok()?))
}

/// [`CONSOLE_GATE`], held by a console launcher for its whole life.
pub(crate) struct ConsoleGate {
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl ConsoleGate {
    /// Names the launcher process holding the gate: once it has exited,
    /// the Pier's retries no longer wait for its clean-up.
    pub(crate) fn held_by(&self, pid: Option<u32>) {
        let start = pid.and_then(process_state).map_or(0, |(_, start)| start);
        GATE_HOLDER_START.store(start, std::sync::atomic::Ordering::SeqCst);
        GATE_HOLDER.store(pid.unwrap_or(0), std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for ConsoleGate {
    fn drop(&mut self) {
        GATE_HOLDER.store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) async fn console_gate() -> ConsoleGate {
    let guard = std::sync::Arc::clone(&CONSOLE_GATE).lock_owned().await;
    GATE_HOLDER.store(0, std::sync::atomic::Ordering::SeqCst);
    // A recovery the Pier started beside a launcher that had died finishes
    // before the next launcher touches the console.
    drop(RECOVERY.lock().await);
    ConsoleGate { _guard: guard }
}

/// Whether the launcher holding the gate has exited (gone, or a zombie
/// its broker has not reaped yet): its grabs are gone with it.
fn gate_holder_exited() -> bool {
    let pid = GATE_HOLDER.load(std::sync::atomic::Ordering::SeqCst);
    if pid == 0 {
        return false;
    }
    let start = GATE_HOLDER_START.load(std::sync::atomic::Ordering::SeqCst);
    process_state(pid).is_none_or(|(state, started)| {
        state == "Z" || state == "X" || (start != 0 && started != start)
    })
}

/// The Pier's watch over a console left unsecured: while its journal
/// stays and no console launcher runs, the session is tried again and
/// the desk kept unusable.
pub(crate) async fn guard_unsecured_console() {
    let mut tick = tokio::time::interval(UNUSABLE_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let retry_every =
        u32::try_from(RECOVERY_RETRY.as_secs() / UNUSABLE_TICK.as_secs()).unwrap_or(10);
    let mut ticks: u32 = 0;
    loop {
        tick.tick().await;
        // A joined Wayland session a dead launcher left unlocked is
        // retried here too, until it is secured.
        if PrivacyJournal::read().is_none() && !Path::new(WAYLAND_JOIN_JOURNAL).exists() {
            ticks = 0;
            continue;
        }
        // Only while no live launcher holds the console: one that died
        // (killed, crashed) left the desk with its grabs gone, and its
        // clean-up waits for the next sign-in.
        // RECOVERY first: a launcher handed the gate after this check
        // still waits for it (`console_gate`).
        let Ok(_recovery) = RECOVERY.try_lock() else {
            continue;
        };
        let gate = std::sync::Arc::clone(&CONSOLE_GATE).try_lock_owned();
        if gate.is_err() && !gate_holder_exited() {
            continue;
        }
        ticks = ticks.wrapping_add(1);
        if ticks % retry_every == 1 || retry_every <= 1 {
            recover(true).await;
        } else if let Some(mut journal) = PrivacyJournal::read() {
            keep_desk_unusable(&mut journal);
        }
        drop(gate);
    }
}

/// The Pier's watch over the console's login screen: one that GDM left
/// waiting for its terminal after a session ended (no X server, no shell,
/// nothing in front of the seat) is brought there, so the person at the
/// desk gets the login screen back; one GDM finished but processes it left
/// behind still keep is ended (#569); one stranded on its own terminal
/// after a desktop that shared it ended (not active, its input paused) is
/// replaced by a new one (#616). Only while no console launcher runs (a
/// sign-in brings it there itself).
pub(crate) async fn guard_login_screen() {
    let mut tick = tokio::time::interval(LOGIN_SCREEN_WATCH_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut watch = model::login_screen::StalledLoginScreens::default();
    let mut stranded = model::login_screen::StrandedLoginScreens::default();
    let mut lingering = model::login_screen::LingeringLoginScreens::default();
    // A replacement the previous Pier did not finish (stopped or killed
    // mid-way, #622) is finished first, before any sign-in.
    {
        let gate = std::sync::Arc::clone(&CONSOLE_GATE).lock_owned().await;
        finish_interrupted_replacement(&mut stranded).await;
        drop(gate);
    }
    loop {
        tick.tick().await;
        let Ok(gate) = std::sync::Arc::clone(&CONSOLE_GATE).try_lock_owned() else {
            continue;
        };
        // Nothing is brought anywhere on a console logind cannot describe.
        let Ok(sessions) = read_sessions().await else {
            continue;
        };
        // A finished login screen kept by processes it left behind, however
        // it was finished (a sign-in at the desk or Arcen's, #569): only
        // its own scope is ended.
        let kept: Vec<String> =
            model::login_screen::lingering_login_screens(&sessions, leader_running)
                .into_iter()
                .filter(|id| {
                    sessions
                        .iter()
                        .find(|fact| &fact.id == id)
                        .is_some_and(|fact| !session_processes(id, fact.uid).is_empty())
                })
                .collect();
        for id in lingering.observe(&kept, std::time::Instant::now()) {
            if let Some(fact) = sessions.iter().find(|fact| fact.id == id) {
                end_login_screen_leftovers(&id, fact.uid).await;
            }
        }
        let mut without_shell = Vec::new();
        for greeter in sessions.iter().filter(|fact| fact.is_console_greeter()) {
            if session_processes(&greeter.id, greeter.uid).is_empty() {
                without_shell.push(greeter.id.clone());
            }
        }
        let foreground_vt = foreground_vt();
        if let Some(id) = watch.observe(
            &sessions,
            &without_shell,
            foreground_vt,
            std::time::Instant::now(),
        ) {
            let activated = activate_session(&id).await;
            // The Pier brought it there: never taken for the console
            // recovering by itself.
            stranded.activated(&id);
            // A display manager fault: recorded at every profile.
            tracing::error!(
                target: target::SESSION,
                greeter_session = %id,
                activated,
                attempt = watch.attempts(&id),
                "the login screen was left waiting for its terminal after a session ended (GDM's switch was lost); it is brought there"
            );
        }
        // The console is not read again in between: a login screen brought
        // to its terminal just now is in front at the next look.
        else if let Some(action) = stranded.observe(
            &sessions,
            &without_shell,
            foreground_vt,
            // Read only for a login screen that is due.
            || super::login_session::console_host().login_screen,
            std::time::Instant::now(),
        ) {
            match action {
                model::login_screen::StrandedAction::Replace(replacement) => {
                    // The desk had no usable login screen: recorded at every
                    // profile.
                    tracing::error!(
                        target: target::SESSION,
                        greeter_session = replacement.greeter(),
                        vt = replacement.vt(),
                        attempt = stranded.attempts(replacement.greeter()),
                        "the login screen was left on its terminal without the console after a desktop that shared the terminal ended (not active, its input paused); it is replaced by a new one"
                    );
                    // Console sign-ins wait meanwhile: the gate is held.
                    let (outcome, request) = replace_stranded_login_screen(replacement).await;
                    if let Some(failure) = stranded.finished(&outcome, request) {
                        tracing::error!(
                            target: target::SESSION,
                            reason = failure.label(),
                            failed_in_a_row = model::login_screen::MAX_FAILED_REPLACEMENTS,
                            "stranded login screens are no longer replaced: the last replacements in a row brought no login screen back; the Pier tries again after somebody signs in"
                        );
                    }
                }
                model::login_screen::StrandedAction::Leave { greeter, reason } => {
                    // ADR 0025 §8: no login screen is asked of GDM here, so
                    // none is ended. Recorded at every profile.
                    tracing::error!(
                        target: target::SESSION,
                        greeter_session = %greeter,
                        login_screen = reason.label(),
                        "the login screen was left on its terminal without the console after a desktop that shared the terminal ended, but GDM's login screen is not this workstation's sign-in (another product runs it), so it is left as it is"
                    );
                }
            }
        }
        drop(gate);
    }
}

/// Finishes a stranded login screen's replacement that a stopped Pier left
/// behind (#622): its journal says the Pier ended the login screen, and the
/// console may be on the spare terminal or without any login screen. The
/// shared `login_screen::after_interruption` decides from the console as
/// it is now; nobody who moved it, and nobody in front, is touched.
async fn finish_interrupted_replacement(stranded: &mut model::login_screen::StrandedLoginScreens) {
    use model::login_screen::InterruptedReplacement;

    let Some(bytes) = read_root_journal(Path::new(LOGIN_SCREEN_REPLACEMENT_JOURNAL)) else {
        return;
    };
    let Some(record) = serde_json::from_slice::<model::login_screen::ReplacementRecord>(&bytes)
        .ok()
        .and_then(model::login_screen::ReplacementRecord::validated)
    else {
        tracing::warn!(
            target: target::SESSION,
            journal = LOGIN_SCREEN_REPLACEMENT_JOURNAL,
            "the login screen replacement's journal is not one Arcen wrote; it is removed"
        );
        remove_replacement_journal();
        return;
    };
    // logind may still be starting with the Pier: asked a few times.
    let mut read = read_sessions().await;
    for _ in 0..20 {
        if read.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        read = read_sessions().await;
    }
    let Ok(sessions) = read else {
        // Kept for the next start: nothing is decided on an unread console.
        tracing::error!(
            target: target::SESSION,
            greeter_session = %record.greeter,
            "a login screen replacement the Pier did not finish is not finished now: logind's sessions could not be read"
        );
        return;
    };
    let foreground = foreground_vt();
    let login_screen = super::login_session::console_host().login_screen;
    match model::login_screen::after_interruption(&record, &sessions, foreground, login_screen) {
        InterruptedReplacement::Settled(reason) => {
            tracing::info!(
                target: target::SESSION,
                greeter_session = %record.greeter,
                reason = reason.label(),
                foreground_vt = foreground,
                "a login screen replacement the Pier did not finish needs nothing more"
            );
            remove_replacement_journal();
        }
        InterruptedReplacement::ReturnOnly { spare, back } => {
            let home = return_from_spare(spare, back).await;
            // The desk was left on the spare terminal: recorded at every
            // profile.
            tracing::error!(
                target: target::SESSION,
                greeter_session = %record.greeter,
                spare_vt = spare,
                vt = back,
                returned = home,
                login_screen = login_screen.token(),
                "the Pier stopped during a login screen replacement and left the console on its spare terminal; it is switched back"
            );
            remove_replacement_journal();
        }
        InterruptedReplacement::Resume(replacement) => {
            // Recorded at every profile.
            tracing::error!(
                target: target::SESSION,
                greeter_session = %record.greeter,
                foreground_vt = foreground,
                resumes = replacement.record().resumes,
                "the Pier stopped during a login screen replacement and left the console without a login screen; the replacement is finished now"
            );
            if let Err(error) = write_replacement_journal(&replacement.record()) {
                tracing::error!(target: target::SESSION, %error, "the login screen replacement's journal could not be written");
            }
            let (outcome, request) = replace_stranded_login_screen(replacement).await;
            if let Some(failure) = stranded.finished(&outcome, request) {
                tracing::error!(
                    target: target::SESSION,
                    reason = failure.label(),
                    "stranded login screens are no longer replaced: the last replacements in a row brought no login screen back; the Pier tries again after somebody signs in"
                );
            }
        }
    }
}

fn write_replacement_journal(
    record: &model::login_screen::ReplacementRecord,
) -> Result<(), String> {
    let text = serde_json::to_vec(record).map_err(|error| error.to_string())?;
    write_root_journal(Path::new(LOGIN_SCREEN_REPLACEMENT_JOURNAL), &text)
        .map_err(|error| format!("login screen replacement journal: {error}"))
}

fn remove_replacement_journal() {
    let _ = std::fs::remove_file(LOGIN_SCREEN_REPLACEMENT_JOURNAL);
}

/// Replaces a login screen stranded on its own terminal (#616), as the
/// shared [`model::login_screen::LoginScreenReplacement`] decides: its
/// session is ended through logind, and the console is switched through a
/// spare terminal and back; GDM then puts a new login screen on its
/// initial terminal. Bounded by `REPLACEMENT_BUDGET`; every step is
/// re-decided from a fresh read, so nobody who came in front meanwhile is
/// switched away.
async fn replace_stranded_login_screen(
    mut replacement: model::login_screen::LoginScreenReplacement,
) -> (model::login_screen::ReplacementOutcome, Option<Vec<String>>) {
    let finished = run_replacement(&mut replacement).await;
    // Only a replacement that ran to its end forgets its journal: one the
    // Pier's stop cancelled keeps it for the next start (#622).
    remove_replacement_journal();
    (finished, replacement.request())
}

async fn run_replacement(
    replacement: &mut model::login_screen::LoginScreenReplacement,
) -> model::login_screen::ReplacementOutcome {
    use model::login_screen::{
        ReplacementAbandon, ReplacementFailure, ReplacementOutcome, ReplacementStep,
    };

    let greeter = replacement.greeter().to_owned();
    let deadline = tokio::time::Instant::now() + model::login_screen::REPLACEMENT_BUDGET;
    while tokio::time::Instant::now() < deadline {
        // Nothing is ended or switched on a console logind cannot describe.
        let Ok(sessions) = read_sessions().await else {
            tokio::time::sleep(Duration::from_millis(250)).await;
            continue;
        };
        match replacement.next(&sessions, foreground_vt(), std::time::Instant::now()) {
            ReplacementStep::End(id) => {
                // Journalled first: a Pier stopped from here on leaves a
                // console its next start finishes (#622). Nothing is ended
                // that could not be.
                if let Err(error) = write_replacement_journal(&replacement.record()) {
                    tracing::error!(
                        target: target::SESSION,
                        greeter_session = %id,
                        %error,
                        "the stranded login screen is not replaced: its replacement could not be journalled"
                    );
                    return ReplacementOutcome::Left;
                }
                let asked = terminate_login_screen(&id).await;
                tracing::info!(
                    target: target::SESSION,
                    greeter_session = %id,
                    asked,
                    "the stranded login screen's session is ended"
                );
            }
            ReplacementStep::Wait => tokio::time::sleep(Duration::from_millis(250)).await,
            ReplacementStep::SwitchThrough { spare, back } => {
                let (away, dwell, home) = switch_through_spare(spare, back).await;
                if home {
                    tracing::info!(
                        target: target::SESSION,
                        spare_vt = spare,
                        vt = back,
                        switched_away = away,
                        dwell_ms = u64::try_from(dwell.as_millis()).unwrap_or(u64::MAX),
                        "the console was switched through a spare terminal so GDM puts a new login screen on its terminal"
                    );
                } else {
                    tracing::error!(
                        target: target::SESSION,
                        spare_vt = spare,
                        vt = back,
                        foreground_vt = foreground_vt(),
                        "the console could not be switched back to the login screen's terminal"
                    );
                    return ReplacementOutcome::Failed(ReplacementFailure::SwitchBack);
                }
            }
            ReplacementStep::Done(id) => {
                // A sign-in that follows finds its shell listening.
                let uid = sessions
                    .iter()
                    .find(|fact| fact.id == id)
                    .map_or(0, |fact| fact.uid);
                while tokio::time::Instant::now() < deadline
                    && session_processes(&id, uid).is_empty()
                {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                tracing::info!(
                    target: target::SESSION,
                    replaced = %greeter,
                    greeter_session = %id,
                    shell_running = !session_processes(&id, uid).is_empty(),
                    "a new login screen is in front of the console, with its input"
                );
                return ReplacementOutcome::Replaced(id);
            }
            ReplacementStep::Return { spare, back } => {
                let home = return_from_spare(spare, back).await;
                tracing::info!(
                    target: target::SESSION,
                    spare_vt = spare,
                    vt = back,
                    returned = home,
                    "the console was switched back from the spare terminal so GDM puts a new login screen on its terminal"
                );
                if !home {
                    return ReplacementOutcome::Failed(ReplacementFailure::SwitchBack);
                }
            }
            ReplacementStep::AskDisplayManager => {
                // Read again just before the request: another product may
                // have taken the sign-in over meanwhile (ADR 0025 §8).
                let login_screen = super::login_session::console_host().login_screen;
                if login_screen.may_ask_for_login_screen() {
                    let asked = switch_to_login_screen().await;
                    // The switches did not bring GDM's login screen back:
                    // recorded at every profile.
                    tracing::error!(
                        target: target::SESSION,
                        greeter_session = %greeter,
                        asked,
                        "no login screen came back after the console was switched through a spare terminal; GDM is asked for one"
                    );
                } else {
                    tracing::error!(
                        target: target::SESSION,
                        greeter_session = %greeter,
                        login_screen = login_screen.token(),
                        "no login screen came back after the console was switched through a spare terminal, and GDM's login screen is no longer this workstation's sign-in, so GDM is not asked for one"
                    );
                }
            }
            ReplacementStep::Abandon(reason) => {
                if replacement.ended() {
                    // The stranded login screen was ended and nothing took
                    // its place: the desk has no login screen.
                    tracing::error!(
                        target: target::SESSION,
                        greeter_session = %greeter,
                        reason = reason.label(),
                        foreground_vt = foreground_vt(),
                        "the stranded login screen was ended but no new login screen came to the front; the desk has none until GDM starts one"
                    );
                } else if reason == ReplacementAbandon::NoLoginScreen {
                    tracing::error!(
                        target: target::SESSION,
                        greeter_session = %greeter,
                        reason = reason.label(),
                        foreground_vt = foreground_vt(),
                        "the stranded login screen went away by itself and no login screen came back; GDM is not asked for one by this replacement"
                    );
                } else {
                    tracing::warn!(
                        target: target::SESSION,
                        greeter_session = %greeter,
                        reason = reason.label(),
                        foreground_vt = foreground_vt(),
                        "the stranded login screen's replacement left the console as it is"
                    );
                }
                let outcome = if reason == ReplacementAbandon::NoLoginScreen {
                    ReplacementOutcome::Failed(ReplacementFailure::NoLoginScreen)
                } else {
                    ReplacementOutcome::Left
                };
                return outcome;
            }
        }
    }
    // A display manager fault: recorded at every profile.
    tracing::error!(
        target: target::SESSION,
        greeter_session = %greeter,
        ended = replacement.ended(),
        foreground_vt = foreground_vt(),
        "no new login screen came to the front of the console in time"
    );
    ReplacementOutcome::Failed(ReplacementFailure::TimedOut)
}

/// Switches the console to `spare`, keeps it there until the shared
/// `spare_dwell_over` says GDM had time to see it (logind showing the
/// switch, never less than the minimum dwell), then back to `back`, and
/// frees the spare terminal. Returns whether it reached the spare
/// terminal, how long it stayed, and whether `back` is in front again.
async fn switch_through_spare(spare: u32, back: u32) -> (bool, Duration, bool) {
    use crate::display::console_vt;

    let before = seat_active_session().await.unwrap_or_default();
    // A stop from here on (the task is dropped) still gives the console
    // back (#622).
    let guard = SpareTerminalReturn::arm(spare, back);
    // Each switch is bounded by `STRANDED_SWITCH_WAIT`.
    #[allow(clippy::disallowed_methods)]
    let away =
        tokio::task::spawn_blocking(move || console_vt::activate(spare, STRANDED_SWITCH_WAIT))
            .await
            .unwrap_or(false);
    let on_spare = std::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = seat_active_session().await;
        if model::login_screen::spare_dwell_over(on_spare.elapsed(), &before, now.as_deref()) {
            break;
        }
    }
    let dwell = on_spare.elapsed();
    // Back whatever happened, so the desk is never left on the spare
    // terminal; unless somebody switched the console elsewhere meanwhile.
    #[allow(clippy::disallowed_methods)]
    let home = tokio::task::spawn_blocking(move || {
        let now = console_vt::foreground();
        if away && now != Some(spare) {
            console_vt::disallocate(spare);
            return now == Some(back);
        }
        give_back_from_spare(spare, back)
    })
    .await
    .unwrap_or(false);
    guard.disarm();
    (away, dwell, home)
}

/// Switches the console back to `back` when `spare` is in front (twice at
/// most, each bounded), and frees `spare`. Whether `back` is in front.
fn give_back_from_spare(spare: u32, back: u32) -> bool {
    use crate::display::console_vt;

    if console_vt::foreground() != Some(spare) {
        return console_vt::foreground() == Some(back);
    }
    let home = console_vt::activate(back, STRANDED_SWITCH_WAIT)
        || console_vt::activate(back, STRANDED_SWITCH_WAIT);
    console_vt::disallocate(spare);
    home
}

/// [`give_back_from_spare`] off the runtime.
async fn return_from_spare(spare: u32, back: u32) -> bool {
    // Each switch is bounded by `STRANDED_SWITCH_WAIT`.
    #[allow(clippy::disallowed_methods)]
    let home = tokio::task::spawn_blocking(move || give_back_from_spare(spare, back))
        .await
        .unwrap_or(false);
    home
}

/// Gives the console back from the spare terminal when a replacement is
/// dropped mid-switch: the Pier is stopping (SIGTERM, `systemctl stop` or
/// `restart`, an upgrade) and its runtime cancels the watch (#622). Bounded;
/// a console somebody switched elsewhere is left alone. A Pier that is
/// killed leaves this to its next start, from the journal.
struct SpareTerminalReturn {
    spare: u32,
    back: u32,
    armed: bool,
}

/// How long a dropped replacement waits for a switch to the spare terminal
/// it asked for to land before it gives the console back.
const SPARE_RETURN_SETTLE: Duration = Duration::from_millis(500);

impl SpareTerminalReturn {
    const fn arm(spare: u32, back: u32) -> Self {
        Self {
            spare,
            back,
            armed: true,
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for SpareTerminalReturn {
    fn drop(&mut self) {
        use crate::display::console_vt;

        if !self.armed {
            return;
        }
        // A switch to the spare terminal may still be landing.
        let deadline = std::time::Instant::now() + SPARE_RETURN_SETTLE;
        while console_vt::foreground() != Some(self.spare) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if console_vt::foreground() == Some(self.spare) {
            let home = give_back_from_spare(self.spare, self.back);
            tracing::warn!(
                target: target::SESSION,
                spare_vt = self.spare,
                vt = self.back,
                returned = home,
                "the Pier stopped during a login screen replacement; the console is switched back from the spare terminal"
            );
        }
    }
}

/// The console seat's active session as logind reports it (empty: none),
/// `None` when logind did not answer.
async fn seat_active_session() -> Option<String> {
    let mut show = Command::new(LOGINCTL);
    show.args([
        "show-seat",
        model::CONSOLE_SEAT,
        "--property=ActiveSession",
        "--value",
    ]);
    let output = bounded_output(show).await?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// How long one switch of a stranded login screen's replacement waits for
/// its terminal to be in front.
const STRANDED_SWITCH_WAIT: Duration = Duration::from_secs(2);

/// Asks logind to end the login screen session `greeter_session`
/// (`TerminateSession`), whose X server lost its terminal.
async fn terminate_login_screen(greeter_session: &str) -> bool {
    if !safe_session_id(greeter_session) {
        return false;
    }
    let mut terminate = Command::new(LOGINCTL);
    terminate.args(["terminate-session", greeter_session]);
    bounded_output(terminate).await.is_some()
}

/// The virtual terminal in front (`/sys/class/tty/tty0/active`), 0 unknown.
fn foreground_vt() -> u32 {
    std::fs::read_to_string("/sys/class/tty/tty0/active")
        .ok()
        .and_then(|active| active.trim().strip_prefix("tty")?.parse().ok())
        .unwrap_or(0)
}

/// Ends the login screen session that took a remote-first sign-in when GDM
/// has finished it but processes it left behind keep it (an `ibus-daemon`
/// of a greeter shell): they keep the display manager's account
/// manager running, which lets the next login screen lose its terminal
/// switch when this session ends.
pub(crate) async fn end_finished_login_screen(greeter_session: &str) {
    let Some(fact) = session_fact(greeter_session).await else {
        return;
    };
    let leader_alive = fact.leader != 0 && leader_running(fact.leader);
    if !model::login_screen::finished_but_lingering(&fact, leader_alive) {
        return;
    }
    end_login_screen_leftovers(greeter_session, fact.uid).await;
}

/// Whether the session leader `pid` still runs: gone, or a zombie its
/// parent has not reaped yet, it does not.
fn leader_running(pid: u32) -> bool {
    process_state(pid).is_some_and(|(state, _)| state != "Z" && state != "X")
}

/// Ends what a finished login screen session left behind in its own scope
/// (shared `login_screen::LEFTOVER_SIGNALS`, through logind's
/// `KillSession`, which signals only that scope): never a user's
/// processes, and never `terminate-session`, which logind ignores for a
/// closing session (#569). Returns whether none is left.
async fn end_login_screen_leftovers(greeter_session: &str, uid: u32) -> bool {
    let leftovers = session_processes(greeter_session, uid);
    if leftovers.is_empty() {
        return true;
    }
    let (ended, signal) = end_leftovers_with(&[LOGINCTL], greeter_session, || {
        session_processes(greeter_session, uid).len()
    })
    .await;
    let processes = leftovers
        .iter()
        .map(|process| process.comm.as_str())
        .collect::<Vec<_>>()
        .join(",");
    if ended {
        tracing::info!(
            target: target::SESSION,
            greeter_session,
            leftovers = leftovers.len(),
            %processes,
            signal = signal.map_or("none", model::login_screen::LeftoverSignal::name),
            "the finished login screen's leftover processes are ended"
        );
    } else {
        tracing::warn!(
            target: target::SESSION,
            greeter_session,
            leftovers = leftovers.len(),
            %processes,
            "the finished login screen's leftover processes could not be ended"
        );
    }
    ended
}

/// Signals `greeter_session`'s scope through `loginctl` (a test stands in
/// its own) until `remaining` counts none of its processes: each signal of
/// `LEFTOVER_SIGNALS` in turn, given `LEFTOVER_GRACE`. Returns whether none
/// is left and the last signal sent.
async fn end_leftovers_with(
    loginctl: &[&str],
    greeter_session: &str,
    mut remaining: impl FnMut() -> usize,
) -> (bool, Option<model::login_screen::LeftoverSignal>) {
    if !safe_session_id(greeter_session) {
        return (false, None);
    }
    let mut sent = None;
    for signal in model::login_screen::LEFTOVER_SIGNALS {
        let mut kill = loginctl_command(loginctl);
        // Every process of the scope (`kill-session`'s default whom).
        kill.args([
            "kill-session",
            &format!("--signal={}", signal.name()),
            greeter_session,
        ]);
        if bounded_output(kill).await.is_none() {
            // Gone meanwhile (logind no longer knows it), or logind refused.
            return (remaining() == 0, sent);
        }
        sent = Some(signal);
        let deadline = tokio::time::Instant::now() + model::login_screen::LEFTOVER_GRACE;
        loop {
            if remaining() == 0 {
                return (true, sent);
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    (remaining() == 0, sent)
}

/// SSSD's configuration as SSSD loads it: `sssd.conf` and every
/// `conf.d/*.conf` snippet (root's, bounded), for the domain logon check.
pub(crate) fn sssd_files() -> Vec<model::domain_logon::SssdFile> {
    use std::io::Read as _;
    let read = |path: &Path| -> Option<String> {
        let metadata = std::fs::symlink_metadata(path).ok()?;
        if !metadata.file_type().is_file() || metadata.uid() != 0 || metadata.len() > 256 * 1024 {
            return None;
        }
        let mut text = String::new();
        std::fs::File::open(path)
            .ok()?
            .take(256 * 1024)
            .read_to_string(&mut text)
            .ok()?;
        Some(text)
    };
    let mut files = Vec::new();
    let protected = |path: &Path| {
        std::fs::symlink_metadata(path).is_ok_and(|metadata| {
            model::domain_logon::sssd_reads_snippet(
                metadata.file_type().is_file(),
                metadata.uid(),
                metadata.mode(),
            )
        })
    };
    if let Some(text) = read(Path::new("/etc/sssd/sssd.conf")) {
        files.push(model::domain_logon::SssdFile {
            name: "sssd.conf".to_owned(),
            text,
        });
    }
    if let Ok(entries) = std::fs::read_dir("/etc/sssd/conf.d") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !name.ends_with(".conf") || !protected(&entry.path()) {
                continue;
            }
            if let Some(text) = read(&entry.path()) {
                files.push(model::domain_logon::SssdFile { name, text });
            }
        }
    }
    files
}

/// Whether `username` resolves through SSSD (a domain account).
async fn domain_account(username: &str) -> bool {
    let mut getent = Command::new("/usr/bin/getent");
    getent.args(["-s", "sss", "passwd", username]);
    bounded_output(getent).await.is_some()
}

/// Why a domain account's remote-first sign-in through the login screen
/// would be refused by the domain's Group Policy before GDM even starts
/// it: the login screen's service is not weighed as an interactive logon
/// (the installer's SSSD snippet is missing), or the administrator took it
/// out of the interactive set.
pub(crate) async fn domain_refusal(username: &str, service: &str) -> Option<ConsoleRefusal> {
    use model::domain_logon::{domain_logons, DomainLogon};
    let logons = domain_logons(&sssd_files(), service);
    let blocking = logons.iter().find(|(_, logon)| match logon {
        DomainLogon::NotGpo | DomainLogon::Interactive => false,
        // The administrator's own map decides; only a deny is known now.
        DomainLogon::MappedByAdministrator { map } => map == "ad_gpo_map_deny",
        DomainLogon::RemovedByAdministrator | DomainLogon::Unmapped { .. } => true,
    })?;
    if !domain_account(username).await {
        return None;
    }
    let (domain, logon) = blocking;
    tracing::error!(
        target: target::SESSION,
        pam_service = service,
        %domain,
        decision = ?logon,
        "SSSD's Active Directory Group Policy access control does not weigh this remote-first sign-in as an interactive logon (rerun the installer, which maps it; or the administrator removed it)"
    );
    Some(match logon {
        DomainLogon::Unmapped { .. } => ConsoleRefusal::SignInUnavailable,
        _ => ConsoleRefusal::AccountDenied,
    })
}

/// Whether the login screen can take a remote sign-in on this host: Arcen's
/// PAM stack for the hook and its module are installed.
fn sign_in_components_installed() -> bool {
    let stack = std::fs::read_to_string(format!("/etc/pam.d/{}", greeter_token::PAM_SERVICE))
        .is_ok_and(|text| greeter_token::pam_stack_is_arcen(&text));
    let module = [
        "/usr/lib64/security",
        "/usr/lib/security",
        "/usr/lib/x86_64-linux-gnu/security",
    ]
    .iter()
    .any(|dir| Path::new(dir).join("pam_arcen_greeter.so").is_file());
    stack && module
}

/// Writes the token's record into GDM's runtime directory (root `0700`).
fn write_record(
    token: &str,
    record: &greeter_token::GreeterTokenRecord,
) -> Result<PathBuf, String> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
    let dir = Path::new(greeter_token::RECORD_DIR);
    if std::fs::symlink_metadata(dir.parent().ok_or("record directory has no parent")?)
        .map(|metadata| !metadata.is_dir() || metadata.uid() != 0)
        .unwrap_or(true)
    {
        return Err("GDM's runtime directory is missing or not root's".to_owned());
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("record directory: {error}")),
    }
    let metadata = std::fs::symlink_metadata(dir).map_err(|error| error.to_string())?;
    if !greeter_token::record_dir_trustworthy(metadata.is_dir(), metadata.uid(), 0, metadata.mode())
    {
        // Ours, but loosened: tighten it rather than refuse a sign-in.
        if metadata.is_dir() && metadata.uid() == 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| error.to_string())?;
        } else {
            return Err("record directory is not root's".to_owned());
        }
    }
    let name = greeter_token::record_name(token).ok_or("token is malformed")?;
    let path = dir.join(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|error| format!("record: {error}"))?;
    file.write_all(record.encode().as_bytes())
        .map_err(|error| format!("record: {error}"))?;
    Ok(path)
}

/// The login screen's processes that are its own (not the display
/// manager's worker, which runs as root): its display server and shell.
async fn login_screen_processes(greeter_session: &str) -> Option<Vec<SessionProcess>> {
    let uid = session_fact(greeter_session)
        .await
        .filter(|fact| fact.class == "greeter")
        .map(|fact| fact.uid)?;
    Some(session_processes(greeter_session, uid))
}

fn shell_pids(processes: &[SessionProcess]) -> Vec<u32> {
    processes
        .iter()
        .filter(|process| process.comm == "gnome-shell")
        .map(|process| process.pid)
        .collect()
}

/// Waits (bounded) until the login screen a remote-first sign-in goes
/// through runs its shell, and returns that login screen. One that lost
/// GDM's terminal switch while nothing is in front of the seat
/// ([`model::login_screen`]) is brought to its terminal, which lets GDM
/// start its X server and shell; a login screen GDM replaced meanwhile is
/// followed.
pub(crate) async fn ready_login_screen(greeter_session: &str) -> Result<String, ConsoleRefusal> {
    use model::login_screen::LoginScreenStep;
    let deadline = tokio::time::Instant::now() + LOGIN_SCREEN_READY;
    let mut greeter = greeter_session.to_owned();
    let mut brought = 0_u32;
    loop {
        let read = read_sessions().await;
        let processes = login_screen_processes(&greeter).await.unwrap_or_default();
        let shell_running = !shell_pids(&processes).is_empty();
        // An unreadable logind proves nothing about the login screen: wait.
        let step = read.as_ref().map_or(LoginScreenStep::Wait, |sessions| {
            model::login_screen::step(sessions, &greeter, shell_running)
        });
        match step {
            LoginScreenStep::Ready => {
                if brought > 0 {
                    tracing::info!(
                        target: target::SESSION,
                        greeter_session = %greeter,
                        "the login screen runs after it was brought to its terminal"
                    );
                }
                return Ok(greeter);
            }
            LoginScreenStep::BringToTerminal(id) if brought < LOGIN_SCREEN_BRING_ATTEMPTS => {
                brought += 1;
                let activated = activate_session(&id).await;
                // A display manager fault: recorded at every profile.
                tracing::error!(
                    target: target::SESSION,
                    greeter_session = %id,
                    activated,
                    "the login screen was waiting for its terminal with nothing in front (GDM's switch was lost while the previous session ended); it is brought there"
                );
            }
            LoginScreenStep::Gone => {
                if let Some(next) = read.iter().flatten().find(|fact| fact.is_console_greeter()) {
                    next.id.clone_into(&mut greeter);
                    continue;
                }
            }
            LoginScreenStep::BringToTerminal(_) | LoginScreenStep::Wait => {}
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::error!(
                target: target::SESSION,
                greeter_session = %greeter,
                brought,
                processes = processes.len(),
                "the login screen's shell is not running"
            );
            return Err(ConsoleRefusal::SignInUnavailable);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Gives the sign-in token to the login screen's own bus connections only
/// (never broadcast): the processes of gnome-shell in the login screen's
/// session. Owns the credential name until the sign-in completes: the
/// login screen checks the sender against the name's owner.
struct TokenSender {
    connection: zbus::Connection,
    greeter_session: String,
}

impl TokenSender {
    async fn new(greeter_session: &str) -> Result<Self, String> {
        use zbus::fdo::{RequestNameFlags, RequestNameReply};
        let connection = zbus::Connection::system()
            .await
            .map_err(|error| format!("system bus: {error}"))?;
        let reply = connection
            .request_name_with_flags(greeter_token::BUS_NAME, RequestNameFlags::DoNotQueue.into())
            .await
            .map_err(|error| format!("credential name: {error}"))?;
        if reply != RequestNameReply::PrimaryOwner {
            return Err("another service owns the login screen's credential name".to_owned());
        }
        // The login screen's proxy follows the name's owner: give it a
        // moment to see the new owner before the signal arrives.
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(Self {
            connection,
            greeter_session: greeter_session.to_owned(),
        })
    }

    /// Sends `token` to every shell connection of the login screen; how
    /// many took it. `unspent`, when given, is checked again just before
    /// each signal: a shell that receives the token while its conversation
    /// already runs restarts it, which must never happen once the PAM
    /// module has spent the record.
    async fn send(&self, token: &str, unspent: Option<&Path>) -> Result<usize, String> {
        use zbus::fdo::DBusProxy;
        let shells = shell_pids(
            &login_screen_processes(&self.greeter_session)
                .await
                .ok_or("the login screen's session is gone")?,
        );
        if shells.is_empty() {
            return Err("the login screen's shell is not running".to_owned());
        }
        let proxy = DBusProxy::new(&self.connection)
            .await
            .map_err(|error| error.to_string())?;
        let mut targets = Vec::new();
        for name in proxy
            .list_names()
            .await
            .map_err(|error| error.to_string())?
        {
            if !name.as_str().starts_with(':') {
                continue;
            }
            if let Ok(pid) = proxy.get_connection_unix_process_id(name.as_ref()).await {
                if shells.contains(&pid) {
                    targets.push(name);
                }
            }
        }
        for target in &targets {
            if unspent.is_some_and(|record| !record.exists()) {
                break;
            }
            self.connection
                .emit_signal(
                    Some(target.as_ref()),
                    greeter_token::OBJECT_PATH,
                    greeter_token::INTERFACE,
                    greeter_token::SIGNAL,
                    &(token,),
                )
                .await
                .map_err(|error| format!("credential signal: {error}"))?;
        }
        Ok(targets.len())
    }
}

impl Drop for TokenSender {
    /// Keeps owning the name until a late sign-in could still complete.
    fn drop(&mut self) {
        let connection = self.connection.clone();
        tokio::spawn(async move {
            tokio::time::sleep(SIGN_IN_TIMEOUT).await;
            let _ = connection.release_name(greeter_token::BUS_NAME).await;
        });
    }
}

/// Issues a one-time token for `username`/`uid` and writes its record.
fn issue_token(username: &str, uid: u32) -> Result<(String, PathBuf), ConsoleRefusal> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let record = greeter_token::GreeterTokenRecord::issue(username, uid, now)
        .ok_or(ConsoleRefusal::SignInUnavailable)?;
    let mut bytes = [0_u8; greeter_token::TOKEN_BYTES];
    getrandom::getrandom(&mut bytes).map_err(|_| ConsoleRefusal::SignInUnavailable)?;
    let token = greeter_token::token_text(&bytes);
    bytes.fill(0);
    let record_path = write_record(&token, &record).map_err(|error| {
        tracing::error!(target: target::SESSION, %error, "the one-time sign-in record could not be written");
        ConsoleRefusal::SignInUnavailable
    })?;
    Ok((token, record_path))
}

/// Completes a remote-first sign-in through GDM's login screen and returns
/// the session it started (or, when the user already had one GDM started,
/// resumed). The caller proved the user's password with its own PAM
/// service and account checks first.
pub(crate) async fn sign_in_through_greeter(
    greeter_session: &str,
    username: &str,
    uid: u32,
) -> Result<String, ConsoleRefusal> {
    if !sign_in_components_installed() {
        tracing::error!(
            target: target::SESSION,
            pam_service = greeter_token::PAM_SERVICE,
            "the login screen's remote sign-in is not installed (rerun the installer)"
        );
        return Err(ConsoleRefusal::SignInUnavailable);
    }
    if let Some(refusal) = domain_refusal(username, greeter_token::PAM_SERVICE).await {
        return Err(refusal);
    }
    let (mut token, mut record_path) = issue_token(username, uid)?;
    struct Spend(PathBuf);
    impl Drop for Spend {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let mut spend = Spend(record_path.clone());
    // Whether the login screen was in front when it was handed the
    // sign-in: one that comes to the front afterwards restarts its
    // conversation (`model::sign_in_dropped_by_login_screen`).
    let mut hand_over = model::GreeterHandOver::new(&read_sessions().await, greeter_session);
    let sender = TokenSender::new(greeter_session).await.map_err(|error| {
        tracing::error!(target: target::SESSION, %error, "the login screen could not be given the sign-in");
        ConsoleRefusal::SignInUnavailable
    })?;
    let sent = sender.send(&token, None).await;
    let mut sent_at = tokio::time::Instant::now();
    let mut resends = 0_u32;
    match sent {
        // A shell that has not joined the system bus yet: given again below.
        Ok(0) => {
            tracing::warn!(target: target::SESSION, "no login-screen connection took the sign-in token yet");
        }
        Ok(connections) => tracing::info!(
            target: target::SESSION,
            username,
            greeter_session,
            connections,
            "remote-first sign-in handed to the login screen (one-time token)"
        ),
        Err(error) => {
            tracing::error!(target: target::SESSION, %error, "the login screen could not be given the sign-in");
            return Err(ConsoleRefusal::SignInUnavailable);
        }
    }
    let deadline = tokio::time::Instant::now() + SIGN_IN_TIMEOUT;
    let mut spent_logged = false;
    let mut brought_forward = 0_u32;
    while tokio::time::Instant::now() < deadline {
        if !spent_logged && !record_path.exists() {
            spent_logged = true;
            tracing::info!(target: target::SESSION, "the login screen spent the sign-in token");
        }
        // A shell that started a moment ago may not have listened yet: the
        // token goes again while nothing has spent it.
        if !spent_logged
            && resends < TOKEN_RESENDS
            && sent_at.elapsed() >= TOKEN_RESEND_AFTER
            && record_path.exists()
        {
            resends += 1;
            sent_at = tokio::time::Instant::now();
            let sent = sender.send(&token, Some(&record_path)).await;
            tracing::warn!(
                target: target::SESSION,
                resends,
                connections = sent.as_ref().map_or(0, |count| *count),
                "the login screen had not taken the sign-in token; it is given again"
            );
        }
        // An unreadable logind shows no session yet: asked again on the next
        // poll, until the sign-in's deadline.
        let Ok(sessions) = read_sessions().await else {
            tokio::time::sleep(Duration::from_millis(250)).await;
            continue;
        };
        if let Some(session) = sessions
            .iter()
            .find(|session| session.uid == uid && session.is_console_desktop() && session.active)
        {
            tracing::info!(
                target: target::SESSION,
                session_id = %session.id,
                service = %session.service,
                "GDM started the user's console session"
            );
            return Ok(session.id.clone());
        }
        // The login screen came to the front after it took the sign-in and
        // restarted its conversation, which stopped the session's start
        // (#599): it is in front now and is handed the sign-in once more,
        // with a new one-time token for the password the Pier already
        // checked.
        if hand_over.hand_again(&sessions, uid, greeter_session, spent_logged) {
            tracing::warn!(
                target: target::SESSION,
                greeter_session,
                "the login screen came to the front after it took the sign-in and dropped it (GNOME restarts its sign-in when its session becomes active); it is handed the sign-in again"
            );
            // Its restarted conversation presents the spent token first.
            tokio::time::sleep(HAND_AGAIN_AFTER).await;
            // The first token is spent: a session its conversation opens
            // late is locked on every way out from here (#615).
            (token, record_path) = match issue_token(username, uid) {
                Ok(issued) => issued,
                Err(refusal) => {
                    if hand_over.any_token_spent(false) {
                        lock_late_console_session(uid).await;
                    }
                    return Err(refusal);
                }
            };
            spend = Spend(record_path.clone());
            spent_logged = false;
            resends = 0;
            sent_at = tokio::time::Instant::now();
            match sender.send(&token, Some(&record_path)).await {
                Ok(connections) => tracing::info!(
                    target: target::SESSION,
                    connections,
                    "remote-first sign-in handed to the login screen again (one-time token)"
                ),
                Err(error) => {
                    tracing::error!(target: target::SESSION, %error, "the login screen could not be given the sign-in again");
                    drop(spend);
                    if hand_over.any_token_spent(false) {
                        lock_late_console_session(uid).await;
                    }
                    return Err(ConsoleRefusal::SignInUnavailable);
                }
            }
            continue;
        }
        // GDM put a new login screen in front of the session before it was
        // ever shown: bring it forward (the desk's input is already off).
        if let model::SignInSettlement::BringForward(id) =
            model::settle_sign_in(&sessions, uid, greeter_session)
        {
            if brought_forward < SIGN_IN_BRING_FORWARD_ATTEMPTS {
                brought_forward += 1;
                let activated = activate_session(&id).await;
                tracing::warn!(
                    target: target::SESSION,
                    session_id = %id,
                    activated,
                    "the display manager put a new login screen in front of the signed-in session; it is brought forward"
                );
                if activated {
                    return Ok(id);
                }
                continue;
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // A first token spent before the sign-in was handed again counts too:
    // its conversation's session may still appear.
    let token_spent = hand_over.any_token_spent(!record_path.exists());
    tracing::error!(
        target: target::SESSION,
        token_spent,
        "the login screen did not start the session in time"
    );
    if token_spent {
        lock_late_console_session(uid).await;
    }
    drop(spend);
    Err(ConsoleRefusal::SignInFailed)
}

/// A remote-first sign-in that ends without its session after a token was
/// spent: GDM may still finish it, so a session of `uid`'s that appears
/// within `SIGN_IN_TIMEOUT` is locked, never left open at the desk.
async fn lock_late_console_session(uid: u32) {
    let late = tokio::time::Instant::now() + SIGN_IN_TIMEOUT;
    while tokio::time::Instant::now() < late {
        if let Some(session) = read_sessions()
            .await
            .into_iter()
            .flatten()
            .find(|session| session.uid == uid && session.is_console_desktop())
        {
            let locked = secure_session(&session.id).await;
            tracing::warn!(
                target: target::SESSION,
                session_id = %session.id,
                locked,
                "the late console session is locked"
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Waits, with the desk already private (kept so on every tick), until GDM
/// has finished the login screen that took a remote-first sign-in, and
/// brings `session` forward again when GDM put a new login screen in front
/// of it. Gives up at `until` at the latest. Returns whether `session` is
/// in the foreground.
pub(crate) async fn settle_signed_in_session(
    greeter_session: &str,
    uid: u32,
    session: &str,
    privacy: &mut ConsolePrivacy,
    until: tokio::time::Instant,
) -> bool {
    let deadline = (tokio::time::Instant::now() + SIGN_IN_SETTLE_TIMEOUT).min(until);
    let mut settled_since: Option<tokio::time::Instant> = None;
    let mut active_since: Option<tokio::time::Instant> = None;
    let mut brought_forward = 0_u32;
    loop {
        let read = read_sessions().await;
        let now = tokio::time::Instant::now();
        // An unreadable logind proves neither that the session is in front
        // nor that the login screen finished: nothing settles on it.
        let mine_active = read
            .iter()
            .flatten()
            .any(|fact| fact.id == session && fact.active);
        active_since = if mine_active {
            active_since.or(Some(now))
        } else {
            None
        };
        let settlement = read
            .as_ref()
            .map_or(model::SignInSettlement::Pending, |sessions| {
                model::settle_sign_in(sessions, uid, greeter_session)
            });
        match settlement {
            model::SignInSettlement::Settled(id) if id == session => {
                let since = *settled_since.get_or_insert(now);
                if now.duration_since(since) >= SIGN_IN_SETTLE {
                    tracing::info!(
                        target: target::SESSION,
                        session_id = %session,
                        brought_forward,
                        "the login screen finished; the signed-in session stays in front"
                    );
                    return true;
                }
            }
            model::SignInSettlement::BringForward(id)
                if id == session && brought_forward < SIGN_IN_BRING_FORWARD_ATTEMPTS =>
            {
                settled_since = None;
                brought_forward += 1;
                let activated = activate_session(session).await;
                tracing::warn!(
                    target: target::SESSION,
                    session_id = %session,
                    activated,
                    "the display manager put a new login screen in front of the signed-in session; it is brought forward"
                );
            }
            _ => {
                settled_since = None;
                // A display manager that keeps its login screen after the
                // sign-in: the session has been in front long enough.
                if active_since
                    .is_some_and(|since| now.duration_since(since) >= SIGN_IN_KEEPS_GREETER)
                {
                    return true;
                }
            }
        }
        if now >= deadline {
            tracing::warn!(
                target: target::SESSION,
                session_id = %session,
                in_front = mine_active,
                brought_forward,
                "the login screen had not settled after the sign-in"
            );
            return mine_active;
        }
        // A VT switch, or the session's own colour settings once it is in
        // front, may undo the blanking; new desk devices are taken too.
        privacy.enforce();
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// What a returning Deck's attachment does to the console, as steps a
/// test can stand in for.
pub(crate) trait ConsoleDesk {
    async fn sessions(&mut self) -> SessionRead;
    fn disable_input(&mut self) -> Result<(), ConsoleRefusal>;
    async fn activate(&mut self, session_id: &str) -> bool;
    /// Blanks the desk's monitors only.
    fn blank(&mut self) -> Result<(), ConsoleRefusal>;
    /// Blanks the desk's monitors and keeps its input disabled.
    fn arm(&mut self) -> Result<(), ConsoleRefusal>;
    async fn unlock(&mut self, session_id: &str);
    async fn hand_back(&mut self, session_id: &str) -> bool;
    /// The shared pre-exposure gate with what the desk has proved so far;
    /// `locked_until_isolated` when the transition shows only the session's
    /// lock screen and it is unlocked only after isolation.
    fn admit_before_exposure(&mut self, locked_until_isolated: bool) -> Result<(), ConsoleRefusal>;
}

/// Makes the console private again for a returning Deck (ADR 0025), or
/// says why it may not (the reason the returning Deck is shown).
///
/// The console is decided afresh (`decide_reattach`): only this session
/// of `uid`, still the one the decision attaches, is touched. When it has
/// to be brought forward from behind a login screen, the desk's input is
/// disabled before it is shown, and its monitors are blanked before it is
/// shown where the X server keeps the ramps of an inactive VT (Xorg
/// re-applies them when the VT comes back), and in any case as soon as it
/// is shown. Any failure after that hands the console back: locked (or
/// covered by a login screen) before the desk gets its monitors and input
/// back.
pub(crate) async fn reattach<D: ConsoleDesk>(
    desk: &mut D,
    session_id: &str,
    uid: u32,
    host: model::ConsoleHost,
) -> Result<(), ConsoleRefusal> {
    let sessions = desk.sessions().await;
    let activate = match model::decide_reattach_read(&sessions, uid, session_id, host) {
        Ok(activate) => activate,
        Err(refusal) => {
            tracing::warn!(
                target: target::SESSION,
                session_id,
                reason_class = refusal.token(),
                "the console changed while the Deck was away; the returning Deck is not attached"
            );
            return Err(refusal);
        }
    };
    // A session logind shows locked stays locked until the desk is private
    // (`unlock` below comes last), so bringing it forward shows its lock
    // screen only.
    let locked = sessions
        .iter()
        .flatten()
        .any(|fact| fact.id == session_id && fact.locked);
    if activate {
        if let Err(refusal) = desk.disable_input() {
            tracing::error!(
                target: target::SESSION,
                reason_class = refusal.token(),
                "the desk's input could not be disabled; the session is not brought forward"
            );
            desk.hand_back(session_id).await;
            return Err(refusal);
        }
        // Blank on the inactive VT too, before it is shown, as far as Xorg
        // allows; a failure here is retried below once the session is in
        // front. (Under best-effort desk privacy a desk input that could not
        // be disabled was recorded and reported rather than refused.)
        if let Err(refusal) = desk.blank() {
            tracing::warn!(
                target: target::SESSION,
                reason_class = refusal.token(),
                "the console's monitors could not be blanked behind the login screen; they are blanked as soon as the session is in front"
            );
        }
        // Before the session may show on the desk's monitors: a desk that
        // is not proved isolated (an absent display and a failed blank prove
        // nothing) refuses a required desk here, and a best-effort one goes
        // on with the gap recorded.
        if let Err(refusal) = desk.admit_before_exposure(locked) {
            tracing::error!(
                target: target::SESSION,
                reason_class = refusal.token(),
                "the desk is not proved private before the session is brought forward; the returning Deck is not attached"
            );
            desk.hand_back(session_id).await;
            return Err(refusal);
        }
        if !desk.activate(session_id).await {
            tracing::error!(
                target: target::SESSION,
                session_id,
                "the console session could not be brought forward for the returning Deck"
            );
            desk.hand_back(session_id).await;
            return Err(ConsoleRefusal::SessionUnreachable);
        }
    }
    if let Err(refusal) = desk.arm() {
        tracing::error!(
            target: target::SESSION,
            reason_class = refusal.token(),
            brought_forward = activate,
            "the console could not be made private again; it is handed back locked"
        );
        desk.hand_back(session_id).await;
        return Err(refusal);
    }
    // Only now, with the desk private, may the session open: the gate again
    // with what is proved now (an unlock is the transition, so a lock is no
    // excuse here).
    if let Err(refusal) = desk.admit_before_exposure(false) {
        tracing::error!(
            target: target::SESSION,
            reason_class = refusal.token(),
            brought_forward = activate,
            "the desk is not proved private before the session is unlocked; it is handed back locked"
        );
        desk.hand_back(session_id).await;
        return Err(refusal);
    }
    desk.unlock(session_id).await;
    Ok(())
}

/// The real console for [`reattach`].
pub(crate) struct LiveDesk<'a> {
    pub(crate) privacy: &'a mut ConsolePrivacy,
    pub(crate) display: &'a SessionDisplay,
    pub(crate) session_id: &'a str,
    /// The Deck's layout, laid out (or proved) before the session opens.
    pub(crate) layout: Option<(&'a [arcen_outputs::console_layout::ConsoleHeadRequest], u32)>,
    /// The Deck has one display: a layout that cannot be laid again leaves
    /// the desktop as it is, as at a sign-in.
    pub(crate) one_display: bool,
    /// Why the desktop is shown as it is.
    pub(crate) layout_kept: Option<&'static str>,
    /// Set when the Deck cannot be served: the session was not unlocked and
    /// the console is handed back.
    pub(crate) layout_failed: bool,
}

impl ConsoleDesk for LiveDesk<'_> {
    async fn sessions(&mut self) -> SessionRead {
        read_sessions().await
    }

    fn disable_input(&mut self) -> Result<(), ConsoleRefusal> {
        self.privacy.disable_input()
    }

    async fn activate(&mut self, session_id: &str) -> bool {
        // From here the session may be on the desk's monitors: the
        // launcher does not leave before it is handed back.
        self.privacy.mark_brought_forward();
        activate_session(session_id).await
    }

    fn blank(&mut self) -> Result<(), ConsoleRefusal> {
        self.privacy.blank(self.display, self.session_id)
    }

    fn arm(&mut self) -> Result<(), ConsoleRefusal> {
        self.privacy.arm(self.display, self.session_id)
    }

    async fn unlock(&mut self, session_id: &str) {
        if let Some((requests, uid)) = self.layout {
            if let Err(failure) = self
                .privacy
                .refresh_layout(self.display, self.session_id, uid, requests)
                .await
            {
                tracing::error!(
                    target: target::SESSION,
                    reason_class = failure.token,
                    detail = %failure.detail,
                    one_display = self.one_display,
                    "the console could not take the returning Deck's layout again"
                );
                // The restore may have lit a monitor: the desk is proved
                // private once more before the session may open.
                if !self.one_display || self.admit_before_exposure(false).is_err() {
                    self.layout_failed = true;
                    hand_back(self.privacy, session_id).await;
                    return;
                }
                self.layout_kept = Some(failure.token);
            }
        }
        if let Err(error) = super::launcher::unlock_logind_session_id(session_id).await {
            tracing::warn!(target: target::SESSION, %error, "the rejoined console session could not be unlocked");
        }
    }

    async fn hand_back(&mut self, session_id: &str) -> bool {
        hand_back(self.privacy, session_id).await
    }

    fn admit_before_exposure(&mut self, locked_until_isolated: bool) -> Result<(), ConsoleRefusal> {
        let exposure = self.privacy.pre_exposure(locked_until_isolated);
        self.privacy.admit_before_exposure(exposure)
    }
}

#[cfg(test)]
mod tests {
    /// R3-13 (#799): an X server that accepts the connection but never
    /// answers the handshake cannot hold the readiness wait past its
    /// deadline, on the launcher's single-thread runtime, and the abandoned
    /// worker's socket is shut down.
    #[tokio::test]
    async fn an_x_server_that_never_answers_is_bounded_by_the_readiness_deadline() {
        use std::os::unix::fs::PermissionsExt as _;

        let number = 7_900 + std::process::id() % 1_000;
        let dir = std::env::temp_dir().join(format!("arcen-x-unanswered-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("X");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let xauthority = dir.join("Xauthority");
        std::fs::write(&xauthority, b"").unwrap();
        std::fs::set_permissions(&xauthority, std::fs::Permissions::from_mode(0o600)).unwrap();
        super::TEST_X_SOCKETS
            .lock()
            .unwrap()
            .insert(number, socket.clone());
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            use std::io::Read as _;
            // Accepts, never answers, and sees the client give up.
            let (mut client, _) = listener.accept().unwrap();
            let mut ignored = Vec::new();
            let _ = client.read_to_end(&mut ignored);
            let _ = closed_tx.send(());
        });
        let uid = nix::unistd::getuid().as_raw();
        let display =
            super::session_display(&format!(":{number}"), Some(&xauthority), Some(uid)).unwrap();

        let started = std::time::Instant::now();
        let answer = super::wait_for_display_until(
            tokio::time::Instant::now() + std::time::Duration::from_millis(500),
            || Some(display.clone()),
        )
        .await;

        assert!(answer.is_none(), "a display that never answered was ready");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the wait outlived its deadline: {:?}",
            started.elapsed()
        );
        closed_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the abandoned handshake's socket was shut down");
        server.join().unwrap();
        super::TEST_X_SOCKETS.lock().unwrap().remove(&number);
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    /// #713 R3-08: the console's process discovery (which supplies
    /// `DISPLAY` and `XAUTHORITY`) takes a process as the session's only by
    /// the session's own path from the root. Before, a cgroup that merely
    /// ended with it passed, under another hierarchy or a subtree the
    /// account was delegated.
    #[test]
    fn only_the_sessions_own_scope_proves_a_console_process() {
        let own = "0::/user.slice/user-1000.slice/session-3.scope\n";
        assert!(in_session_scope(own, 1000, "3"));
        assert!(in_session_scope(
            "0::/user.slice/user-1000.slice/session-3.scope/app\n",
            1000,
            "3"
        ));
        for elsewhere in [
            "0::/system.slice/x.service/user.slice/user-1000.slice/session-3.scope\n",
            "0::/user.slice/user-1000.slice/user@1000.service/user.slice/user-1000.slice/session-3.scope\n",
            "0::/user.slice/user-1000.slice/session-4.scope\n",
            "0::/user.slice/user-1001.slice/session-3.scope\n",
        ] {
            assert!(!in_session_scope(elsewhere, 1000, "3"), "{elsewhere}");
        }
    }

    /// A session that did not lock, in front, on a host whose login screen
    /// is `login_screen`: records each request for a login screen.
    struct UnlockedInFront {
        login_screen: model::LoginScreen,
        switches: u32,
        login_screen_asked: u32,
    }

    impl UnlockedConsole for UnlockedInFront {
        async fn hand_back(
            &mut self,
            _session_id: &str,
            _unlocked_for: Duration,
        ) -> model::UnlockedHandBack {
            if self.switches == 0 {
                model::UnlockedHandBack::BehindLoginScreen
            } else {
                model::UnlockedHandBack::InBackground
            }
        }

        fn login_screen(&mut self) -> model::LoginScreen {
            self.login_screen_asked += 1;
            self.login_screen
        }

        async fn switch_to_login_screen(&mut self) -> bool {
            self.switches += 1;
            true
        }
    }

    fn secure_unlocked_on(login_screen: model::LoginScreen) -> (bool, UnlockedInFront) {
        let mut console = UnlockedInFront {
            login_screen,
            switches: 0,
            login_screen_asked: 0,
        };
        let secured = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
            .block_on(secure_unlocked_with(&mut console, "26", Duration::ZERO));
        (secured, console)
    }

    #[test]
    fn a_session_that_did_not_lock_gets_no_gdm_login_screen_where_another_product_runs_sign_in() {
        // GDM's own login screen: asked for one, as before.
        let (secured, console) = secure_unlocked_on(model::LoginScreen::Shown);
        assert!(secured);
        assert_eq!(console.switches, 1);
        // Another product runs the sign-in (or that cannot be ruled out):
        // never asked; the desk stays private and the lock is retried.
        for login_screen in [model::LoginScreen::Withheld, model::LoginScreen::Unproven] {
            for _retry in 0..3 {
                let (secured, console) = secure_unlocked_on(login_screen);
                assert!(!secured, "{login_screen:?}");
                assert_eq!(console.switches, 0, "{login_screen:?}");
                assert_eq!(console.login_screen_asked, 1);
            }
        }
        forget_kept_private_report();
    }

    /// A console left behind by a launcher that died (killed, crashed):
    /// records what recovery does to it, in order.
    struct DeadLauncherConsole {
        journal: Option<PrivacyJournal>,
        layout_session: Option<String>,
        locks: bool,
        devices_back: bool,
        log: Vec<&'static str>,
    }

    impl DeadLauncherConsole {
        fn new(locks: bool) -> Self {
            Self {
                journal: Some(PrivacyJournal {
                    session_id: "c7".to_owned(),
                    display: SessionDisplay {
                        display: ":1".to_owned(),
                        number: 1,
                        xauthority: PathBuf::from("/run/user/1000/gdm/Xauthority"),
                        uid: Some(1000),
                    },
                    gamma: Vec::new(),
                    x_disabled: Vec::new(),
                }),
                layout_session: Some("c7".to_owned()),
                locks,
                devices_back: true,
                log: Vec::new(),
            }
        }

        fn recover(&mut self) -> bool {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime")
                .block_on(recover_with(self, false))
        }
    }

    impl ConsoleRecovery for DeadLauncherConsole {
        fn read_journal(&mut self) -> Option<PrivacyJournal> {
            self.journal.clone()
        }
        fn layout_session(&mut self) -> Option<String> {
            self.layout_session.clone()
        }
        fn keep_desk_unusable(&mut self, _journal: &mut PrivacyJournal) {
            self.log.push("unusable");
        }
        async fn secure(
            &mut self,
            _session_id: &str,
            _journal: Option<&mut PrivacyJournal>,
        ) -> bool {
            self.log.push("lock");
            self.locks
        }
        async fn kept_private_by_design(&mut self, _session_id: &str) -> bool {
            false
        }
        async fn restore_layout(&mut self) {
            self.log.push("layout");
        }
        fn give_back(&mut self, _journal: &PrivacyJournal) -> bool {
            self.log.push("give_back");
            self.devices_back
        }
        fn remove_journal(&mut self) {
            self.log.push("journal_removed");
            self.journal = None;
        }
    }

    #[test]
    fn a_console_a_dead_launcher_left_is_locked_before_anything_is_given_back() {
        let mut console = DeadLauncherConsole::new(true);
        assert!(console.recover());
        assert_eq!(
            console.log,
            ["unusable", "lock", "layout", "give_back", "journal_removed"]
        );
    }

    #[test]
    fn a_console_that_will_not_lock_stays_unusable_and_journalled() {
        let mut console = DeadLauncherConsole::new(false);
        assert!(!console.recover());
        assert_eq!(console.log, ["unusable", "lock", "unusable"]);
        assert!(console.journal.is_some());
        // A device that stays disabled keeps the journal too.
        let mut console = DeadLauncherConsole::new(true);
        console.devices_back = false;
        assert!(!console.recover());
        assert!(console.journal.is_some());
    }

    #[test]
    fn a_layout_left_without_privacy_is_restored_only_once_locked() {
        let mut console = DeadLauncherConsole::new(false);
        console.journal = None;
        assert!(console.recover());
        assert_eq!(console.log, ["lock"]);
        let mut console = DeadLauncherConsole::new(true);
        console.journal = None;
        assert!(console.recover());
        assert_eq!(console.log, ["lock", "layout"]);
    }

    /// A listener that never accepts fills its backlog; the next connect
    /// fails at once instead of blocking the root Pier's thread.
    #[test]
    fn connecting_to_a_listener_that_never_accepts_fails_at_once() {
        use nix::sys::socket::{
            bind, listen, socket, AddressFamily, Backlog, SockFlag, SockType, UnixAddr,
        };
        let path = std::env::temp_dir().join(format!("arcen-x-squat-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .unwrap();
        bind(
            std::os::fd::AsRawFd::as_raw_fd(&listener),
            &UnixAddr::new(&path).unwrap(),
        )
        .unwrap();
        listen(&listener, Backlog::new(0).unwrap()).unwrap();
        let started = std::time::Instant::now();
        let mut held = Vec::new();
        let refused = loop {
            match connect_without_waiting(&path) {
                Ok(stream) => held.push(stream),
                Err(error) => break error,
            }
            assert!(held.len() < 64, "the backlog never filled");
        };
        assert_eq!(refused.kind(), std::io::ErrorKind::WouldBlock, "{refused}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let _ = std::fs::remove_file(&path);
    }

    /// #570: the sign-in that created Arcen's own login session owes the
    /// desk from the moment its display is known, so a Deck that asked for
    /// no console layout (`apply_layout` is never called) still has its
    /// hand-back set the desk back, rather than leaving it to the Pier's
    /// recovery; a resume hold keeps the Deck's heads until it ends.
    #[test]
    fn a_login_session_with_no_layout_still_sets_the_desk_back_on_hand_back() {
        use model::connect_layout::LayoutHandBack;
        let display = SessionDisplay {
            display: ":1".to_owned(),
            number: 1,
            xauthority: PathBuf::from("/run/arcen/sessions/530/Xauthority"),
            uid: Some(1520),
        };
        let mut privacy = ConsolePrivacy::for_attachment(false, false);
        assert_eq!(privacy.layout_hand_back(), LayoutHandBack::Nothing);
        privacy.restore_layout_as_created(&display, "530");
        assert_eq!(privacy.layout_hand_back(), LayoutHandBack::SetBackDesk);
        assert_eq!(
            privacy
                .desk_target
                .as_ref()
                .map(|(shown, session)| (shown.number, session.as_str())),
            Some((1, "530"))
        );
        privacy.hold_layout();
        assert_eq!(privacy.layout_hand_back(), LayoutHandBack::Hold);
        privacy.release_layout_hold();
        assert_eq!(privacy.layout_hand_back(), LayoutHandBack::SetBackDesk);
        // A console Arcen did not create owes no desk, held or not.
        let mut joined = ConsolePrivacy::for_attachment(false, false);
        joined.hold_layout();
        assert_eq!(joined.layout_hand_back(), LayoutHandBack::Nothing);
    }

    #[tokio::test]
    async fn the_desk_gets_its_sound_back_once_and_a_returning_deck_silences_it_again() {
        let mut privacy = ConsolePrivacy::default();
        privacy.restore_audio().await;
        assert!(
            privacy.retake_audio().await,
            "no audio link: nothing to take"
        );
        // A second release or hold would be answered `unexpected`.
        let (_agent, control) = super::super::agent::ConsoleAudioControl::stand_in("released held");
        privacy.hold_audio_with(Some(control));
        privacy.restore_audio().await;
        privacy.restore_audio().await;
        assert!(privacy.retake_audio().await);
        assert!(privacy.retake_audio().await);
    }

    /// Review of #477: an agent that has exited is taken to have given the
    /// sound back only when its end was orderly (a stop, or a successful
    /// exit); a crashed agent stays an error, as the desk may be silent.
    #[tokio::test]
    async fn only_an_orderly_agent_end_is_taken_to_give_the_sound_back() {
        assert_eq!(audio_release(true, false, false), AudioRelease::Confirmed);
        assert_eq!(
            audio_release(false, true, true),
            AudioRelease::EndedWithAgent
        );
        assert_eq!(audio_release(false, true, false), AudioRelease::Unconfirmed);
        assert_eq!(audio_release(false, false, true), AudioRelease::Unconfirmed);
        for orderly in [false, true] {
            let (mut agent, control) =
                super::super::agent::ConsoleAudioControl::stand_in("released");
            agent.kill().await.expect("stand-in ends");
            let mut privacy = ConsolePrivacy::default();
            privacy.hold_audio_with(Some(control));
            if orderly {
                privacy.expect_agent_end();
            }
            let expected = if orderly {
                AudioRelease::EndedWithAgent
            } else {
                AudioRelease::Unconfirmed
            };
            assert_eq!(privacy.restore_audio().await, Some(expected));
        }
    }

    #[tokio::test]
    async fn a_desk_that_cannot_be_silenced_again_refuses_the_returning_deck() {
        let (_agent, control) =
            super::super::agent::ConsoleAudioControl::stand_in("released refused");
        let mut privacy = ConsolePrivacy::default();
        privacy.hold_audio_with(Some(control));
        privacy.restore_audio().await;
        assert!(!privacy.retake_audio().await);
    }

    const TIM: u32 = 1001;

    #[test]
    fn the_starting_system_service_is_read_from_the_cgroup() {
        assert_eq!(
            system_service_unit("0::/system.slice/labrdp.service\n").as_deref(),
            Some("labrdp.service")
        );
        assert_eq!(
            system_service_unit("0::/system.slice/labrdp.service/session\n").as_deref(),
            Some("labrdp.service")
        );
        assert_eq!(
            system_service_unit("12:cpu:/\n1:name=systemd:/system.slice/vendor-agent@1.service\n")
                .as_deref(),
            Some("vendor-agent@1.service")
        );
        for none in [
            "0::/user.slice/user-1001.slice/session-7.scope\n",
            "0::/user.slice/user-1001.slice/user@1001.service/app.slice/x.service\n",
            "0::/\n",
            "",
        ] {
            assert_eq!(system_service_unit(none), None, "{none}");
        }
    }

    fn fact(text: &str) -> ConsoleSessionFact {
        ConsoleSessionFact::from_properties(text).expect("fact")
    }

    fn held(active: bool) -> ConsoleSessionFact {
        fact(&format!(
            "Id=7\nUser={TIM}\nSeat=seat0\nVTNr=7\nTTY=tty7\nClass=user\nType=x11\nState={}\nActive={}\nService=gdm-password\n",
            if active { "active" } else { "online" },
            if active { "yes" } else { "no" }
        ))
    }

    fn greeter() -> ConsoleSessionFact {
        fact("Id=c3\nUser=42\nSeat=seat0\nVTNr=1\nClass=greeter\nType=x11\nState=active\nActive=yes\nService=gdm-launch-environment\n")
    }

    #[test]
    fn a_best_effort_desk_reports_what_it_could_not_keep_private_and_a_required_one_refuses() {
        use arcen_session::console_session::desk_privacy::{DeskPrivacyRefusal, DeskPrivacyStatus};
        let screens = DeskPrivacyRefusal::DisplaysNotDark;
        let input = DeskPrivacyRefusal::InputBlockUnavailable;
        let mut best = ConsolePrivacy::for_attachment(false, false);
        assert_eq!(best.desk_status(), Some(DeskPrivacyStatus::Blanked));
        assert_eq!(best.fell_short(screens), Ok(()));
        assert_eq!(best.desk_status(), Some(DeskPrivacyStatus::ScreensVisible));
        assert_eq!(best.fell_short(input), Ok(()));
        assert_eq!(best.desk_status(), Some(DeskPrivacyStatus::NotPrivate));
        let mut required = ConsolePrivacy::for_attachment(false, true);
        assert_eq!(
            required.fell_short(screens),
            Err(ConsoleRefusal::PrivacyUnavailable)
        );
        // A desk left live has nothing to fall short of.
        let mut live = ConsolePrivacy::for_attachment(true, false);
        assert_eq!(live.fell_short(input), Ok(()));
        // Recovery and the guards give no plan: they fail closed.
        assert_eq!(
            ConsolePrivacy::default().fell_short(input),
            Err(ConsoleRefusal::PrivacyUnavailable)
        );
        // A part that holds again (enforce's next pass) is private again.
        let mut recovering = ConsolePrivacy::for_attachment(false, false);
        assert_eq!(recovering.fell_short(input), Ok(()));
        assert_eq!(
            recovering.watched(
                arcen_session::console_session::desk_privacy::DeskPart::Input,
                Ok(())
            ),
            Ok(())
        );
        assert_eq!(recovering.desk_status(), Some(DeskPrivacyStatus::Blanked));
        // A returning Deck's own choice replaces the last one's.
        let mut returning = ConsolePrivacy::for_attachment(false, false);
        assert_eq!(returning.fell_short(screens), Ok(()));
        returning.replan(true, false);
        assert_eq!(returning.desk_status(), Some(DeskPrivacyStatus::Visible));
        returning.replan(false, false);
        assert_eq!(returning.desk_status(), Some(DeskPrivacyStatus::Blanked));
        returning.replan(false, true);
        assert_eq!(returning.desk_status(), Some(DeskPrivacyStatus::Required));
    }

    #[test]
    fn a_required_desk_that_stops_being_private_mid_session_ends_the_attachment() {
        use arcen_session::console_session::desk_privacy::{
            DeskPart, DeskPrivacyRefusal, DeskPrivacyStatus,
        };
        let screens = DeskPrivacyRefusal::DisplaysNotDark;
        let input = DeskPrivacyRefusal::InputBlockUnavailable;
        // What `enforce` does with one pass's verdicts.
        let pass = |privacy: &mut ConsolePrivacy, part, verdict| {
            let verdict = privacy.watched(part, verdict);
            privacy.keep_lost(verdict);
        };
        let mut required = ConsolePrivacy::for_attachment(false, true);
        pass(&mut required, DeskPart::Screens, Ok(()));
        assert_eq!(required.required_lost(), None);
        pass(&mut required, DeskPart::Input, Err(input));
        assert_eq!(required.required_lost(), Some(input));
        // The first loss is the reason; a later one does not replace it.
        pass(&mut required, DeskPart::Screens, Err(screens));
        assert_eq!(required.required_lost(), Some(input));
        // A returning Deck's attachment starts afresh.
        required.replan(false, true);
        assert_eq!(required.required_lost(), None);
        // Best effort keeps the session and reports the part instead.
        let mut best = ConsolePrivacy::for_attachment(false, false);
        pass(&mut best, DeskPart::Screens, Err(screens));
        assert_eq!(best.required_lost(), None);
        assert_eq!(best.desk_status(), Some(DeskPrivacyStatus::ScreensVisible));
        // Recovery and the guards have no attachment to end.
        let mut unplanned = ConsolePrivacy::default();
        pass(&mut unplanned, DeskPart::Input, Err(input));
        assert_eq!(unplanned.required_lost(), None);
    }

    #[test]
    fn the_pre_exposure_gate_takes_only_what_the_desk_proved() {
        use arcen_session::console_session::desk_privacy::{DeskPart, DeskPrivacyStatus};
        // Required: nothing proved refuses; an absent display and a failed
        // grab prove nothing.
        let mut required = ConsolePrivacy::for_attachment(false, true);
        assert_eq!(
            required.admit_before_exposure(required.pre_exposure(false)),
            Err(ConsoleRefusal::PrivacyUnavailable)
        );
        required.input_proved = true;
        assert_eq!(
            required.admit_before_exposure(required.pre_exposure(false)),
            Err(ConsoleRefusal::PrivacyUnavailable),
            "grabbed input alone is no proof of isolated screens"
        );
        // A locked session shows only its lock screen: that is proof for a
        // bring-forward, never for an unlock.
        assert_eq!(
            required.admit_before_exposure(required.pre_exposure(true)),
            Ok(())
        );
        required.input_proved = false;
        assert_eq!(
            required.admit_before_exposure(required.pre_exposure(true)),
            Err(ConsoleRefusal::PrivacyUnavailable),
            "a lock is no proof the desk's input is blocked"
        );
        required.input_proved = true;
        required.screens_dark = true;
        assert_eq!(
            required.admit_before_exposure(required.pre_exposure(false)),
            Ok(())
        );
        // Best effort goes on, keeps the gap and says so; a later proof that
        // the screens are dark never erases that this attachment was
        // exposed before it.
        let mut best = ConsolePrivacy::for_attachment(false, false);
        best.input_proved = true;
        assert_eq!(best.admit_before_exposure(best.pre_exposure(false)), Ok(()));
        assert_eq!(best.desk_status(), Some(DeskPrivacyStatus::ScreensVisible));
        best.screens_dark = true;
        let _ = best.watched(DeskPart::Screens, Ok(()));
        assert_eq!(best.desk_status(), Some(DeskPrivacyStatus::ScreensVisible));
        // The next attachment is judged afresh.
        best.replan(false, false);
        assert_eq!(best.desk_status(), Some(DeskPrivacyStatus::Blanked));
        best.admit_before_exposure(best.pre_exposure(false))
            .unwrap();
        assert_eq!(best.desk_status(), Some(DeskPrivacyStatus::NotPrivate));
        best.watched(DeskPart::Input, Ok(())).unwrap();
        assert_eq!(best.desk_status(), Some(DeskPrivacyStatus::ScreensVisible));
        // A desk that is live has nothing to prove.
        let mut live = ConsolePrivacy::for_attachment(true, false);
        assert_eq!(live.admit_before_exposure(live.pre_exposure(false)), Ok(()));
        assert_eq!(live.desk_status(), Some(DeskPrivacyStatus::Visible));
        // No plan (recovery, the guards) fails closed.
        let mut unplanned = ConsolePrivacy::default();
        assert_eq!(
            unplanned.admit_before_exposure(unplanned.pre_exposure(false)),
            Err(ConsoleRefusal::PrivacyUnavailable)
        );
    }

    #[derive(Default)]
    struct FakeDesk {
        sessions: Vec<ConsoleSessionFact>,
        /// logind did not answer (`sessions` is then ignored).
        unreadable: Option<SessionsUnreadable>,
        input_fails: bool,
        activate_fails: bool,
        arm_fails: bool,
        /// The shared gate refuses (a required desk that is not proved).
        gate_fails: bool,
        /// What each gate call was told (`locked_until_isolated`).
        gates: Vec<bool>,
        calls: Vec<&'static str>,
    }

    impl ConsoleDesk for FakeDesk {
        async fn sessions(&mut self) -> SessionRead {
            self.calls.push("sessions");
            self.unreadable
                .map_or_else(|| Ok(self.sessions.clone()), Err)
        }
        fn disable_input(&mut self) -> Result<(), ConsoleRefusal> {
            self.calls.push("disable_input");
            if self.input_fails {
                Err(ConsoleRefusal::PrivacyUnavailable)
            } else {
                Ok(())
            }
        }
        async fn activate(&mut self, _: &str) -> bool {
            self.calls.push("activate");
            !self.activate_fails
        }
        fn blank(&mut self) -> Result<(), ConsoleRefusal> {
            self.calls.push("blank");
            Ok(())
        }
        fn arm(&mut self) -> Result<(), ConsoleRefusal> {
            self.calls.push("arm");
            if self.arm_fails {
                Err(ConsoleRefusal::PrivacyUnavailable)
            } else {
                Ok(())
            }
        }
        async fn unlock(&mut self, _: &str) {
            self.calls.push("unlock");
        }
        async fn hand_back(&mut self, _: &str) -> bool {
            self.calls.push("hand_back");
            true
        }
        fn admit_before_exposure(&mut self, locked: bool) -> Result<(), ConsoleRefusal> {
            self.calls.push("admit");
            self.gates.push(locked);
            if self.gate_fails {
                Err(ConsoleRefusal::PrivacyUnavailable)
            } else {
                Ok(())
            }
        }
    }

    fn run(desk: &mut FakeDesk) -> Result<(), ConsoleRefusal> {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(reattach(desk, "7", TIM, model::ConsoleHost::default()))
    }

    #[test]
    fn a_session_behind_the_login_screen_comes_forward_only_with_the_desk_disabled() {
        let mut desk = FakeDesk {
            sessions: vec![greeter(), held(false)],
            ..FakeDesk::default()
        };
        assert_eq!(run(&mut desk), Ok(()));
        assert_eq!(
            desk.calls,
            [
                "sessions",
                "disable_input",
                "blank",
                "admit",
                "activate",
                "arm",
                "admit",
                "unlock"
            ],
            "gated before it is shown, blanked behind the login screen, proved blank once in front, gated again before it opens"
        );
    }

    #[test]
    fn a_session_already_in_front_is_made_private_then_unlocked() {
        let mut desk = FakeDesk {
            sessions: vec![held(true)],
            ..FakeDesk::default()
        };
        assert_eq!(run(&mut desk), Ok(()));
        assert_eq!(desk.calls, ["sessions", "arm", "admit", "unlock"]);
        assert_eq!(desk.gates, [false], "an unlock is never excused by a lock");
    }

    #[test]
    fn a_failure_after_bringing_the_session_forward_hands_it_back_locked() {
        let mut desk = FakeDesk {
            sessions: vec![greeter(), held(false)],
            arm_fails: true,
            ..FakeDesk::default()
        };
        assert!(run(&mut desk).is_err());
        assert_eq!(
            desk.calls,
            [
                "sessions",
                "disable_input",
                "blank",
                "admit",
                "activate",
                "arm",
                "hand_back"
            ],
            "never unlocked, and handed back (locked) before the desk gets anything back"
        );
        let mut desk = FakeDesk {
            sessions: vec![greeter(), held(false)],
            activate_fails: true,
            ..FakeDesk::default()
        };
        assert_eq!(run(&mut desk), Err(ConsoleRefusal::SessionUnreachable));
        assert_eq!(
            desk.calls,
            [
                "sessions",
                "disable_input",
                "blank",
                "admit",
                "activate",
                "hand_back"
            ]
        );
    }

    #[test]
    fn a_desk_not_proved_private_refuses_before_the_session_is_shown_or_opened() {
        // Required and unproved: nothing is brought forward or unlocked.
        let mut desk = FakeDesk {
            sessions: vec![greeter(), held(false)],
            gate_fails: true,
            ..FakeDesk::default()
        };
        assert_eq!(run(&mut desk), Err(ConsoleRefusal::PrivacyUnavailable));
        assert_eq!(
            desk.calls,
            ["sessions", "disable_input", "blank", "admit", "hand_back"]
        );
        // Already in front: the gate before the unlock refuses, and the
        // console is handed back locked.
        let mut desk = FakeDesk {
            sessions: vec![held(true)],
            gate_fails: true,
            ..FakeDesk::default()
        };
        assert_eq!(run(&mut desk), Err(ConsoleRefusal::PrivacyUnavailable));
        assert_eq!(desk.calls, ["sessions", "arm", "admit", "hand_back"]);
        assert!(!desk.calls.contains(&"unlock"));
    }

    #[test]
    fn a_locked_session_brought_forward_is_gated_as_locked_until_isolated() {
        let mut locked = held(false);
        locked.locked = true;
        let mut desk = FakeDesk {
            sessions: vec![greeter(), locked],
            ..FakeDesk::default()
        };
        assert_eq!(run(&mut desk), Ok(()));
        assert_eq!(desk.gates, [true, false]);
        let mut desk = FakeDesk {
            sessions: vec![greeter(), held(false)],
            ..FakeDesk::default()
        };
        assert_eq!(run(&mut desk), Ok(()));
        assert_eq!(desk.gates, [false, false]);
    }

    #[test]
    fn without_the_desk_input_disabled_nothing_is_brought_forward() {
        let mut desk = FakeDesk {
            sessions: vec![greeter(), held(false)],
            input_fails: true,
            ..FakeDesk::default()
        };
        assert!(run(&mut desk).is_err());
        assert!(!desk.calls.contains(&"activate"));
        assert!(!desk.calls.contains(&"unlock"));
    }

    #[test]
    fn a_console_that_changed_while_the_deck_was_away_is_not_touched() {
        // Another account is at the desk now.
        let other = fact("Id=9\nUser=2002\nSeat=seat0\nVTNr=2\nClass=user\nType=x11\nState=active\nActive=yes\nService=gdm-password\n");
        let mut desk = FakeDesk {
            sessions: vec![other, held(false)],
            ..FakeDesk::default()
        };
        assert_eq!(run(&mut desk), Err(ConsoleRefusal::OtherUser));
        assert_eq!(desk.calls, ["sessions"]);
        // The held session is gone; the account signed in again elsewhere.
        let mut fresh = held(true);
        fresh.id = "8".into();
        let mut desk = FakeDesk {
            sessions: vec![fresh],
            ..FakeDesk::default()
        };
        assert_eq!(run(&mut desk), Err(ConsoleRefusal::SessionChanged));
        assert_eq!(desk.calls, ["sessions"]);
    }

    #[test]
    fn a_console_logind_cannot_describe_is_not_touched_for_a_returning_deck() {
        let mut desk = FakeDesk {
            sessions: vec![greeter(), held(false)],
            unreadable: Some(SessionsUnreadable::ListFailed),
            ..FakeDesk::default()
        };
        assert_eq!(run(&mut desk), Err(ConsoleRefusal::SessionsUnreadable));
        assert_eq!(desk.calls, ["sessions"]);
    }

    #[test]
    fn every_property_a_console_decision_reads_is_requested_from_logind() {
        // `from_properties` only sees what `loginctl show-session -p` prints:
        // without `TTY`, Arcen's own dedicated desktops would look like
        // another product's console session.
        let requested: Vec<&str> = SESSION_PROPERTIES.split(',').collect();
        for property in [
            "TTY",
            "Service",
            "Seat",
            "Class",
            "Type",
            "Active",
            "LockedHint",
            "Leader",
        ] {
            assert!(requested.contains(&property), "{property} is not requested");
        }
    }

    /// The field workstation's `HP WMI hotkeys` (`event3`), as udev and
    /// sysfs show it: the hp-wmi driver registers it without a parent, on
    /// `BUS_HOST`, with a few keys and switches.
    const HP_WMI_HOTKEYS_UDEV: &str = "I:15847733\nE:ID_INPUT=1\nE:ID_INPUT_KEY=1\n\
        E:ID_INPUT_SWITCH=1\nE:NVME_HOST_IFACE=none\nE:LIBINPUT_DEVICE_GROUP=19/0/0:wmi\n\
        G:power-switch\nQ:power-switch\nV:1\n";

    /// A remote product's client keyboard made through uinput while its
    /// client is connected (no parent, libevdev's default bus 0 and vendor 0).
    const PRODUCT_KEYBOARD_UDEV: &str = "I:4011223344\nE:ID_INPUT=1\nE:ID_INPUT_KEY=1\n\
        E:ID_INPUT_KEYBOARD=1\nE:XKBMODEL=pc105\nE:XKBLAYOUT=no\nG:seat\nG:uaccess\n\
        Q:seat\nQ:uaccess\nV:1\n";

    #[test]
    fn a_firmware_hotkey_device_reads_as_a_platform_device_with_a_few_keys() {
        let fact = device_fact_from(
            Path::new("/sys/devices/virtual/input/input6"),
            HP_WMI_HOTKEYS_UDEV,
            "0019\n",
        );
        assert!(fact.virtual_device && fact.console_seat && fact.drives_desktop);
        assert!(!fact.keyboard_or_pointer);
        assert_eq!(fact.bus, model::BUS_HOST);
        assert!(!model::remote_client_input_candidate(fact, false));
        assert!(!model::another_products_client_input(
            fact,
            false,
            model::UserSpaceInputCreators::Unknown
        ));
    }

    #[test]
    fn a_uinput_keyboard_and_pointer_of_another_product_are_candidates() {
        let keyboard = device_fact_from(
            Path::new("/sys/devices/virtual/input/input213"),
            PRODUCT_KEYBOARD_UDEV,
            "0000\n",
        );
        assert!(keyboard.keyboard_or_pointer && keyboard.virtual_device);
        assert_eq!(keyboard.bus, 0);
        assert!(model::remote_client_input_candidate(keyboard, false));
        // Arcen's own (its vendor) never is.
        assert!(!model::remote_client_input_candidate(keyboard, true));
        let mouse = device_fact_from(
            Path::new("/sys/devices/virtual/input/input214"),
            "E:ID_INPUT=1\nE:ID_INPUT_MOUSE=1\nE:ID_INPUT_TOUCHSCREEN=1\n",
            "0006",
        );
        assert!(model::remote_client_input_candidate(mouse, false));
        // An unreadable bus never excuses a device.
        let unread = device_fact_from(
            Path::new("/sys/devices/virtual/input/input215"),
            PRODUCT_KEYBOARD_UDEV,
            "",
        );
        assert!(model::remote_client_input_candidate(unread, false));
    }

    #[test]
    fn a_bridged_tablet_and_the_desks_own_keyboard_are_not_candidates() {
        let bridged = device_fact_from(
            Path::new("/sys/devices/virtual/misc/uhid/0003:056A:0317.0009/input/input30"),
            "E:ID_INPUT=1\nE:ID_INPUT_TABLET=1\nE:ID_INPUT.tags=arcen_bridge,arcen_bridge_1\n\
             E:LIBINPUT_IGNORE_DEVICE=1\n",
            "0003",
        );
        assert!(bridged.bridged);
        assert!(!model::remote_client_input_candidate(bridged, false));
        let desk = device_fact_from(
            Path::new("/sys/devices/platform/i8042/serio0/input/input1"),
            "E:ID_INPUT=1\nE:ID_INPUT_KEY=1\nE:ID_INPUT_KEYBOARD=1\n",
            "0011",
        );
        assert!(!desk.virtual_device);
        assert!(!model::remote_client_input_candidate(desk, false));
        assert!(model::disables_while_attached(desk));
    }

    #[test]
    fn a_bluetooth_keyboard_at_the_desk_is_not_a_candidate() {
        // BlueZ makes a Bluetooth LE keyboard through uhid (bluetoothd holds
        // /dev/uhid), so it has no parent device either.
        let keyboard = device_fact_from(
            Path::new("/sys/devices/virtual/misc/uhid/0005:046D:B35B.0004/input/input21"),
            "E:ID_INPUT=1\nE:ID_INPUT_KEY=1\nE:ID_INPUT_KEYBOARD=1\nE:ID_BUS=bluetooth\n",
            "0005\n",
        );
        assert!(keyboard.virtual_device && keyboard.keyboard_or_pointer);
        assert_eq!(keyboard.bus, model::BUS_BLUETOOTH);
        assert!(!model::remote_client_input_candidate(keyboard, false));
    }

    /// Root's service running root's packaged file.
    const ROOT_SERVICE: model::LocalDriverFacts = model::LocalDriverFacts {
        runs_as_root: true,
        executable: Some(model::ExecutableOwner {
            uid: 0,
            gid: 0,
            mode: 0o100_755,
        }),
    };

    /// A process holding both interfaces; one named like a driver at the
    /// desk is root's service running root's file.
    fn creator(pid: u32, exe: Option<&str>) -> InputCreator {
        InputCreator {
            pid,
            comm: format!("p{pid}"),
            exe: exe.map(str::to_owned),
            holds: model::HeldInterfaces {
                uinput: true,
                uhid: true,
            },
            uid: Some(0),
            driver: exe
                .filter(|exe| model::local_input_driver_name(exe))
                .map(|_| ROOT_SERVICE),
        }
    }

    #[test]
    fn a_descriptor_opened_with_o_path_is_not_an_input_creator() {
        // O_PATH | O_CLOEXEC on /dev/uinput: names the node, writes nothing.
        assert!(fdinfo_path_only(
            "pos:\t0\nflags:\t012000000\nmnt_id:\t24\nino:\t1066\n"
        ));
        // O_RDWR | O_CLOEXEC (the field server's /dev/uhid), O_WRONLY | O_NONBLOCK.
        assert!(!fdinfo_path_only(
            "pos:\t0\nflags:\t02000002\nmnt_id:\t24\nino:\t1066\n"
        ));
        assert!(!fdinfo_path_only("pos:\t0\nflags:\t04001\n"));
        // No flags line, or one that is not octal, proves nothing.
        assert!(!fdinfo_path_only("pos:\t0\n"));
        assert!(!fdinfo_path_only("flags:\tsomething\n"));
    }

    #[test]
    fn a_leaving_products_holders_are_named_by_file_name_and_user_id_only() {
        const OURS: &str = "/opt/arcen/bin/arcen-pier";
        let holders = [
            creator(10, Some(OURS)),
            InputCreator {
                holds: model::HeldInterfaces {
                    uinput: false,
                    uhid: true,
                },
                uid: Some(1001),
                ..creator(20, Some("/usr/lib/remote-product/server"))
            },
            InputCreator {
                holds: model::HeldInterfaces {
                    uinput: true,
                    uhid: false,
                },
                uid: None,
                ..creator(30, Some("/home/artist/bin/typer (deleted)"))
            },
            InputCreator {
                uid: Some(1000),
                ..creator(40, None)
            },
        ];
        assert_eq!(
            outside_holder_accounts(&holders, Some(OURS)),
            "server (uid 1001; uhid), typer (uid unreadable; uinput), \
             unreadable (uid 1000; uinput, uhid)"
        );
        assert_eq!(
            real_user_id("Name:\tx\nUid:\t1000\t0\t0\t0\nGid:\t0\n"),
            Some(1000)
        );
        assert_eq!(real_user_id("Name:\tx\n"), None);
    }

    #[test]
    fn only_arcen_holding_uinput_rules_out_another_products_devices() {
        use model::UserSpaceInputCreators::{ArcenOnly, Other, Unknown};
        const OURS: &str = "/opt/arcen/bin/arcen-pier";
        assert_eq!(creators_from(Some(&[]), Some(OURS), None), ArcenOnly);
        let arcen = [
            creator(10, Some(OURS)),
            // A helper of a session that outlived an update of the file.
            creator(11, Some("/opt/arcen/bin/arcen-pier (deleted)")),
        ];
        assert_eq!(creators_from(Some(&arcen), Some(OURS), None), ArcenOnly);
        assert_eq!(
            creators_from(
                Some(&arcen),
                Some("/opt/arcen/bin/arcen-pier (deleted)"),
                None
            ),
            ArcenOnly
        );
        let mut both = arcen.to_vec();
        both.push(creator(20, Some("/usr/lib/remote-product/server")));
        assert_eq!(creators_from(Some(&both), Some(OURS), None), Other);
        assert_eq!(
            outside_creators(Some(&both), Some(OURS), None),
            "created through uinput/uhid by p20[20]"
        );
        // An unreadable executable is not Arcen's, nor is anyone when this
        // Pier's own could not be read.
        assert_eq!(
            creators_from(Some(&[creator(21, None)]), Some(OURS), None),
            Other
        );
        assert_eq!(creators_from(Some(&arcen), None, None), Other);
        assert_eq!(creators_from(None, Some(OURS), None), Unknown);
    }

    #[test]
    fn the_desks_own_drivers_are_not_another_products_creators() {
        use model::UserSpaceInputCreators::{ArcenOnly, Other};
        use model::UserSpaceInputInterface::{Uhid, Uinput};
        const OURS: &str = "/opt/arcen/bin/arcen-pier";
        // A grading panel's service, the Bluetooth daemon, a mouse daemon
        // and a key remapper, each root's service: none is another
        // product's client.
        let mut desk = vec![creator(10, Some(OURS))];
        for (pid, driver) in [
            (30, "/opt/Tangent/bin/TangentHub"),
            (31, "/usr/libexec/bluetooth/bluetoothd"),
            (32, "/usr/bin/logid"),
            (33, "/usr/bin/xremap"),
        ] {
            desk.push(creator(pid, Some(driver)));
        }
        for interface in [None, Some(Uinput), Some(Uhid)] {
            assert_eq!(creators_from(Some(&desk), Some(OURS), interface), ArcenOnly);
        }
        // Another product's server beside them still counts.
        let mut product = desk.clone();
        product.push(creator(40, Some("/usr/lib/remote-product/server")));
        assert_eq!(creators_from(Some(&product), Some(OURS), None), Other);
        assert_eq!(
            outside_creators(Some(&product), Some(OURS), Some(Uinput)),
            "created through uinput by p40[40]"
        );
        // An input-automation daemon anything can type through is never
        // the desk's.
        let mut automation = desk.clone();
        automation.push(creator(41, Some("/usr/bin/ydotoold")));
        assert_eq!(creators_from(Some(&automation), Some(OURS), None), Other);
        // Another product's program renamed to a driver's name by the
        // session's user (their file, run by them) still counts, and the
        // log says why.
        let mut renamed = desk.clone();
        let mut lookalike = creator(42, Some("/home/artist/.local/bin/TangentHub"));
        lookalike.driver = Some(model::LocalDriverFacts {
            runs_as_root: false,
            executable: Some(model::ExecutableOwner {
                uid: 1000,
                gid: 1000,
                mode: 0o100_755,
            }),
        });
        renamed.push(lookalike);
        assert_eq!(creators_from(Some(&renamed), Some(OURS), None), Other);
        assert_eq!(
            outside_creators(Some(&renamed), Some(OURS), None),
            "created through uinput/uhid by p42[42] (named like a driver at the desk, \
             but not run by root from root's file)"
        );
    }

    #[test]
    fn a_holder_of_the_other_interface_did_not_make_the_device() {
        use model::UserSpaceInputCreators::{ArcenOnly, Other};
        use model::UserSpaceInputInterface::{Uhid, Uinput};
        const OURS: &str = "/opt/arcen/bin/arcen-pier";
        let holding = |pid, exe, uinput, uhid| InputCreator {
            holds: model::HeldInterfaces { uinput, uhid },
            ..creator(pid, Some(exe))
        };
        // A process outside Arcen holding only uhid cannot have made a
        // uinput keyboard, such as a grading panel's.
        let holders = [
            holding(10, OURS, true, true),
            holding(20, "/usr/bin/hid-replay", false, true),
        ];
        assert_eq!(
            creators_from(Some(&holders), Some(OURS), Some(Uinput)),
            ArcenOnly
        );
        assert_eq!(creators_from(Some(&holders), Some(OURS), Some(Uhid)), Other);
        // A parentless device elsewhere may be either's.
        assert_eq!(creators_from(Some(&holders), Some(OURS), None), Other);
        // The other way round: a uinput holder never made a uhid device.
        let holders = [holding(21, "/usr/lib/remote-product/server", true, false)];
        assert_eq!(
            creators_from(Some(&holders), Some(OURS), Some(Uhid)),
            ArcenOnly
        );
        assert_eq!(
            creators_from(Some(&holders), Some(OURS), Some(Uinput)),
            Other
        );
    }

    #[test]
    fn root_is_read_from_every_user_id() {
        let status =
            |uid: &str| format!("Name:\tTangentHub\nUmask:\t0022\nUid:\t{uid}\nGid:\t0\t0\t0\t0\n");
        assert!(root_user_ids(&status("0\t0\t0\t0")));
        // A set-user-ID program a user started keeps their real ID.
        assert!(!root_user_ids(&status("1000\t0\t0\t0")));
        assert!(!root_user_ids(&status("0\t0\t0\t1000")));
        assert!(!root_user_ids(&status("0")));
        assert!(!root_user_ids("Name:\tx\n"));
    }

    #[test]
    fn device_numbers_decode_like_glibc() {
        // makedev(10, 223) and makedev(10, 239): uinput and uhid.
        assert_eq!(device_major_minor(0x0adf), (10, 223));
        assert_eq!(device_major_minor(0x0aef), (10, 239));
        // A large major and minor use the high bits (glibc's makedev).
        let (major, minor) = (0x0001_2345_u64, 0x0006_789a_u64);
        let rdev = ((major & 0x0fff) << 8)
            | ((major & !0x0fff) << 32)
            | (minor & 0xff)
            | ((minor & !0xff) << 12);
        assert_eq!(device_major_minor(rdev), (0x0001_2345, 0x0006_789a));
        // The host's own node, where there is one.
        if let Ok(node) = std::fs::metadata("/dev/uinput") {
            assert_eq!(device_major_minor(node.rdev()), (10, 223));
        }
    }

    #[test]
    fn uinput_and_uhid_holders_are_read_from_proc() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!(
            "arcen-console-input-creators-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let process = |pid: u32, exe: &str, fds: &[&str]| {
            let base = root.join(pid.to_string());
            std::fs::create_dir_all(base.join("fd")).unwrap();
            symlink(exe, base.join("exe")).unwrap();
            std::fs::write(base.join("comm"), format!("p{pid}\n")).unwrap();
            for (fd, target) in fds.iter().enumerate() {
                symlink(target, base.join("fd").join(fd.to_string())).unwrap();
            }
        };
        process(
            100,
            "/usr/lib/remote-product/server",
            &["/dev/null", "/dev/uinput"],
        );
        process(
            200,
            "/opt/arcen/bin/arcen-pier",
            &["/dev/uinput", "/dev/uhid"],
        );
        process(300, "/usr/bin/bash", &["/dev/null", "socket:[1]"]);
        // Through a chroot, and a node named uinput that is something else.
        process(400, "/usr/lib/remote-product/hid", &["/srv/jail/dev/uhid"]);
        process(500, "/usr/bin/impostor", &["/home/u/uinput"]);
        // The desk's Bluetooth daemon, holding uhid for a Bluetooth keyboard.
        process(700, "/usr/libexec/bluetooth/bluetoothd", &["/dev/uhid"]);
        // A process that ended between listing and reading.
        std::fs::create_dir_all(root.join("600")).unwrap();
        // The fixture's descriptors stand in for device nodes: their device
        // numbers come from the link text.
        let rdev = |fd: &Path| -> std::io::Result<u64> {
            let target = std::fs::read_link(fd)?;
            Ok(match target.to_str() {
                Some("/dev/uinput") => 0x0adf,
                Some("/dev/uhid" | "/srv/jail/dev/uhid") => 0x0aef,
                _ => 0x0103,
            })
        };

        // Facts are read only for a process named like a driver at the desk.
        let driver = |base: &Path| -> model::LocalDriverFacts {
            assert!(base.ends_with("700"), "{base:?}");
            ROOT_SERVICE
        };

        let holders = user_space_input_holders(&root, &rdev, &driver).unwrap();
        assert_eq!(
            holders.iter().map(|holder| holder.pid).collect::<Vec<_>>(),
            [100, 200, 400, 700]
        );
        assert_eq!(
            holders[0].exe.as_deref(),
            Some("/usr/lib/remote-product/server")
        );
        let held = |uinput, uhid| model::HeldInterfaces { uinput, uhid };
        assert_eq!(
            holders
                .iter()
                .map(|holder| holder.holds)
                .collect::<Vec<_>>(),
            [
                held(true, false),
                held(true, true),
                held(false, true),
                held(false, true)
            ]
        );
        assert_eq!(holders[3].driver, Some(ROOT_SERVICE));
        assert!(holders[..3].iter().all(|holder| holder.driver.is_none()));
        const OURS: Option<&str> = Some("/opt/arcen/bin/arcen-pier");
        assert_eq!(
            creators_from(Some(&holders), OURS, None),
            model::UserSpaceInputCreators::Other
        );
        assert_eq!(
            creators_from(Some(&holders[1..2]), OURS, None),
            model::UserSpaceInputCreators::ArcenOnly
        );
        // Arcen and the Bluetooth daemon only: a uhid device is not another
        // product's.
        assert_eq!(
            creators_from(
                Some(&[holders[1].clone(), holders[3].clone()]),
                OURS,
                Some(model::UserSpaceInputInterface::Uhid)
            ),
            model::UserSpaceInputCreators::ArcenOnly
        );
        // A descriptor that cannot be read makes the answer unknown.
        let unreadable = |_: &Path| -> std::io::Result<u64> {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        };
        assert!(user_space_input_holders(&root, &unreadable, &driver).is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A stand-in `loginctl` in a directory of its own: `list` (or
    /// `list.N` for the N-th list, from 0) is what `list-sessions` prints,
    /// `show.<id>` what `show-session <id>` prints (no file: it fails as
    /// logind does for a session it does not know), `list.fail` makes the
    /// list fail and `list.hang` makes it hang.
    struct FakeLoginctl {
        dir: PathBuf,
    }

    impl FakeLoginctl {
        const SCRIPT: &'static str = r#"#!/bin/sh
dir=$(dirname "$0")
case "$1" in
  list-sessions)
    n=$(cat "$dir/lists" 2>/dev/null || echo 0)
    echo $((n + 1)) > "$dir/lists"
    [ -f "$dir/list.fail" ] && { echo "Failed to connect to bus" >&2; exit 1; }
    [ -f "$dir/list.hang" ] && exec sleep 30
    if [ -f "$dir/list.$n" ]; then cat "$dir/list.$n"; else cat "$dir/list"; fi ;;
  show-session)
    echo "$*" >> "$dir/calls"
    [ -f "$dir/show.hang" ] && exec sleep 30
    [ -f "$dir/show.$2" ] || { echo "Failed to get session: No session '$2' known." >&2; exit 1; }
    cat "$dir/show.$2" ;;
  kill-session|terminate-session)
    echo "$*" >> "$dir/signals"
    [ -f "$dir/kill.fail" ] && { echo "No session '$3' known." >&2; exit 1; }
    exit 0 ;;
  *) exit 2 ;;
esac
"#;

        /// The script is run through `/bin/sh`, never executed itself: a
        /// file just written can be busy (`ETXTBSY`) while another test
        /// thread forks.
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("arcen-fake-loginctl-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("sessions")).unwrap();
            let script = dir.join("loginctl");
            std::fs::write(&script, Self::SCRIPT).unwrap();
            Self { dir }
        }

        fn file(self, name: &str, contents: impl AsRef<[u8]>) -> Self {
            std::fs::write(self.dir.join(name), contents).unwrap();
            self
        }

        fn show(self, id: &str, properties: &str) -> Self {
            self.file(&format!("show.{id}"), properties)
        }

        /// Writes (`Some`) or removes (`None`) one of the stand-in's files
        /// between two looks.
        fn set(&self, name: &str, contents: Option<&str>) {
            let path = self.dir.join(name);
            match contents {
                Some(contents) => std::fs::write(path, contents).unwrap(),
                None => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }

        /// One look of a launcher's watch at session `id`; logind's state
        /// files are `sessions/<id>`.
        async fn watch(
            &self,
            watch: &mut model::session_watch::SessionWatch,
            id: &str,
        ) -> model::session_watch::WatchStep {
            let loginctl = self.dir.join("loginctl");
            let sessions = self.dir.join("sessions");
            let logind = Logind {
                loginctl: &["/bin/sh", loginctl.to_str().unwrap()],
                sessions_dir: sessions.to_str().unwrap(),
                timeout: Duration::from_millis(1500),
            };
            watch_joined_from(&logind, watch, id).await
        }

        async fn read(&self) -> SessionRead {
            let loginctl = self.dir.join("loginctl");
            read_sessions_from(
                &["/bin/sh", loginctl.to_str().unwrap()],
                Duration::from_millis(1500),
            )
            .await
        }

        /// The console decision for `uid` on a host without a display
        /// manager, where "nobody holds the console" starts a login session.
        async fn decide(&self, uid: u32) -> model::ConsoleDecision {
            model::decide_on_read(
                &self.read().await,
                uid,
                model::ConsoleHost {
                    display_manager: false,
                    login_screen: model::LoginScreen::Shown,
                    login_session_proof: model::LoginSessionProof::NONE,
                },
            )
        }
    }

    impl Drop for FakeLoginctl {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// #569: a finished login screen's leftovers are signalled through
    /// its own scope (`kill-session`), politely first; never with
    /// `terminate-session`, which logind ignores for a closing session.
    #[tokio::test]
    async fn a_finished_login_screens_leftovers_are_signalled_through_its_scope() {
        use model::login_screen::LeftoverSignal;
        let logind = FakeLoginctl::new("leftovers");
        let loginctl = logind.dir.join("loginctl");
        let loginctl = ["/bin/sh", loginctl.to_str().unwrap()];
        let signals = logind.dir.join("signals");
        let sent = || std::fs::read_to_string(&signals).unwrap_or_default();
        // Leftovers that end when asked.
        let ended = end_leftovers_with(&loginctl, "c25", || {
            usize::from(!sent().contains("kill-session"))
        })
        .await;
        assert_eq!(ended, (true, Some(LeftoverSignal::Terminate)));
        assert_eq!(sent(), "kill-session --signal=SIGTERM c25\n");
        // Leftovers that ignore SIGTERM are killed after the grace.
        logind.set("signals", None);
        let ended = end_leftovers_with(&loginctl, "c26", || {
            usize::from(!sent().contains("SIGKILL"))
        })
        .await;
        assert_eq!(ended, (true, Some(LeftoverSignal::Kill)));
        assert_eq!(
            sent(),
            "kill-session --signal=SIGTERM c26\nkill-session --signal=SIGKILL c26\n"
        );
        assert!(!sent().contains("terminate-session"));
        // A session logind no longer knows ends the attempt; one that is
        // not a session id is never signalled.
        logind.set("signals", None);
        logind.set("kill.fail", Some(""));
        assert_eq!(
            end_leftovers_with(&loginctl, "c27", || 1).await,
            (false, None)
        );
        assert_eq!(
            end_leftovers_with(&loginctl, "c28", || 0).await,
            (true, None)
        );
        logind.set("signals", None);
        logind.set("kill.fail", None);
        assert_eq!(
            end_leftovers_with(&loginctl, "../c29", || 1).await,
            (false, None)
        );
        assert_eq!(sent(), "");
    }

    /// The display manager's worker that led a login screen may stay a
    /// zombie for a moment after it exits: it no longer runs.
    #[test]
    fn a_zombie_leader_does_not_keep_a_login_screen_running() {
        assert!(leader_running(std::process::id()));
        assert!(!leader_running(u32::MAX));
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        for _ in 0..100 {
            if process_state(pid).is_some_and(|(state, _)| state == "Z") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            process_state(pid).map(|(state, _)| state).as_deref(),
            Some("Z")
        );
        assert!(!leader_running(pid));
        child.wait().unwrap();
    }

    const ACCOUNT: u32 = 1001;
    const ACCOUNT_X11: &str = "Id=2\nUser=1001\nName=tim\nSeat=seat0\nVTNr=7\nTTY=tty7\nClass=user\nType=x11\nState=online\nActive=no\nRemote=no\nService=arcen-login\nLockedHint=yes\nLeader=4242\n";
    const ROOT_SSH: &str = "Id=5\nUser=0\nName=root\nSeat=\nVTNr=0\nTTY=pts/0\nClass=user\nType=tty\nState=active\nActive=no\nRemote=yes\nService=sshd\nLockedHint=no\nLeader=900\n";
    const UNREADABLE: model::ConsoleDecision =
        model::ConsoleDecision::Refuse(ConsoleRefusal::SessionsUnreadable);

    #[tokio::test]
    async fn a_failing_loginctl_refuses_and_never_starts_a_second_session() {
        let logind = FakeLoginctl::new("fails").file("list.fail", "");
        assert_eq!(logind.read().await, Err(SessionsUnreadable::ListFailed));
        assert_eq!(logind.decide(ACCOUNT).await, UNREADABLE);
        // No loginctl at all.
        let missing = read_sessions_from(&["/nonexistent/arcen/loginctl"], COMMAND_TIMEOUT).await;
        assert_eq!(missing, Err(SessionsUnreadable::ListFailed));
    }

    #[tokio::test]
    async fn a_loginctl_that_hangs_refuses_within_its_bound() {
        let logind = FakeLoginctl::new("hangs").file("list.hang", "");
        let started = std::time::Instant::now();
        assert_eq!(logind.decide(ACCOUNT).await, UNREADABLE);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_garbled_loginctl_answer_refuses() {
        for (name, list) in [
            (
                "bus",
                &b"Failed to connect to bus: No such file or directory\n"[..],
            ),
            ("words", b"No sessions.\n"),
            ("binary", b"2 1001 tim\n\xff\xfe\n"),
        ] {
            let logind = FakeLoginctl::new(name).file("list", list);
            assert_eq!(
                logind.read().await,
                Err(SessionsUnreadable::ListGarbled),
                "{name}"
            );
            assert_eq!(logind.decide(ACCOUNT).await, UNREADABLE, "{name}");
        }
    }

    #[tokio::test]
    async fn a_session_logind_lists_but_will_not_describe_refuses() {
        // The account's own session is listed; its description fails and it
        // is still listed when asked again.
        let logind = FakeLoginctl::new("undescribed")
            .file("list", "2 1001 tim seat0 tty7\n5 0 root - pts/0\n")
            .show("5", ROOT_SSH);
        assert_eq!(
            logind.read().await,
            Err(SessionsUnreadable::SessionUndescribed)
        );
        assert_eq!(logind.decide(ACCOUNT).await, UNREADABLE);
    }

    #[tokio::test]
    async fn a_session_that_ended_between_the_two_lists_is_gone() {
        let logind = FakeLoginctl::new("ended")
            .file("list.0", "2 1001 tim seat0 tty7\n5 0 root - pts/0\n")
            .file("list", "5 0 root - pts/0\n")
            .show("5", ROOT_SSH);
        let read = logind.read().await.expect("complete");
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].id, "5");
    }

    #[tokio::test]
    async fn a_description_that_contradicts_the_list_refuses() {
        // Session 2 is listed for the account but described as root's.
        let logind = FakeLoginctl::new("contradicts")
            .file("list", "2 1001 tim seat0 tty7\n")
            .show("2", &ACCOUNT_X11.replace("User=1001", "User=0"));
        assert_eq!(logind.read().await, Err(SessionsUnreadable::Contradictory));
        assert_eq!(logind.decide(ACCOUNT).await, UNREADABLE);
        let garbage = FakeLoginctl::new("garbage-show")
            .file("list", "2 1001 tim seat0 tty7\n")
            .show("2", "<html>not a session</html>\n");
        assert_eq!(garbage.read().await, Err(SessionsUnreadable::Contradictory));
    }

    #[tokio::test]
    async fn only_a_complete_read_proves_the_account_has_no_session() {
        // logind answered: nobody, or only root's SSH session.
        let nobody = FakeLoginctl::new("nobody").file("list", "");
        assert_eq!(nobody.read().await, Ok(Vec::new()));
        assert_eq!(
            nobody.decide(ACCOUNT).await,
            model::ConsoleDecision::StartLoginSession { vt: 7 }
        );
        let ssh_only = FakeLoginctl::new("ssh-only")
            .file("list", "     5    0 root        pts/0\n")
            .show("5", ROOT_SSH);
        assert_eq!(
            ssh_only.decide(ACCOUNT).await,
            model::ConsoleDecision::StartLoginSession { vt: 7 }
        );
        // Read completely, the account's own session is joined.
        let held = FakeLoginctl::new("held")
            .file("list", "2 1001 tim seat0 tty7\n5 0 root - pts/0\n")
            .show("2", ACCOUNT_X11)
            .show("5", ROOT_SSH);
        assert!(matches!(
            held.decide(ACCOUNT).await,
            model::ConsoleDecision::Attach { ref session, activate: true, .. } if session == "2"
        ));
    }

    /// The account's GDM X11 session a launcher joined.
    const JOINED: &str = "Id=7\nUser=1001\nName=tim\nSeat=seat0\nVTNr=2\nTTY=tty2\nClass=user\nType=x11\nState=active\nActive=yes\nRemote=no\nService=gdm-password\nLockedHint=no\nLeader=4242\n";

    #[tokio::test]
    async fn one_unanswered_look_keeps_a_joined_session() {
        use model::session_watch::{SessionWatch, WatchStep};
        let logind = FakeLoginctl::new("watch-transient").show("7", JOINED);
        logind.set("sessions/7", Some(""));
        let mut watch = SessionWatch::new(ACCOUNT);
        assert_eq!(logind.watch(&mut watch, "7").await, WatchStep::Hold);
        // One `show-session` fails while logind still keeps the session.
        logind.set("show.7", None);
        assert_eq!(logind.watch(&mut watch, "7").await, WatchStep::Hold);
        logind.set("show.7", Some(JOINED));
        assert_eq!(logind.watch(&mut watch, "7").await, WatchStep::Hold);
        // One that takes longer than its bound.
        logind.set("show.hang", Some(""));
        assert_eq!(logind.watch(&mut watch, "7").await, WatchStep::Hold);
    }

    #[tokio::test]
    async fn a_logout_ends_the_joined_attachment() {
        use model::session_watch::{SessionWatch, WatchStep};
        // logind no longer describes it, and its state file is gone.
        let logind = FakeLoginctl::new("watch-logout");
        let mut watch = SessionWatch::new(ACCOUNT);
        assert_eq!(logind.watch(&mut watch, "7").await, WatchStep::Ended);
        // logind still describes it, closing.
        let closing = FakeLoginctl::new("watch-closing")
            .show("7", &JOINED.replace("State=active", "State=closing"));
        closing.set("sessions/7", Some(""));
        let mut watch = SessionWatch::new(ACCOUNT);
        assert_eq!(closing.watch(&mut watch, "7").await, WatchStep::Ended);
    }

    #[tokio::test]
    async fn a_logind_that_stays_silent_hands_the_console_back() {
        use model::session_watch::{SessionWatch, WatchStep, UNANSWERED_LOOKS_BEFORE_HAND_BACK};
        let logind = FakeLoginctl::new("watch-silent");
        logind.set("sessions/7", Some(""));
        let mut watch = SessionWatch::new(ACCOUNT);
        for look in 1..UNANSWERED_LOOKS_BEFORE_HAND_BACK {
            assert_eq!(
                logind.watch(&mut watch, "7").await,
                WatchStep::Hold,
                "look {look}"
            );
        }
        assert_eq!(logind.watch(&mut watch, "7").await, WatchStep::HandBack);
    }

    #[tokio::test]
    async fn a_look_at_the_joined_session_asks_logind_once() {
        use model::session_watch::{SessionWatch, WatchStep};
        // Arcen's own login session: `session_state` also asks for its
        // display; the watch does not.
        let logind = FakeLoginctl::new("watch-once")
            .show("7", &JOINED.replace("gdm-password", "arcen-login"));
        logind.set("sessions/7", Some(""));
        let mut watch = SessionWatch::new(ACCOUNT);
        assert_eq!(logind.watch(&mut watch, "7").await, WatchStep::Hold);
        let calls = std::fs::read_to_string(logind.dir.join("calls")).unwrap();
        assert_eq!(calls.lines().count(), 1, "{calls}");
    }
}
