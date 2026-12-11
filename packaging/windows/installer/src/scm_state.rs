// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Reading a service's state from `sc.exe query`, and from the service
//! control manager itself while a start is watched.
//!
//! Kept out of `#[cfg(windows)]`, like `acl` and `diagnosis`: whether
//! uninstall waits for the Pier to stop decides whether it deletes a binary
//! that is still running, and whether install reports the Pier running
//! decides its exit status, so both translations stay unit-testable on every
//! host. Only [`native`] calls Windows.

use std::time::Duration;

use arcen_session::install_lifecycle::ServiceStatusReading;

/// A service control manager state, as `sc.exe query` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScmState {
    Stopped,
    StartPending,
    StopPending,
    Running,
    ContinuePending,
    PausePending,
    Paused,
}

impl ScmState {
    /// Whether the service is on its way somewhere and will not accept a stop
    /// request yet (`sc stop` fails with 1052 while it is starting).
    pub fn is_transitional(self) -> bool {
        matches!(
            self,
            Self::StartPending | Self::ContinuePending | Self::PausePending
        )
    }
}

/// The state in `sc.exe query` output, or `None` when there is none, for
/// example because the service does not exist.
///
/// The field labels are localised on some Windows installations, so the
/// state field is found by its value, not its `STATE` label: an indented
/// `<label> : <number> <NAME>` line whose number and state name agree
/// (`4  RUNNING`). The unindented `SERVICE_NAME` line is never read, so a
/// service named `STOPPED` is not taken for a stopped one; nor are the
/// flags line (`NOT_STOPPABLE`, ...) or the numeric exit-code fields.
pub fn parse_state(query: &str) -> Option<ScmState> {
    query
        .lines()
        .filter(|line| line.starts_with(char::is_whitespace))
        .find_map(state_field)
}

/// The state one `sc.exe query` field names, when its value is a service
/// state number followed by that state's name.
fn state_field(line: &str) -> Option<ScmState> {
    let (_, value) = line.split_once(':')?;
    let mut words = value.split_whitespace();
    let state = match (words.next()?, words.next()?) {
        ("1", "STOPPED") => ScmState::Stopped,
        ("2", "START_PENDING") => ScmState::StartPending,
        ("3", "STOP_PENDING") => ScmState::StopPending,
        ("4", "RUNNING") => ScmState::Running,
        ("5", "CONTINUE_PENDING") => ScmState::ContinuePending,
        ("6", "PAUSE_PENDING") => ScmState::PausePending,
        ("7", "PAUSED") => ScmState::Paused,
        _ => return None,
    };
    Some(state)
}

/// The Win32 error `sc.exe query` exits with for a name no service has
/// (`ERROR_SERVICE_DOES_NOT_EXIST`).
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;

/// What one `sc.exe query` established about a service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServiceQuery {
    /// The service exists; its state, or `None` when the output named none.
    Present(Option<ScmState>),
    /// No service has the name (`ERROR_SERVICE_DOES_NOT_EXIST`, and only it).
    Absent,
    /// The query failed for any other reason (access denied, the manager
    /// unavailable, `sc.exe` not run): nothing is known about the service,
    /// not even whether it exists.
    Failed(String),
}

impl ServiceQuery {
    /// Whether nothing of the service can be running: it is stopped or does
    /// not exist. A failed query, or one that named no state, is neither.
    pub(crate) fn stopped_or_absent(&self) -> bool {
        matches!(self, Self::Absent | Self::Present(Some(ScmState::Stopped)))
    }
}

/// What an install must do with the existing service before it replaces a
/// file: nothing is replaced until the service reads stopped or absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BeforeReplace {
    /// Stopped or absent: nothing of it runs.
    Replace,
    /// Live in `state`: stop it first. `restart`: it was running or on its
    /// way up, so a failed install starts it again; a service found stopping
    /// or paused is not.
    Stop { state: ScmState, restart: bool },
}

/// Whether `query` lets an install replace files now, or which stop it
/// needs first.
///
/// # Errors
///
/// The service's state is unknown (the query failed, or named no state):
/// it may be running, so nothing may be replaced.
pub(crate) fn before_replace(query: &ServiceQuery) -> Result<BeforeReplace, String> {
    match query {
        ServiceQuery::Absent | ServiceQuery::Present(Some(ScmState::Stopped)) => {
            Ok(BeforeReplace::Replace)
        }
        ServiceQuery::Present(Some(state)) => Ok(BeforeReplace::Stop {
            state: *state,
            restart: matches!(
                *state,
                ScmState::Running | ScmState::StartPending | ScmState::ContinuePending
            ),
        }),
        ServiceQuery::Present(None) => {
            Err("its state could not be read: sc.exe query named none".to_owned())
        }
        ServiceQuery::Failed(error) => Err(format!("its state could not be read ({error})")),
    }
}

/// What `sc.exe query` said, from its exit code (`None`: it ended without
/// one) and its output. `sc.exe` exits with the Win32 error it met, so only
/// 1060 means there is no such service.
pub(crate) fn classify_query(exit_code: Option<i32>, stdout: &str) -> ServiceQuery {
    match exit_code {
        Some(0) => ServiceQuery::Present(parse_state(stdout)),
        Some(ERROR_SERVICE_DOES_NOT_EXIST) => ServiceQuery::Absent,
        Some(code) => {
            ServiceQuery::Failed(format!("sc.exe query exited {code}: {}", stdout.trim()))
        }
        None => ServiceQuery::Failed("sc.exe query ended without an exit code".to_owned()),
    }
}

/// Waits out a start in progress (a starting service refuses a stop with
/// 1052), asks the service to stop (`request_stop`) unless it is already
/// stopped or absent, and polls until it is. `pause` runs between polls,
/// at most `polls` times in each wait.
///
/// # Errors
///
/// The last reading when the service was never read as stopped or absent:
/// still running, or its state unknown because the query failed. Nothing
/// that needs the service stopped may proceed on that.
pub(crate) fn stop_and_wait(
    mut query: impl FnMut() -> ServiceQuery,
    request_stop: impl FnOnce(),
    mut pause: impl FnMut(),
    polls: u32,
) -> Result<(), ServiceQuery> {
    let mut state = query();
    for _ in 0..polls {
        if !matches!(&state, ServiceQuery::Present(Some(s)) if s.is_transitional()) {
            break;
        }
        pause();
        state = query();
    }
    if state.stopped_or_absent() {
        return Ok(());
    }
    request_stop();
    for _ in 0..polls {
        state = query();
        if state.stopped_or_absent() {
            return Ok(());
        }
        pause();
    }
    Err(state)
}

/// What the service control manager has configured for a service: its
/// command line (`lpBinaryPathName`) and the account it runs as
/// (`lpServiceStartName`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServiceIdentity {
    pub binary_path: String,
    pub account: String,
    /// `dwStartType`.
    pub start_type: StartType,
}

/// How a service starts (`dwStartType`, as `sc config start=` names it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartType {
    Boot,
    System,
    Auto,
    Demand,
    Disabled,
}

impl StartType {
    /// The start type `dwStartType` names; `None` for a value Windows does
    /// not define.
    pub(crate) const fn from_raw(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Boot),
            1 => Some(Self::System),
            2 => Some(Self::Auto),
            3 => Some(Self::Demand),
            4 => Some(Self::Disabled),
            _ => None,
        }
    }

    /// The `sc config <name> start=` value.
    pub(crate) const fn sc_value(self) -> &'static str {
        match self {
            Self::Boot => "boot",
            Self::System => "system",
            Self::Auto => "auto",
            Self::Demand => "demand",
            Self::Disabled => "disabled",
        }
    }
}

/// Whether `account` is the local system account, as the SCM names it.
pub(crate) fn is_local_system(account: &str) -> bool {
    ["LocalSystem", ".\\LocalSystem", "NT AUTHORITY\\SYSTEM"]
        .iter()
        .any(|name| account.trim().eq_ignore_ascii_case(name))
}

/// How the installer may treat a service that already has the Pier's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExistingService {
    /// The Arcen Pier, running as the local system account.
    Pier,
    /// The Arcen Pier, set to run as another account (`account`): it is
    /// repaired to the local system account, which it needs to read the
    /// signed-in users' tokens.
    PierUnderAccount { account: String },
    /// Something else under the name: it is not changed (`image`).
    Foreign { image: String },
}

/// What `identity` says about an existing service with the Pier's name.
pub(crate) fn existing_service(identity: &ServiceIdentity) -> ExistingService {
    let argv = argv_of(&identity.binary_path);
    let image = argv.first().map_or("", String::as_str);
    let is_pier = std::path::Path::new(&image.replace('\\', "/"))
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("arcen-pier.exe"));
    if !is_pier {
        ExistingService::Foreign {
            image: image.to_owned(),
        }
    } else if is_local_system(&identity.account) {
        ExistingService::Pier
    } else {
        ExistingService::PierUnderAccount {
            account: identity.account.clone(),
        }
    }
}

/// A whole service command line split as the Pier's `std::env::args` splits
/// it on Windows: the executable first (a quote toggles quoting, nothing
/// escapes, a space or tab outside quotes ends it), then the
/// `CommandLineToArgvW` rules: quotes, backslashes before a quote, `""`
/// inside quotes, empty quoted arguments. Empty for an empty line.
fn argv_of(binary_path: &str) -> Vec<String> {
    use std::{iter::repeat_n, mem::take};
    let (mut args, mut arg, mut quoted, mut slashes) = (Vec::new(), String::new(), false, 0);
    let line = binary_path.trim_start_matches([' ', '\t']);
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if args.is_empty() && (quoted || !matches!(c, ' ' | '\t')) {
            match c {
                '"' => quoted = !quoted,
                _ => arg.push(c),
            }
            continue;
        }
        let n = if c == '\\' { 0 } else { take(&mut slashes) };
        arg.extend(repeat_n('\\', if c == '"' { n / 2 } else { n }));
        match c {
            '\\' => slashes += 1,
            '"' if n % 2 == 1 || (quoted && chars.next_if_eq(&'"').is_some()) => arg.push('"'),
            // A quote at the very end leaves `quoted` set: its argument is kept, even empty.
            '"' => quoted = !quoted || chars.peek().is_none(),
            // A run of spaces and tabs separates once, at its last.
            ' ' | '\t' if !quoted && matches!(chars.peek(), Some(' ' | '\t')) => {}
            ' ' | '\t' if !quoted => args.push(take(&mut arg)),
            _ => arg.push(c),
        }
    }
    arg.extend(repeat_n('\\', slashes));
    args.extend((quoted || !arg.is_empty()).then_some(arg));
    args
}

/// `path` as Windows compares it: quotes and surrounding space, the `\\?\`
/// prefix and trailing separators removed, `/` read as `\`. Callers compare
/// the result case-insensitively.
fn normalized_path(path: &str) -> String {
    let unified = path.trim().trim_matches('"').replace('/', "\\");
    let bare = unified.strip_prefix(r"\\?\").unwrap_or(unified.as_str());
    bare.trim_end_matches('\\').to_owned()
}

fn same_path(a: &str, b: &str) -> bool {
    normalized_path(a).eq_ignore_ascii_case(&normalized_path(b))
}

/// Whether uninstalling the Pier whose executable is `expected_image` may
/// stop and delete the service `identity` describes: it must start that
/// very executable, not merely one named `arcen-pier.exe` in another
/// prefix (R3-04). With `expected_config` (a `--purge`), the configuration
/// the Pier reads must also be that file, so the purge never takes another
/// Pier's data: the `--config` its command line names or, with none, the
/// Pier's default, `default_config` (`%ProgramData%\Arcen\pier.json`,
/// `hosts/windows/src/paths.rs`, R4-05), read from the arguments after the
/// `service` verb. A Pier started with `--no-config` reads no file, and one
/// whose first argument is not `service` does not run as the service, so
/// neither is a purge's (F-05, A3-10).
///
/// # Errors
///
/// Why the service is not this uninstall's, as a clause after "the service".
pub(crate) fn uninstall_target(
    identity: &ServiceIdentity,
    expected_image: &str,
    expected_config: Option<&str>,
    default_config: &str,
) -> Result<(), String> {
    if let ExistingService::Foreign { image } = existing_service(identity) {
        return Err(format!("starts {image}, not the Arcen Pier"));
    }
    let tokens = argv_of(&identity.binary_path);
    let image = tokens.first().map_or("", String::as_str);
    if !same_path(image, expected_image) {
        return Err(format!(
            "starts {image}, a Pier installed elsewhere, not {expected_image}"
        ));
    }
    if let Some(expected) = expected_config {
        // Only `service` first runs the Pier's service
        // (`parse_maintenance_command`); anything else proves no
        // configuration (A3-10). The service reads the rest
        // (`parse_service_args`) with `find_config_request`: `--config`
        // takes the next one and twice is refused (and with none the Pier
        // refuses to start, as the empty path here does); `--no-config`,
        // alone or with `--config` (which the Pier refuses), reads no file
        // (F-05).
        if tokens.get(1).map(String::as_str) != Some("service") {
            return Err(format!("has no service verb first, not {expected}"));
        }
        let (mut config, mut disabled) = (None, false);
        let mut args = tokens.into_iter().skip(2);
        while let Some(arg) = args.next() {
            disabled |= arg == "--no-config";
            if arg == "--config" && config.replace(args.next().unwrap_or_default()).is_some() {
                return Err(format!("names --config more than once, not {expected}"));
            }
        }
        if disabled {
            return Err(format!(
                "reads no configuration (--no-config), not {expected}"
            ));
        }
        let config = config.as_deref().unwrap_or(default_config);
        if !same_path(config, expected) {
            return Err(format!(
                "reads its configuration from {config}, not {expected}"
            ));
        }
    }
    Ok(())
}

/// Whether `identity`, read back after registration, is the Pier's
/// required configuration: `expected_binary_path` as the local system
/// account.
///
/// # Errors
///
/// What differs.
pub(crate) fn verify_registered(
    identity: &ServiceIdentity,
    expected_binary_path: &str,
) -> Result<(), String> {
    if !identity
        .binary_path
        .trim()
        .eq_ignore_ascii_case(expected_binary_path.trim())
    {
        return Err(format!(
            "its command line reads {:?} after registration, not {expected_binary_path:?}",
            identity.binary_path
        ));
    }
    if !is_local_system(&identity.account) {
        return Err(format!(
            "it runs as {:?} after registration, not LocalSystem",
            identity.account
        ));
    }
    Ok(())
}

/// One `SERVICE_STATUS_PROCESS`, as the fields the installer reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct StatusProcess {
    /// `dwCurrentState`.
    pub current_state: u32,
    /// `dwCheckPoint`.
    pub checkpoint: u32,
    /// `dwWaitHint`, in milliseconds.
    pub wait_hint_ms: u32,
    /// `dwWin32ExitCode`.
    pub exit_code: u32,
    /// `dwServiceSpecificExitCode`.
    pub service_exit_code: u32,
    /// `dwProcessId`.
    pub process_id: u32,
}

/// The shared reading for one `SERVICE_STATUS_PROCESS`.
pub(crate) fn reading_from_status(status: StatusProcess) -> ServiceStatusReading {
    let StatusProcess {
        current_state,
        checkpoint,
        wait_hint_ms,
        exit_code,
        service_exit_code,
        process_id,
    } = status;
    let wait_hint = Duration::from_millis(u64::from(wait_hint_ms));
    match current_state {
        1 => ServiceStatusReading::Stopped {
            exit_code,
            service_exit_code,
        },
        2 => ServiceStatusReading::Starting {
            progress: checkpoint,
            wait_hint,
            process_id,
        },
        3 => ServiceStatusReading::Stopping {
            progress: checkpoint,
            wait_hint,
        },
        4 => ServiceStatusReading::Running { process_id },
        5 => ServiceStatusReading::Other("continue_pending"),
        6 => ServiceStatusReading::Other("pause_pending"),
        7 => ServiceStatusReading::Other("paused"),
        other => ServiceStatusReading::Unreadable(format!("unknown service state {other}")),
    }
}

/// The service control manager calls the installer makes while it starts
/// the service and watches it come up.
#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) mod native {
    use std::ffi::OsStr;
    use std::io;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt as _;
    use std::ptr::{null, null_mut};

    use arcen_session::install_lifecycle::ServiceStatusReading;
    use windows_sys::Win32::Foundation::ERROR_SERVICE_ALREADY_RUNNING;
    use windows_sys::Win32::System::Services::{
        ChangeServiceConfig2W, CloseServiceHandle, OpenSCManagerW, OpenServiceW,
        QUERY_SERVICE_CONFIGW, QueryServiceConfig2W, QueryServiceConfigW, QueryServiceStatusEx,
        SC_HANDLE, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_CHANGE_CONFIG,
        SERVICE_CONFIG_PRESHUTDOWN_INFO, SERVICE_PRESHUTDOWN_INFO, SERVICE_QUERY_CONFIG,
        SERVICE_QUERY_STATUS, SERVICE_START, SERVICE_STATUS_PROCESS, StartServiceW,
    };

    /// A NUL-terminated UTF-16 string the SCM returned (empty for null).
    ///
    /// # Safety
    ///
    /// `pointer` is null or points to a live NUL-terminated UTF-16 string.
    unsafe fn wide_string(pointer: *const u16) -> String {
        if pointer.is_null() {
            return String::new();
        }
        let mut length = 0;
        // SAFETY: the caller guarantees a NUL terminator within the string.
        while unsafe { *pointer.add(length) } != 0 {
            length += 1;
        }
        // SAFETY: `length` units before the terminator are live.
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(pointer, length) })
    }

    /// An open service control manager handle, closed on drop.
    #[derive(Debug)]
    struct ScHandle(SC_HANDLE);

    impl Drop for ScHandle {
        fn drop(&mut self) {
            // SAFETY: the handle came from OpenSCManagerW or OpenServiceW and
            // is closed once.
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }

    /// A service opened to be started and queried.
    #[derive(Debug)]
    pub(crate) struct Service {
        service: ScHandle,
        _manager: ScHandle,
    }

    impl Service {
        /// Opens `name` for `SERVICE_START` and `SERVICE_QUERY_STATUS`.
        ///
        /// # Errors
        ///
        /// The Windows error when the manager or the service cannot be opened.
        pub(crate) fn open(name: &str) -> Result<Self, String> {
            Self::open_for(name, SERVICE_START | SERVICE_QUERY_STATUS)
        }

        fn open_for(name: &str, access: u32) -> Result<Self, String> {
            // SAFETY: null machine and database names select the local
            // active database.
            let manager = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
            if manager.is_null() {
                return Err(format!(
                    "open the service control manager: {}",
                    io::Error::last_os_error()
                ));
            }
            let manager = ScHandle(manager);
            let wide: Vec<u16> = OsStr::new(name).encode_wide().chain([0]).collect();
            // SAFETY: `wide` is NUL-terminated and outlives the call.
            let service = unsafe { OpenServiceW(manager.0, wide.as_ptr(), access) };
            if service.is_null() {
                return Err(format!(
                    "open service {name}: {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(Self {
                service: ScHandle(service),
                _manager: manager,
            })
        }

        /// Asks the manager to start the service; one already running is
        /// not an error.
        ///
        /// # Errors
        ///
        /// The Windows error the manager refused the start with.
        pub(crate) fn start(&self) -> Result<(), String> {
            // SAFETY: the handle was opened with SERVICE_START; no arguments.
            if unsafe { StartServiceW(self.service.0, 0, null()) } != 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() == i32::try_from(ERROR_SERVICE_ALREADY_RUNNING).ok() {
                Ok(())
            } else {
                Err(error.to_string())
            }
        }

        /// Sets `name`'s preshutdown timeout: how long Windows waits for the
        /// service after its shutdown notice before it moves on.
        ///
        /// # Errors
        ///
        /// The Windows error when the service cannot be opened or changed.
        pub(crate) fn set_preshutdown_timeout(name: &str, timeout_ms: u32) -> Result<(), String> {
            let service = Self::open_for(name, SERVICE_CHANGE_CONFIG)?;
            let info = SERVICE_PRESHUTDOWN_INFO {
                dwPreshutdownTimeout: timeout_ms,
            };
            // SAFETY: the handle was opened with SERVICE_CHANGE_CONFIG and
            // `info` is a live SERVICE_PRESHUTDOWN_INFO for the call.
            let ok = unsafe {
                ChangeServiceConfig2W(
                    service.service.0,
                    SERVICE_CONFIG_PRESHUTDOWN_INFO,
                    (&raw const info).cast(),
                )
            };
            if ok == 0 {
                return Err(format!(
                    "ChangeServiceConfig2W(preshutdown): {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(())
        }

        /// `name`'s preshutdown timeout in milliseconds.
        ///
        /// # Errors
        ///
        /// The Windows error when the service cannot be opened or read.
        pub(crate) fn preshutdown_timeout(name: &str) -> Result<u32, String> {
            let service = Self::open_for(name, SERVICE_QUERY_CONFIG)?;
            // SAFETY: SERVICE_PRESHUTDOWN_INFO is plain old data.
            let mut info: SERVICE_PRESHUTDOWN_INFO = unsafe { std::mem::zeroed() };
            let mut needed = 0_u32;
            // SAFETY: the buffer is a live SERVICE_PRESHUTDOWN_INFO of the
            // size passed, and the handle was opened with
            // SERVICE_QUERY_CONFIG.
            let ok = unsafe {
                QueryServiceConfig2W(
                    service.service.0,
                    SERVICE_CONFIG_PRESHUTDOWN_INFO,
                    (&raw mut info).cast::<u8>(),
                    u32::try_from(size_of::<SERVICE_PRESHUTDOWN_INFO>()).unwrap_or(u32::MAX),
                    &raw mut needed,
                )
            };
            if ok == 0 {
                return Err(format!(
                    "QueryServiceConfig2W(preshutdown): {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(info.dwPreshutdownTimeout)
        }

        /// `name`'s configured command line and account
        /// (`QueryServiceConfigW`).
        ///
        /// # Errors
        ///
        /// The Windows error when the service cannot be opened or read.
        pub(crate) fn identity(name: &str) -> Result<super::ServiceIdentity, String> {
            let service = Self::open_for(name, SERVICE_QUERY_CONFIG)?;
            let mut needed = 0_u32;
            // SAFETY: a null buffer of size 0 asks for the size needed.
            unsafe { QueryServiceConfigW(service.service.0, null_mut(), 0, &raw mut needed) };
            if needed == 0 {
                return Err(format!(
                    "QueryServiceConfigW(size): {}",
                    io::Error::last_os_error()
                ));
            }
            // u64 storage keeps the QUERY_SERVICE_CONFIGW header aligned.
            let mut buffer = vec![0_u64; (needed as usize).div_ceil(8)];
            let config = buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
            // SAFETY: the buffer holds at least `needed` bytes, aligned for
            // QUERY_SERVICE_CONFIGW, and the handle has SERVICE_QUERY_CONFIG.
            let ok =
                unsafe { QueryServiceConfigW(service.service.0, config, needed, &raw mut needed) };
            if ok == 0 {
                return Err(format!(
                    "QueryServiceConfigW: {}",
                    io::Error::last_os_error()
                ));
            }
            // SAFETY: the call filled `config`; its string pointers point
            // into `buffer`, which outlives these reads.
            let (binary_path, account) = unsafe {
                (
                    wide_string((*config).lpBinaryPathName),
                    wide_string((*config).lpServiceStartName),
                )
            };
            // SAFETY: as above; `config` was filled by the call.
            let raw_start = unsafe { (*config).dwStartType };
            let start_type = super::StartType::from_raw(raw_start)
                .ok_or_else(|| format!("{name} has an unknown start type {raw_start}"))?;
            Ok(super::ServiceIdentity {
                binary_path,
                account,
                start_type,
            })
        }

        /// The service's current status, or why it could not be read.
        pub(crate) fn query(&self) -> ServiceStatusReading {
            // SAFETY: SERVICE_STATUS_PROCESS is plain old data.
            let mut status: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
            let mut needed = 0_u32;
            // SAFETY: the buffer is a live SERVICE_STATUS_PROCESS of the size
            // passed, and the handle was opened with SERVICE_QUERY_STATUS.
            let ok = unsafe {
                QueryServiceStatusEx(
                    self.service.0,
                    SC_STATUS_PROCESS_INFO,
                    (&raw mut status).cast::<u8>(),
                    u32::try_from(size_of::<SERVICE_STATUS_PROCESS>()).unwrap_or(u32::MAX),
                    &raw mut needed,
                )
            };
            if ok == 0 {
                return ServiceStatusReading::Unreadable(format!(
                    "QueryServiceStatusEx: {}",
                    io::Error::last_os_error()
                ));
            }
            super::reading_from_status(super::StatusProcess {
                current_state: status.dwCurrentState,
                checkpoint: status.dwCheckPoint,
                wait_hint_ms: status.dwWaitHint,
                exit_code: status.dwWin32ExitCode,
                service_exit_code: status.dwServiceSpecificExitCode,
                process_id: status.dwProcessId,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START_PENDING: &str = "\r\nSERVICE_NAME: ArcenPier \r\n        TYPE               : 10  WIN32_OWN_PROCESS  \r\n        STATE              : 2  START_PENDING \r\n                                (NOT_STOPPABLE, NOT_PAUSABLE, IGNORES_SHUTDOWN)\r\n        WIN32_EXIT_CODE    : 0  (0x0)\r\n";

    #[test]
    fn a_starting_service_is_not_mistaken_for_a_stopped_one() {
        // The old check looked only for RUNNING, so a service still starting
        // read as stopped and uninstall deleted a binary that was in use.
        assert_eq!(parse_state(START_PENDING), Some(ScmState::StartPending));
        assert!(ScmState::StartPending.is_transitional());
    }

    #[test]
    fn the_state_names_are_read_whatever_the_labels_say() {
        let norwegian = "TJENESTENAVN: ArcenPier\r\n        TILSTAND           : 4  RUNNING\r\n                                (STOPPABLE, NOT_PAUSABLE, ACCEPTS_SHUTDOWN)\r\n";
        assert_eq!(parse_state(norwegian), Some(ScmState::Running));
        assert_eq!(
            parse_state("        STATE              : 3  STOP_PENDING \r\n"),
            Some(ScmState::StopPending)
        );
        assert_eq!(
            parse_state("        STATE              : 1  STOPPED \r\n"),
            Some(ScmState::Stopped)
        );
    }

    #[test]
    fn no_state_means_no_service() {
        assert_eq!(
            parse_state(
                "[SC] EnumQueryServicesStatus:OpenService FAILED 1060:\r\n\r\nThe specified service does not exist as an installed service.\r\n"
            ),
            None
        );
        assert_eq!(parse_state(""), None);
    }

    #[test]
    fn the_managers_status_becomes_the_shared_reading() {
        let status = |current_state, checkpoint, wait_hint_ms| StatusProcess {
            current_state,
            checkpoint,
            wait_hint_ms,
            process_id: 812,
            ..StatusProcess::default()
        };
        assert_eq!(
            reading_from_status(status(2, 3, 10_000)),
            ServiceStatusReading::Starting {
                progress: 3,
                wait_hint: Duration::from_secs(10),
                process_id: 812,
            }
        );
        assert_eq!(
            reading_from_status(status(4, 0, 0)),
            ServiceStatusReading::Running { process_id: 812 }
        );
        // ERROR_SERVICE_SPECIFIC_ERROR with the Pier's own code.
        assert_eq!(
            reading_from_status(StatusProcess {
                current_state: 1,
                exit_code: 1066,
                service_exit_code: 6,
                ..StatusProcess::default()
            }),
            ServiceStatusReading::Stopped {
                exit_code: 1066,
                service_exit_code: 6,
            }
        );
        assert_eq!(
            reading_from_status(status(7, 0, 0)),
            ServiceStatusReading::Other("paused")
        );
        assert!(matches!(
            reading_from_status(status(42, 0, 0)),
            ServiceStatusReading::Unreadable(_)
        ));
    }

    /// Only `ERROR_SERVICE_DOES_NOT_EXIST` means absent: an access-denied
    /// query read as "no service" let the install skip the check that
    /// refuses a foreign service under the Pier's name.
    #[test]
    fn only_1060_means_no_service() {
        assert_eq!(
            classify_query(
                Some(1060),
                "[SC] EnumQueryServicesStatus:OpenService FAILED 1060:"
            ),
            ServiceQuery::Absent
        );
        assert!(matches!(
            classify_query(Some(5), "[SC] OpenService FAILED 5:\r\n\r\nAccess is denied.\r\n"),
            ServiceQuery::Failed(error) if error.contains("Access is denied")
        ));
        assert!(matches!(classify_query(None, ""), ServiceQuery::Failed(_)));
        assert_eq!(
            classify_query(Some(0), START_PENDING),
            ServiceQuery::Present(Some(ScmState::StartPending))
        );
        assert_eq!(
            classify_query(Some(0), "SERVICE_NAME: ArcenPier\r\n"),
            ServiceQuery::Present(None)
        );
    }

    /// A stop counts only when the service reads stopped or absent: a query
    /// that failed or named no state is not a stopped service, so a failed
    /// upgrade does not swap files under a Pier that may still run.
    #[test]
    fn a_service_whose_state_cannot_be_read_is_not_stopped() {
        let run = |readings: Vec<ServiceQuery>| {
            let mut readings = readings.into_iter();
            let mut stop_requested = false;
            let result = stop_and_wait(
                || {
                    readings
                        .next()
                        .unwrap_or_else(|| ServiceQuery::Failed("access denied".to_owned()))
                },
                || stop_requested = true,
                || {},
                3,
            );
            (result, stop_requested)
        };
        let running = ServiceQuery::Present(Some(ScmState::Running));
        let stopped = ServiceQuery::Present(Some(ScmState::Stopped));

        assert_eq!(run(vec![stopped.clone()]), (Ok(()), false));
        assert_eq!(run(vec![ServiceQuery::Absent]), (Ok(()), false));
        assert_eq!(run(vec![running.clone(), stopped]), (Ok(()), true));
        assert_eq!(
            run(vec![running, ServiceQuery::Absent]),
            (Ok(()), true),
            "deleted while stopping"
        );
        assert_eq!(
            run(Vec::new()),
            (Err(ServiceQuery::Failed("access denied".to_owned())), true),
            "never readable: unknown, not stopped"
        );
        assert_eq!(
            run(vec![ServiceQuery::Present(None); 4]).0,
            Err(ServiceQuery::Present(None))
        );
    }

    #[test]
    fn flags_are_not_states() {
        assert_eq!(
            parse_state("(NOT_STOPPABLE, NOT_PAUSABLE, IGNORES_SHUTDOWN)"),
            None
        );
    }

    /// R2-02: a service named after a state, or a numeric field that happens
    /// to hold a state's number, is not read as the service's state.
    #[test]
    fn only_the_state_field_names_the_state() {
        let named_stopped = "\r\nSERVICE_NAME: STOPPED\r\n        TYPE               : 10  WIN32_OWN_PROCESS  \r\n        STATE              : 4  RUNNING \r\n                                (STOPPABLE, NOT_PAUSABLE, ACCEPTS_SHUTDOWN)\r\n        WIN32_EXIT_CODE    : 1  (0x1)\r\n";
        assert_eq!(parse_state(named_stopped), Some(ScmState::Running));
        assert_eq!(
            parse_state("SERVICE_NAME: 1 STOPPED\r\n        STATE   : 2  START_PENDING\r\n"),
            Some(ScmState::StartPending)
        );
        assert_eq!(parse_state("SERVICE_NAME: 1 STOPPED\r\n"), None);
        assert_eq!(
            parse_state("        WIN32_EXIT_CODE    : 1  (0x1)\r\n"),
            None,
            "an exit code of 1 is not STOPPED"
        );
        assert_eq!(
            parse_state("        STATE              : 4  STOPPED\r\n"),
            None,
            "a number and a name that disagree are not a state"
        );
    }

    /// R2-03: files are replaced only under a service read stopped or
    /// absent; every other live state is stopped first, and only a service
    /// that was running or coming up is started again after a failure.
    #[test]
    fn only_a_stopped_or_absent_service_lets_files_be_replaced() {
        let present = |state| ServiceQuery::Present(Some(state));
        assert_eq!(
            before_replace(&ServiceQuery::Absent),
            Ok(BeforeReplace::Replace)
        );
        assert_eq!(
            before_replace(&present(ScmState::Stopped)),
            Ok(BeforeReplace::Replace)
        );
        for (state, restart) in [
            (ScmState::Running, true),
            (ScmState::StartPending, true),
            (ScmState::ContinuePending, true),
            (ScmState::StopPending, false),
            (ScmState::PausePending, false),
            (ScmState::Paused, false),
        ] {
            assert_eq!(
                before_replace(&present(state)),
                Ok(BeforeReplace::Stop { state, restart }),
                "{state:?}"
            );
        }
        assert!(before_replace(&ServiceQuery::Present(None)).is_err());
        assert!(
            before_replace(&ServiceQuery::Failed("access denied".to_owned()))
                .is_err_and(|error| error.contains("access denied"))
        );
    }

    fn identity(binary_path: &str, account: &str) -> ServiceIdentity {
        ServiceIdentity {
            binary_path: binary_path.to_owned(),
            account: account.to_owned(),
            start_type: StartType::Auto,
        }
    }

    /// #711 R4-20: an existing Pier set to run as another account is
    /// repaired to `LocalSystem`, and a service under the name that is not
    /// the Pier is never changed.
    #[test]
    fn only_the_pier_is_repaired_and_only_to_local_system() {
        let pier = r#""C:\Program Files\Arcen\arcen-pier.exe" service --config "C:\ProgramData\Arcen\pier.json""#;
        assert_eq!(
            existing_service(&identity(pier, "LocalSystem")),
            ExistingService::Pier
        );
        assert_eq!(
            existing_service(&identity(pier, "NT AUTHORITY\\SYSTEM")),
            ExistingService::Pier
        );
        assert_eq!(
            existing_service(&identity(pier, ".\\artist")),
            ExistingService::PierUnderAccount {
                account: ".\\artist".to_owned()
            }
        );
        assert_eq!(
            existing_service(&identity(
                r"C:\Tools\ARCEN-PIER.EXE service",
                "NT AUTHORITY\\LocalService"
            )),
            ExistingService::PierUnderAccount {
                account: "NT AUTHORITY\\LocalService".to_owned()
            }
        );
        assert_eq!(
            existing_service(&identity(
                r#""C:\Vendor\remote-agent.exe" --arcen-pier.exe"#,
                "LocalSystem"
            )),
            ExistingService::Foreign {
                image: r"C:\Vendor\remote-agent.exe".to_owned()
            }
        );
    }

    #[test]
    fn registration_is_verified_as_written() {
        let expected = r#""C:\Arcen\arcen-pier.exe" service --config "C:\Data\pier.json""#;
        assert_eq!(
            verify_registered(&identity(expected, "LocalSystem"), expected),
            Ok(())
        );
        assert!(
            verify_registered(&identity(expected, ".\\artist"), expected)
                .is_err_and(|error| error.contains("not LocalSystem"))
        );
        assert!(
            verify_registered(
                &identity(r#""C:\Old\arcen-pier.exe" service"#, "LocalSystem"),
                expected
            )
            .is_err_and(|error| error.contains("command line"))
        );
    }

    /// R3-04: uninstall removes only the service of the Pier it was pointed
    /// at, judged by the full executable path, not its file name.
    #[test]
    fn uninstall_takes_only_the_service_of_its_own_prefix() {
        let ours = r#""C:\Program Files\Arcen\Pier\arcen-pier.exe" service --config "C:\ProgramData\Arcen\pier.json""#;
        let image = r"C:\Program Files\Arcen\Pier\arcen-pier.exe";
        let config = r"C:\ProgramData\Arcen\pier.json";
        let system = |line: &str| identity(line, "LocalSystem");

        assert_eq!(
            uninstall_target(&system(ours), image, Some(config), config),
            Ok(())
        );
        assert_eq!(
            uninstall_target(
                &system(r#""c:/program files/arcen/pier/ARCEN-PIER.EXE" service"#),
                r"\\?\C:\Program Files\Arcen\Pier\arcen-pier.exe",
                Some(config),
                config
            ),
            Ok(()),
            "case, separators, the verbatim prefix and a missing --config do not matter"
        );
        // R4-05: with no --config the Pier reads its default, so a purge
        // of another data directory is not that Pier's.
        assert!(
            uninstall_target(
                &system(r#""C:\Program Files\Arcen\Pier\arcen-pier.exe" service"#),
                image,
                Some(r"D:\Staging\pier.json"),
                config
            )
            .is_err_and(|error| error.contains(r"from C:\ProgramData\Arcen\pier.json"))
        );
        // F-05: a Pier started with --no-config reads no file, not the
        // default, so a purge of the default data is not that Pier's.
        assert!(
            uninstall_target(
                &system(r#""C:\Program Files\Arcen\Pier\arcen-pier.exe" service --no-config"#),
                image,
                Some(config),
                config
            )
            .is_err_and(|error| error.contains("--no-config"))
        );
        assert_eq!(
            uninstall_target(
                &system(r#""C:\Program Files\Arcen\Pier\arcen-pier.exe" service --no-config"#),
                image,
                None,
                config
            ),
            Ok(()),
            "without --purge a --no-config Pier is still uninstalled"
        );
        assert!(
            uninstall_target(
                &system(
                    r#""D:\Staging\Pier\arcen-pier.exe" service --config "D:\Staging\pier.json""#
                ),
                image,
                None,
                config
            )
            .is_err_and(|error| error.contains("installed elsewhere"))
        );
        assert!(
            uninstall_target(
                &system(r#""C:\Program Files\Arcen\Pier\arcen-pier.exe" service --config "D:\Other\pier.json""#),
                image,
                Some(config),
                config
            )
            .is_err_and(|error| error.contains(r"D:\Other\pier.json"))
        );
        assert_eq!(
            uninstall_target(
                &system(
                    r#""C:\Program Files\Arcen\Pier\arcen-pier.exe" service --config "D:\Other\pier.json""#
                ),
                image,
                None,
                config
            ),
            Ok(()),
            "without --purge the configuration is not touched"
        );
        assert!(
            uninstall_target(
                &system(r#""C:\Vendor\agent.exe" service"#),
                image,
                None,
                config
            )
            .is_err_and(|error| error.contains("not the Arcen Pier"))
        );
    }

    /// A1-07, A3-10: a purge reads a service's configuration from the
    /// arguments the Pier itself gets (Windows' argv of the whole command
    /// line, the `service` verb first, then `find_config_request`), not from
    /// a substring of its command line, and refuses a line that proves none.
    #[test]
    fn purge_reads_the_configuration_from_the_piers_own_arguments() {
        let spaced = r"C:\Program Files\Arcen\Pier\arcen-pier.exe";
        let plain = r"C:\Arcen\arcen-pier.exe";
        let config = r"C:\ProgramData\Arcen\pier.json";
        let ours = r#""C:\ProgramData\Arcen\pier.json""#;
        let q = format!(r#""{spaced}""#);
        for (image, line, refusal) in [
            (spaced, format!(r#"{q} service "--config" {ours}"#), None),
            (spaced, format!("{q} service --config {config}"), None),
            (
                spaced,
                format!(r#"{q} service --tls-cert "C:\Certs\--config.pem""#),
                None,
            ),
            (
                spaced,
                format!("{q} service --config {ours} --config {ours}"),
                Some("more than once"),
            ),
            (
                spaced,
                format!(r#"{q} service "--no-config""#),
                Some("--no-config"),
            ),
            (
                spaced,
                format!("{q} service --config {ours} --no-config"),
                Some("--no-config"),
            ),
            (
                spaced,
                format!(r#"{q} service --config "" {ours}"#),
                Some("from , not"),
            ),
            (
                spaced,
                format!(r#"{q} service --config "C:\ProgramData\Arcen\pier.json\" --no-config""#),
                Some(r#"from C:\ProgramData\Arcen\pier.json" --no-config"#),
            ),
            // The image: quoted with its spaces, or split at its first space
            // (Windows may start C:\Program.exe); a tab separates like a space.
            (spaced, format!("{q}\tservice\t--config\t{ours}"), None),
            (
                spaced,
                format!("{spaced} service --config {ours}"),
                Some(r"starts C:\Program, not"),
            ),
            (plain, format!("{plain}\tservice --config {ours}"), None),
            // A quote does not end the image for the Pier's argv: no verb.
            (
                plain,
                format!(r#""{plain}"service --config {ours}"#),
                Some("not the Arcen Pier"),
            ),
            // The verb: exactly `service`, first, or the Pier is not the service.
            (spaced, q.clone(), Some("service verb")),
            (spaced, format!("{q} --config {ours}"), Some("service verb")),
            (
                spaced,
                format!("{q} validate-config --config {ours}"),
                Some("service verb"),
            ),
            (
                spaced,
                format!("{q} SERVICE --config {ours}"),
                Some("service verb"),
            ),
            (
                spaced,
                format!("{q} --verbose service --config {ours}"),
                Some("service verb"),
            ),
            (spaced, format!("{q} {ours} service"), Some("service verb")),
            // A --config with no value: the Pier refuses to start.
            (spaced, format!("{q} service --config"), Some("from , not")),
        ] {
            let result =
                uninstall_target(&identity(&line, "LocalSystem"), image, Some(config), config);
            match refusal {
                None => assert_eq!(result, Ok(()), "{line}"),
                Some(why) => assert!(
                    result.as_ref().is_err_and(|error| error.contains(why)),
                    "{line}: {result:?}"
                ),
            }
        }
    }
}
