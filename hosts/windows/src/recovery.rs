// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

const JOURNAL_VERSION: u32 = 7;
const MIN_SUPPORTED_JOURNAL_VERSION: u32 = 1;
const MAX_JOURNAL_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchdogResource {
    Display,
    NvapiHeadless,
    Timezone,
}

impl WatchdogResource {
    pub(crate) const fn as_arg(self) -> &'static str {
        match self {
            Self::Display => "display",
            Self::NvapiHeadless => "nvapi-headless",
            Self::Timezone => "timezone",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "display" => Ok(Self::Display),
            "nvapi-headless" => Ok(Self::NvapiHeadless),
            "timezone" => Ok(Self::Timezone),
            _ => Err("--resource must be display, nvapi-headless, or timezone".to_string()),
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchdogWait {
    Disarmed,
    ParentExited,
}

/// Waits for the watched process to exit. `armed` says whether the
/// watched journal may still be at its path: the display watchdog judges it
/// by its generation (#553), the others by the file alone. A parent gone
/// before readiness never mutated anything: `discard_unmutated` removes its
/// journal, where the watchdog can prove it is that parent's.
#[cfg(windows)]
pub(crate) fn wait_for_watchdog_parent(
    parent_handle_value: isize,
    ready_handle_value: isize,
    armed: &dyn Fn() -> bool,
    discard_unmutated: &dyn Fn() -> Result<(), String>,
) -> Result<WatchdogWait, String> {
    use windows::Win32::Foundation::{
        CloseHandle, GetHandleInformation, HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows::Win32::System::Threading::{SetEvent, WaitForSingleObject};

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: this wrapper uniquely owns an inherited valid handle.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    let parent = OwnedHandle(HANDLE(parent_handle_value as _));
    let ready = OwnedHandle(HANDLE(ready_handle_value as _));
    if parent.0.is_invalid() || ready.0.is_invalid() {
        return Err("watchdog received an invalid inherited handle".to_string());
    }
    let mut parent_flags = 0;
    let mut ready_flags = 0;
    // SAFETY: inherited values are validated before any wait or signal operation.
    unsafe {
        GetHandleInformation(parent.0, &mut parent_flags)
            .map_err(|error| format!("validate inherited parent process handle: {error}"))?;
        GetHandleInformation(ready.0, &mut ready_flags)
            .map_err(|error| format!("validate inherited readiness event handle: {error}"))?;
    }
    // SAFETY: the validated parent handle grants synchronize access.
    if unsafe { WaitForSingleObject(parent.0, 0) } != WAIT_TIMEOUT {
        discard_unmutated()?;
        return Err(
            "watchdog parent exited before readiness; its unmutated journal is not replayed"
                .to_string(),
        );
    }
    // SAFETY: ready is a validated inherited event handle.
    unsafe { SetEvent(ready.0) }
        .map_err(|error| format!("signal recovery watchdog readiness: {error}"))?;
    drop(ready);
    loop {
        if !armed() {
            return Ok(WatchdogWait::Disarmed);
        }
        // SAFETY: parent is a validated synchronizable process handle.
        let wait = unsafe { WaitForSingleObject(parent.0, 500) };
        if wait == WAIT_OBJECT_0 {
            return Ok(WatchdogWait::ParentExited);
        }
        if wait == WAIT_FAILED {
            return Err(format!(
                "wait for watchdog parent process: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
}

pub(crate) fn remove_file(path: &Path, description: &str) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove {description} {path:?}: {error}")),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DisplayRecoveryJournal {
    pub version: u32,
    #[serde(default)]
    pub mutation_started: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deskside: Option<DesksideRecoveryEntry>,
    pub device_name: String,
    #[serde(default)]
    pub selected_path_index: usize,
    pub original_width: u32,
    pub original_height: u32,
    pub original_refresh_hz: u32,
    pub topology_paths_hex: String,
    pub topology_modes_hex: String,
    pub devmode_hex: String,
    pub nvapi: Option<crate::nvapi::RecoveryData>,
    #[serde(default)]
    pub nvapi_timings: Vec<crate::nvapi::TimingRecoveryData>,
    #[serde(default)]
    pub headless_nvapi_edids: Vec<crate::nvapi_headless::HeadlessEdidRecovery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_topology: Option<StableTopologySnapshot>,
    #[serde(default)]
    pub advanced_color: Vec<AdvancedColorRecoveryEntry>,
    #[serde(default)]
    pub advanced_color_only: bool,
    /// The session process that armed it ([`session_generation`]), which
    /// its crash watchdog alone may replay (#553). `None` in a journal an
    /// earlier Pier wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
}

impl DisplayRecoveryJournal {
    pub fn new(
        device_name: String,
        original_width: u32,
        original_height: u32,
        original_refresh_hz: u32,
        topology_paths: &[u8],
        topology_modes: &[u8],
        devmode: &[u8],
        nvapi: Option<crate::nvapi::RecoveryData>,
    ) -> Self {
        Self {
            version: JOURNAL_VERSION,
            mutation_started: false,
            deskside: None,
            device_name,
            selected_path_index: 0,
            original_width,
            original_height,
            original_refresh_hz,
            topology_paths_hex: encode_hex(topology_paths),
            topology_modes_hex: encode_hex(topology_modes),
            devmode_hex: encode_hex(devmode),
            nvapi,
            nvapi_timings: Vec::new(),
            headless_nvapi_edids: Vec::new(),
            stable_topology: None,
            advanced_color: Vec::new(),
            advanced_color_only: false,
            generation: Some(session_generation().to_string()),
        }
    }

    pub fn advanced_color_only(entries: Vec<AdvancedColorRecoveryEntry>) -> Self {
        Self {
            version: JOURNAL_VERSION,
            mutation_started: true,
            deskside: None,
            device_name: "advanced-color".to_string(),
            selected_path_index: 0,
            original_width: 0,
            original_height: 0,
            original_refresh_hz: 0,
            topology_paths_hex: String::new(),
            topology_modes_hex: String::new(),
            devmode_hex: String::new(),
            nvapi: None,
            nvapi_timings: Vec::new(),
            headless_nvapi_edids: Vec::new(),
            stable_topology: None,
            advanced_color: entries,
            advanced_color_only: true,
            generation: Some(session_generation().to_string()),
        }
    }

    pub fn topology_paths(&self) -> Result<Vec<u8>, String> {
        decode_hex(&self.topology_paths_hex)
    }

    pub fn topology_modes(&self) -> Result<Vec<u8>, String> {
        decode_hex(&self.topology_modes_hex)
    }

    pub fn devmode(&self) -> Result<Vec<u8>, String> {
        decode_hex(&self.devmode_hex)
    }

    pub fn with_deskside(mut self, deskside: Option<DesksideRecoveryEntry>) -> Self {
        self.deskside = deskside;
        self
    }

    pub fn with_stable_topology(mut self, topology: StableTopologySnapshot) -> Self {
        self.stable_topology = Some(topology);
        self
    }

    pub fn with_selected_path_index(mut self, selected_path_index: usize) -> Self {
        self.selected_path_index = selected_path_index;
        self
    }

    pub fn with_headless_nvapi_edids(
        mut self,
        entries: Vec<crate::nvapi_headless::HeadlessEdidRecovery>,
    ) -> Self {
        self.headless_nvapi_edids = entries;
        self
    }

    pub fn with_advanced_color(mut self, entries: Vec<AdvancedColorRecoveryEntry>) -> Self {
        self.advanced_color = entries;
        self
    }

    pub fn is_advanced_color_only(&self) -> bool {
        self.advanced_color_only && !self.advanced_color.is_empty()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct AdvancedColorRecoveryEntry {
    #[serde(default)]
    pub adapter_device_path: String,
    #[serde(default)]
    pub monitor_device_path: String,
    pub adapter_low: u32,
    pub adapter_high: i32,
    pub target_id: u32,
    pub original_hdr_enabled: bool,
    pub arcen_changed: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct StableOutputIdentity {
    pub adapter_stable_id: String,
    pub monitor_device_path: String,
    pub adapter_output_index: u32,
    pub output_technology: i32,
    pub connector_instance: u32,
    pub edid_manufacture_id: u16,
    pub edid_product_code_id: u16,
    #[serde(default)]
    pub edid_sha256: Option<String>,
    pub binding: StableOutputBackend,
}

impl StableOutputIdentity {
    pub fn nvapi_display_id(&self) -> Option<u32> {
        match self.binding {
            StableOutputBackend::Nvidia {
                nvapi_display_id, ..
            } => Some(nvapi_display_id),
            StableOutputBackend::WindowsNative => None,
        }
    }

    pub fn nvapi_output_binding(&self) -> Option<(u32, u32)> {
        match self.binding {
            StableOutputBackend::Nvidia {
                nvapi_output_id,
                nvapi_head,
                ..
            } => Some((nvapi_output_id, nvapi_head)),
            StableOutputBackend::WindowsNative => None,
        }
    }

    pub fn immutable_binding_matches(&self, current: &Self) -> bool {
        if !self
            .adapter_stable_id
            .eq_ignore_ascii_case(&current.adapter_stable_id)
            || self.adapter_output_index != current.adapter_output_index
            || self.output_technology != current.output_technology
            || self.connector_instance != current.connector_instance
        {
            return false;
        }
        match (&self.binding, &current.binding) {
            (
                StableOutputBackend::Nvidia {
                    nvapi_display_id: expected,
                    nvapi_output_id: expected_output,
                    nvapi_head: expected_head,
                },
                StableOutputBackend::Nvidia {
                    nvapi_display_id: actual,
                    nvapi_output_id: actual_output,
                    nvapi_head: actual_head,
                },
            ) => {
                expected == actual
                    && expected_output == actual_output
                    && expected_head == actual_head
            }
            (StableOutputBackend::WindowsNative, StableOutputBackend::WindowsNative) => {
                self.monitor_device_path
                    .eq_ignore_ascii_case(&current.monitor_device_path)
                    && self.edid_manufacture_id == current.edid_manufacture_id
                    && self.edid_product_code_id == current.edid_product_code_id
                    && self.edid_sha256 == current.edid_sha256
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StableOutputBackend {
    Nvidia {
        nvapi_display_id: u32,
        nvapi_output_id: u32,
        nvapi_head: u32,
    },
    WindowsNative,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct StableTopologySnapshot {
    pub paths: Vec<StableOutputIdentity>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DesksideRecoveryStage {
    Armed,
    Protected,
    Restoring,
    RestoreFailed,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DesksideRecoveryEntry {
    pub stage: DesksideRecoveryStage,
    pub input_fingerprint_sha256: [u8; 32],
    pub display_fingerprint_sha256: [u8; 32],
    pub physical_monitor_count: usize,
}

impl DesksideRecoveryEntry {
    pub fn armed(
        input_fingerprint_sha256: [u8; 32],
        display_fingerprint_sha256: [u8; 32],
        physical_monitor_count: usize,
    ) -> Self {
        Self {
            stage: DesksideRecoveryStage::Armed,
            input_fingerprint_sha256,
            display_fingerprint_sha256,
            physical_monitor_count,
        }
    }
}

/// Where the display recovery journal lives.
///
/// This journal is armed by the per-session agent, which runs under the
/// signed-in user's unelevated token, so it must sit in a directory that token
/// can create files in. The Arcen data root is not such a directory: it carries
/// a protected DACL with exactly SYSTEM and Administrators, so arming from the root failed every session with
///     create display recovery journal "...\display-recovery.tmp-<pid>":
///     Access is denied.
/// `recovery/` is no better; only the service writes there. The agent-writable
/// runtime directory is the one place both requirements hold.
pub fn default_path() -> PathBuf {
    // Tests only: the session agent's environment is the user's, so no
    // product path comes from it.
    if let Some(path) = cfg!(test)
        .then(|| std::env::var_os("ARCEN_DISPLAY_RECOVERY_JOURNAL"))
        .flatten()
    {
        return PathBuf::from(path);
    }
    crate::paths::agent_runtime_dir().join("display-recovery.json")
}

/// This process's journal generation: every display journal it arms carries
/// it, and so does the command line of every watchdog it starts, so a
/// watchdog tells its own session's journal from a later session's at the
/// same path (#553). Random, once per process.
pub(crate) fn session_generation() -> &'static str {
    static GENERATION: OnceLock<String> = OnceLock::new();
    GENERATION.get_or_init(|| {
        crate::eventlog::random_correlation_id()
            .as_str()
            .to_string()
    })
}

/// Whose journal is at `path` for a watchdog given `generation` (shared
/// [`arcen_outputs::display_authority::WatchedJournal`]). A journal that
/// exists but cannot be read is unproven: it may be a later session's, so
/// the watchdog keeps watching but never replays or removes it (#553). So
/// is every journal for a watchdog given no generation.
pub(crate) fn watched_journal(
    path: &Path,
    generation: Option<&str>,
) -> arcen_outputs::display_authority::WatchedJournal {
    use arcen_outputs::display_authority::{JournalFound, WatchedJournal};
    if !path.exists() {
        return WatchedJournal::Gone;
    }
    let found = match read(path) {
        Ok(journal) => {
            return WatchedJournal::judge(
                generation,
                JournalFound::Stamped(journal.generation.as_deref()),
            )
        }
        Err(_) if !path.exists() => JournalFound::Nothing,
        Err(_) => JournalFound::Unreadable,
    };
    WatchedJournal::judge(generation, found)
}

pub fn write_atomic(path: &Path, journal: &DisplayRecoveryJournal) -> Result<(), String> {
    if privileged_replay() {
        return Err("a privileged replay never writes an agent record".to_string());
    }
    let payload = serde_json::to_vec_pretty(journal)
        .map_err(|error| format!("serialize display recovery journal: {error}"))?;
    write_atomic_agent_record(
        path,
        &payload,
        MAX_JOURNAL_BYTES,
        "display recovery journal",
    )
}

/// The access rule of a record the session agent writes for the service to
/// replay (the display journal, the window record): its writer, the
/// service and administrators may change it; every other account may only
/// read it and remove it (the next account's agent sets a stranded record
/// aside), never change it in place. A record another account put there
/// instead is owned by that account, which the service refuses
/// ([`require_bound_writer`]). The directory itself lets every account
/// create files (`AgentWritableDirectory`), so the rule is set on the file.
#[cfg(windows)]
const AGENT_RECORD_SDDL: &str = "D:P(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x130089;;;AU)";

/// [`write_atomic_bytes`] for a record the session agent writes for the
/// service to replay: created with [`AGENT_RECORD_SDDL`], never with the
/// directory's inherited rule (#711 R4-01).
pub(crate) fn write_atomic_agent_record(
    path: &Path,
    payload: &[u8],
    max_bytes: u64,
    description: &str,
) -> Result<(), String> {
    #[cfg(windows)]
    let security = Some(AGENT_RECORD_SDDL);
    #[cfg(not(windows))]
    let security = None;
    write_atomic_bytes_with(path, payload, max_bytes, description, security)
}

pub(crate) fn write_atomic_bytes(
    path: &Path,
    payload: &[u8],
    max_bytes: u64,
    description: &str,
) -> Result<(), String> {
    write_atomic_bytes_with(path, payload, max_bytes, description, None)
}

fn create_new_file(path: &Path, security: Option<&str>) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    if let Some(sddl) = security {
        return platform_security::create_new(path, sddl);
    }
    let _ = security;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

fn write_atomic_bytes_with(
    path: &Path,
    payload: &[u8],
    max_bytes: u64,
    description: &str,
    security: Option<&str>,
) -> Result<(), String> {
    if payload.len() as u64 > max_bytes {
        return Err(format!("{description} exceeds {max_bytes} bytes"));
    }
    if let Some(parent) = path.parent() {
        reject_reparse_point(parent, description)?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create {description} directory {parent:?}: {error}"))?;
        reject_reparse_point(parent, description)?;
    }
    reject_reparse_point(path, description)?;
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    reject_reparse_point(&temporary, description)?;
    let write_result = (|| {
        let mut file = create_new_file(&temporary, security)
            .map_err(|error| format!("create {description} {temporary:?}: {error}"))?;
        file.write_all(payload)
            .map_err(|error| format!("write {description} {temporary:?}: {error}"))?;
        file.flush()
            .map_err(|error| format!("flush {description} {temporary:?}: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("sync {description} {temporary:?}: {error}"))?;
        std::fs::rename(&temporary, path)
            .map_err(|error| format!("publish {description} {path:?}: {error}"))?;
        sync_parent_directory(path, description)
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    write_result
}

fn sync_parent_directory(path: &Path, description: &str) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    match std::fs::File::open(parent).and_then(|directory| directory.sync_all()) {
        Ok(()) => Ok(()),
        Err(error)
            if cfg!(windows)
                && matches!(
                    error.raw_os_error(),
                    // Windows may reject FlushFileBuffers on a directory handle.
                    Some(1 | 5 | 6 | 87)
                ) =>
        {
            Ok(())
        }
        Err(error) => Err(format!(
            "sync parent directory for {description} {parent:?}: {error}"
        )),
    }
}

fn require_object_fields(
    value: &serde_json::Value,
    fields: &[&str],
    description: &str,
) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{description} is not an object"))?;
    for field in fields {
        if !object.contains_key(*field) {
            return Err(format!("{description} lacks required field `{field}`"));
        }
    }
    Ok(())
}

fn require_v4_authority(value: &serde_json::Value) -> Result<(), String> {
    require_object_fields(
        value,
        &[
            "version",
            "mutation_started",
            "device_name",
            "selected_path_index",
            "original_width",
            "original_height",
            "original_refresh_hz",
            "topology_paths_hex",
            "topology_modes_hex",
            "devmode_hex",
            "nvapi",
            "stable_topology",
        ],
        "display recovery journal v4",
    )?;
    let stable = value
        .get("stable_topology")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "display recovery journal v4 stable topology is absent".to_string())?;
    let paths = stable
        .get("paths")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "display recovery journal v4 stable topology lacks paths".to_string())?;
    for (index, identity) in paths.iter().enumerate() {
        require_object_fields(
            identity,
            &[
                "adapter_stable_id",
                "monitor_device_path",
                "adapter_output_index",
                "output_technology",
                "connector_instance",
                "edid_manufacture_id",
                "edid_product_code_id",
                "edid_sha256",
                "binding",
            ],
            &format!("display recovery journal v4 stable path {index}"),
        )?;
        let binding = identity.get("binding").ok_or_else(|| {
            format!("display recovery journal v4 stable path {index} lacks binding")
        })?;
        require_object_fields(
            binding,
            &["kind"],
            &format!("display recovery journal v4 stable path {index} binding"),
        )?;
        match binding.get("kind").and_then(serde_json::Value::as_str) {
            Some("nvidia") => require_object_fields(
                binding,
                &["nvapi_display_id", "nvapi_output_id", "nvapi_head"],
                &format!("display recovery journal v4 stable path {index} NVIDIA binding"),
            )?,
            Some("windows_native") => {}
            _ => {
                return Err(format!(
                    "display recovery journal v4 stable path {index} has unknown backend binding"
                ));
            }
        }
    }
    if let Some(nvapi) = value.get("nvapi").filter(|value| !value.is_null()) {
        require_object_fields(
            nvapi,
            &[
                "device_name",
                "adapter_luid",
                "original_edid",
                "original_config",
                "display_id",
                "width",
                "height",
                "refresh_hz",
                "ownership",
                "custom",
                "custom_snapshot_complete",
                "pre_existing_custom",
                "cleanup_stage",
                "edid_write_stage",
                "intended_edid_sha256",
            ],
            "display recovery journal v4 NVAPI authority",
        )?;
    }
    Ok(())
}

fn require_v5_authority(value: &serde_json::Value) -> Result<(), String> {
    require_v4_authority(value)?;
    require_object_fields(
        value,
        &["headless_nvapi_edids"],
        "display recovery journal v5",
    )
}

fn require_v6_authority(value: &serde_json::Value) -> Result<(), String> {
    if value
        .get("advanced_color_only")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        require_object_fields(
            value,
            &[
                "version",
                "mutation_started",
                "device_name",
                "advanced_color",
                "advanced_color_only",
            ],
            "display recovery journal v6 Advanced Color-only",
        )?;
        return Ok(());
    }
    require_v5_authority(value)?;
    require_object_fields(
        value,
        &["advanced_color", "advanced_color_only"],
        "display recovery journal v6",
    )
}

fn require_v7_authority(value: &serde_json::Value) -> Result<(), String> {
    require_v6_authority(value)?;
    if value
        .get("advanced_color_only")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return Ok(());
    }
    require_object_fields(value, &["nvapi_timings"], "display recovery journal v7")
}

pub fn read(path: &Path) -> Result<DisplayRecoveryJournal, String> {
    read_in(path, PRIVILEGED_REPLAY.get())
}

fn read_in(
    path: &Path,
    replay: Option<&PrivilegedReplay>,
) -> Result<DisplayRecoveryJournal, String> {
    reject_reparse_point(path, "display recovery journal")?;
    let payload =
        read_agent_record_in(path, MAX_JOURNAL_BYTES, "display recovery journal", replay)?
            .ok_or_else(|| format!("stat display recovery journal {path:?}: not found"))?;
    let value: serde_json::Value = serde_json::from_slice(&payload)
        .map_err(|error| format!("parse display recovery journal {path:?}: {error}"))?;
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "display recovery journal lacks a numeric version".to_string())?;
    if version == JOURNAL_VERSION as u64 {
        require_v7_authority(&value)?;
    } else if version == 6 {
        require_v6_authority(&value)?;
    } else if version == 5 {
        require_v5_authority(&value)?;
    } else if version == 4 {
        require_v4_authority(&value)?;
    }
    let journal: DisplayRecoveryJournal = serde_json::from_value(value)
        .map_err(|error| format!("parse display recovery journal {path:?}: {error}"))?;
    if !(MIN_SUPPORTED_JOURNAL_VERSION..=JOURNAL_VERSION).contains(&journal.version) {
        return Err(format!(
            "display recovery journal version {} is unsupported",
            journal.version
        ));
    }
    if journal.device_name.is_empty() || journal.device_name.len() > 128 {
        return Err("display recovery journal has an invalid device name".to_string());
    }
    if let Some(deskside) = journal.deskside.as_ref() {
        if !(1..=16).contains(&deskside.physical_monitor_count)
            || deskside.input_fingerprint_sha256 == [0; 32]
            || deskside.display_fingerprint_sha256 == [0; 32]
        {
            return Err("display recovery journal has invalid deskside metadata".to_string());
        }
    }
    if journal.is_advanced_color_only() {
        if journal.device_name != "advanced-color"
            || journal.original_width != 0
            || journal.original_height != 0
            || journal.original_refresh_hz != 0
            || !journal.topology_paths()?.is_empty()
            || !journal.topology_modes()?.is_empty()
            || !journal.devmode()?.is_empty()
            || journal.stable_topology.is_some()
            || journal.nvapi.is_some()
            || !journal.nvapi_timings.is_empty()
            || !journal.headless_nvapi_edids.is_empty()
        {
            return Err(
                "Advanced Color-only display recovery journal carries topology state".to_string(),
            );
        }
    } else if journal.version >= 4 {
        if journal.topology_paths()?.is_empty()
            || journal.topology_modes()?.is_empty()
            || journal.devmode()?.is_empty()
        {
            return Err("display recovery journal v4 has empty topology authority".to_string());
        }
        let stable = journal.stable_topology.as_ref().ok_or_else(|| {
            "display recovery journal v4 lacks stable topology identities".to_string()
        })?;
        if stable.paths.is_empty() || stable.paths.len() > 128 {
            return Err("display recovery journal has invalid stable path count".to_string());
        }
        if journal.selected_path_index >= stable.paths.len() {
            return Err(
                "display recovery journal selected binding is outside stable topology".to_string(),
            );
        }
        let mut identities = std::collections::BTreeSet::new();
        let mut nvapi_ids = std::collections::BTreeSet::new();
        for identity in &stable.paths {
            if identity.adapter_stable_id.is_empty()
                || identity.adapter_stable_id.len() > 1024
                || identity.monitor_device_path.is_empty()
                || identity.monitor_device_path.len() > 1024
                || identity.edid_sha256.as_ref().is_some_and(|hash| {
                    hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                || !identities.insert((
                    identity.adapter_stable_id.to_ascii_lowercase(),
                    identity.monitor_device_path.to_ascii_lowercase(),
                ))
            {
                return Err(
                    "display recovery journal has invalid or duplicate stable output identity"
                        .to_string(),
                );
            }
            if identity
                .nvapi_display_id()
                .is_some_and(|display_id| !nvapi_ids.insert(display_id))
            {
                return Err(
                    "display recovery journal repeats a stable NVAPI display identity".to_string(),
                );
            }
            if let StableOutputBackend::Nvidia {
                nvapi_output_id,
                nvapi_head,
                ..
            } = identity.binding
            {
                if nvapi_output_id.count_ones() != 1
                    || nvapi_output_id.trailing_zeros() != nvapi_head
                {
                    return Err(
                        "display recovery journal has invalid NVAPI output/head binding"
                            .to_string(),
                    );
                }
            }
        }
        if journal.version >= 5 {
            if journal.headless_nvapi_edids.len() > arcen_media::MAX_MULTI_MONITOR_COUNT {
                return Err(
                    "display recovery journal has too many headless EDID entries".to_string(),
                );
            }
            let mut displays = std::collections::BTreeSet::new();
            let mut outputs = Vec::new();
            for entry in &journal.headless_nvapi_edids {
                entry.validate()?;
                if !displays.insert(entry.display_id)
                    || outputs.contains(&(entry.adapter_luid, entry.output_id))
                {
                    return Err(
                        "display recovery journal repeats a headless EDID output".to_string()
                    );
                }
                outputs.push((entry.adapter_luid, entry.output_id));
            }
        }
        // NVAPI recovery state describes the ONE display this journal mutates,
        // so it must be correlated with the selected path, never with the
        // topology as a whole. Asking whether *any* path is NVIDIA rejected
        // every legitimate journal on a machine that has an NVIDIA adapter
        // attached but mutates a display on a different one. A VM with two
        // NVIDIA GRID adapters and a Microsoft Basic Display Adapter driving
        // the console is exactly that shape: the selected display is
        // Windows-native and correctly has no NVAPI state, yet the GRID
        // adapters made `any` true and refused every session.
        //
        // Standalone NVAPI state must match the selected path. A full stable
        // topology can recover an NVIDIA-selected multi-output journal without
        // standalone NVAPI state because each path already carries its exact
        // immutable NVIDIA binding.
        let selected = &stable.paths[journal.selected_path_index];
        match journal.nvapi.as_ref() {
            Some(nvapi)
                if selected.nvapi_display_id().is_none()
                    || selected.nvapi_display_id() != nvapi.display_id =>
            {
                return Err(
                    "display recovery journal selected binding does not match NVAPI authority"
                        .to_string(),
                );
            }
            _ => {}
        }
    }
    if journal.advanced_color.len() > arcen_media::MAX_MULTI_MONITOR_COUNT {
        return Err("display recovery journal has too many Advanced Color entries".to_string());
    }
    let mut advanced_color_targets = std::collections::BTreeSet::new();
    for entry in &journal.advanced_color {
        if !advanced_color_targets.insert((entry.adapter_low, entry.adapter_high, entry.target_id))
        {
            return Err("display recovery journal repeats an Advanced Color target".to_string());
        }
        if entry.adapter_device_path.is_empty() || entry.monitor_device_path.is_empty() {
            return Err(
                "display recovery journal Advanced Color entry lacks stable target identity"
                    .to_string(),
            );
        }
        if !entry.arcen_changed {
            return Err(
                "display recovery journal Advanced Color entry was not changed by Arcen"
                    .to_string(),
            );
        }
    }
    if journal.is_advanced_color_only() {
        validate_nvapi_timing_entries(&journal.nvapi_timings)?;
        return Ok(journal);
    }
    if journal.original_width == 0
        || journal.original_height == 0
        || journal.original_width > 16_384
        || journal.original_height > 8_640
        || journal.original_refresh_hz > 1_000
    {
        return Err("display recovery journal has invalid original geometry".to_string());
    }
    if let Some(nvapi) = journal.nvapi.as_ref() {
        if nvapi.display_id.is_none() {
            return Err(
                "display recovery journal NVAPI state lacks authoritative display id".to_string(),
            );
        }
        if nvapi.device_name != journal.device_name {
            return Err("display recovery journal NVAPI device does not match".to_string());
        }
        if nvapi.width == 0
            || nvapi.height == 0
            || nvapi.width > 16_384
            || nvapi.height > 8_640
            || nvapi.refresh_hz == 0
            || nvapi.refresh_hz > 1_000
        {
            return Err("display recovery journal has invalid NVAPI geometry".to_string());
        }
        if nvapi
            .original_edid
            .as_ref()
            .is_some_and(|edid| edid.len() > 256)
        {
            return Err("display recovery journal NVAPI EDID exceeds 256 bytes".to_string());
        }
        if nvapi.original_config.paths.is_empty() || nvapi.original_config.paths.len() > 128 {
            return Err("display recovery journal has invalid NVAPI path count".to_string());
        }
        crate::nvapi::validate_display_config(&nvapi.original_config)
            .map_err(|error| format!("display recovery journal NVAPI topology: {error}"))?;
        if nvapi
            .original_config
            .paths
            .iter()
            .any(|path| path.targets.len() > 64)
        {
            return Err("display recovery journal NVAPI target count exceeds limit".to_string());
        }
        if nvapi
            .custom
            .as_ref()
            .is_some_and(|custom| !custom.is_valid())
            || nvapi
                .pre_existing_custom
                .iter()
                .any(|custom| !custom.is_valid())
            || nvapi.pre_existing_custom.len() > 64
        {
            return Err("display recovery journal has invalid custom timing state".to_string());
        }
        match (
            nvapi.edid_write_stage,
            nvapi.intended_edid_sha256.as_deref(),
        ) {
            (crate::nvapi::EdidWriteStage::None, None) => {}
            (
                crate::nvapi::EdidWriteStage::Attempted | crate::nvapi::EdidWriteStage::Verified,
                Some(hash),
            ) if hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) => {
                let display_id = nvapi.display_id.ok_or_else(|| {
                    "EDID write checkpoint lacks authoritative NVAPI display id".to_string()
                })?;
                let bound = journal.stable_topology.as_ref().is_some_and(|topology| {
                    topology
                        .paths
                        .iter()
                        .any(|identity| identity.nvapi_display_id() == Some(display_id))
                });
                if !bound {
                    return Err(
                        "EDID write checkpoint lacks immutable stable output binding".to_string(),
                    );
                }
            }
            _ => {
                return Err(
                    "display recovery journal has invalid EDID write checkpoint".to_string()
                );
            }
        }
        if !matches!(
            nvapi.ownership,
            crate::nvapi::TimingOwnership::NotTried
                | crate::nvapi::TimingOwnership::CleanupComplete
        ) && nvapi.custom.is_none()
        {
            return Err(
                "display recovery journal claims custom timing ownership without timing data"
                    .to_string(),
            );
        }
    }
    validate_nvapi_timing_entries(&journal.nvapi_timings)?;
    Ok(journal)
}

fn validate_nvapi_timing_entries(
    entries: &[crate::nvapi::TimingRecoveryData],
) -> Result<(), String> {
    if entries.len() > arcen_media::MAX_MULTI_MONITOR_COUNT {
        return Err("display recovery journal has too many NVAPI timing entries".to_string());
    }
    let mut keys = std::collections::BTreeSet::new();
    for entry in entries {
        if entry.device_name.is_empty()
            || entry.device_name.len() > 128
            || entry.display_id == 0
            || entry.width == 0
            || entry.height == 0
            || entry.width > 16_384
            || entry.height > 8_640
            || entry.refresh_hz == 0
            || entry.refresh_hz > 1_000
            || !keys.insert((entry.adapter_luid, entry.display_id))
        {
            return Err(
                "display recovery journal has invalid or duplicate NVAPI timing entry".to_string(),
            );
        }
        if entry
            .custom
            .as_ref()
            .is_some_and(|custom| !custom.is_valid())
            || entry
                .pre_existing_custom
                .iter()
                .any(|custom| !custom.is_valid())
            || entry.pre_existing_custom.len() > 64
        {
            return Err("display recovery journal has invalid NVAPI timing state".to_string());
        }
        if !matches!(
            entry.ownership,
            crate::nvapi::TimingOwnership::NotTried
                | crate::nvapi::TimingOwnership::CleanupComplete
        ) && entry.custom.is_none()
        {
            return Err(
                "display recovery journal claims NVAPI timing ownership without timing data"
                    .to_string(),
            );
        }
    }
    Ok(())
}

pub fn remove(path: &Path) -> Result<(), String> {
    remove_agent_record(path, "display recovery journal")
}

/// In a privileged replay, which never rewrites the journal: whether this
/// process has restored its Advanced Color entries, so a journal whose
/// topology is restored too is removed rather than kept for them.
static PRIVILEGED_ADVANCED_COLOR_RESTORED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn remove_preserving_advanced_color(path: &Path) -> Result<(), String> {
    remove_preserving_advanced_color_in(
        path,
        PRIVILEGED_REPLAY.get(),
        PRIVILEGED_ADVANCED_COLOR_RESTORED.load(std::sync::atomic::Ordering::Acquire),
    )
}

fn remove_preserving_advanced_color_in(
    path: &Path,
    replay: Option<&PrivilegedReplay>,
    advanced_color_restored: bool,
) -> Result<(), String> {
    let privileged = replay.is_some();
    match read_in(path, replay) {
        Ok(journal) => match journal_preserving_advanced_color(journal) {
            // Its Advanced Color is restored as well: nothing is left to do,
            // and the journal goes, through the verified handle.
            Some(_) if privileged && advanced_color_restored => {
                remove_agent_record_in(path, "display recovery journal", true)
            }
            // A privileged replay never rewrites an agent record: one whose
            // Advanced Color is still outstanding is kept as it is for its
            // own account's next session.
            Some(_) if privileged => Ok(()),
            Some(journal) => write_atomic(path, &journal),
            None => remove_agent_record_in(path, "display recovery journal", privileged),
        },
        // A journal the service refused (or could not read) is left alone.
        Err(error) if privileged => Err(error),
        Err(_) => remove(path),
    }
}

fn journal_preserving_advanced_color(
    journal: DisplayRecoveryJournal,
) -> Option<DisplayRecoveryJournal> {
    if journal.advanced_color.is_empty() {
        None
    } else {
        // Still the journal of the session that armed it.
        let mut preserved = DisplayRecoveryJournal::advanced_color_only(journal.advanced_color);
        preserved.generation = journal.generation;
        Some(preserved)
    }
}

pub fn clear_advanced_color_entries(path: &Path) -> Result<(), String> {
    let journal = read(path)?;
    match journal_after_clearing_advanced_color(journal) {
        Some(_) if privileged_replay() => {
            // Not written back: remembered for this replay's final removal.
            PRIVILEGED_ADVANCED_COLOR_RESTORED.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        }
        Some(journal) => write_atomic(path, &journal),
        None => remove(path),
    }
}

fn journal_after_clearing_advanced_color(
    mut journal: DisplayRecoveryJournal,
) -> Option<DisplayRecoveryJournal> {
    if journal.advanced_color.is_empty() {
        return Some(journal);
    }
    journal.advanced_color.clear();
    if journal.advanced_color_only {
        None
    } else {
        Some(journal)
    }
}

pub fn upgrade_legacy_stable_topology(
    path: &Path,
    topology: StableTopologySnapshot,
    selected_path_index: usize,
) -> Result<(), String> {
    let mut journal = legacy_windows_migration_evidence(path)?;
    if journal.version >= JOURNAL_VERSION {
        return Err("display recovery journal is already current".to_string());
    }
    if journal.stable_topology.is_some() {
        return Err("legacy display recovery journal unexpectedly has stable topology".to_string());
    }
    journal.version = JOURNAL_VERSION;
    journal.selected_path_index = selected_path_index;
    journal.stable_topology = Some(topology);
    write_atomic(path, &journal)
}

pub fn legacy_windows_migration_evidence(path: &Path) -> Result<DisplayRecoveryJournal, String> {
    reject_reparse_point(path, "display recovery journal")?;
    let payload = std::fs::read(path)
        .map_err(|error| format!("read legacy display recovery journal {path:?}: {error}"))?;
    let value: serde_json::Value = serde_json::from_slice(&payload)
        .map_err(|error| format!("parse legacy display recovery journal {path:?}: {error}"))?;
    validate_legacy_windows_migration_value(&value)?;
    read(path)
}

fn validate_legacy_windows_migration_value(value: &serde_json::Value) -> Result<(), String> {
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "legacy display recovery journal lacks a numeric version".to_string())?;
    if !(MIN_SUPPORTED_JOURNAL_VERSION as u64..JOURNAL_VERSION as u64).contains(&version) {
        return Err("display recovery journal is not a migratable v1-v3 journal".to_string());
    }
    if value
        .get("mutation_started")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return Err(
            "legacy journal lacks explicit durable mutation-started evidence; preserve it for manual recovery"
                .to_string(),
        );
    }
    match value.as_object().and_then(|object| object.get("nvapi")) {
        Some(value) if value.is_null() => {}
        Some(_) => {
            return Err(
                "legacy NVIDIA journal lacks trustworthy EDID-attempt/original ownership evidence; preserve it for manual recovery"
                    .to_string(),
            )
        }
        None => {
            return Err(
                "legacy journal lacks explicit backend/EDID ownership evidence; preserve it for manual recovery"
                    .to_string(),
            )
        }
    }
    Ok(())
}

pub fn mark_mutation_started(path: &Path) -> Result<(), String> {
    let mut journal = read(path)?;
    if !journal.mutation_started {
        journal.mutation_started = true;
        write_atomic(path, &journal)?;
    }
    Ok(())
}

pub fn mark_deskside_stage(path: &Path, next: DesksideRecoveryStage) -> Result<(), String> {
    let mut journal = read(path)?;
    let deskside = journal
        .deskside
        .as_mut()
        .ok_or_else(|| "display recovery journal has no deskside metadata".to_string())?;
    let valid = deskside.stage == next
        || matches!(
            (deskside.stage, next),
            (
                DesksideRecoveryStage::Armed,
                DesksideRecoveryStage::Protected
            ) | (
                DesksideRecoveryStage::Protected,
                DesksideRecoveryStage::Restoring
            ) | (
                DesksideRecoveryStage::Restoring,
                DesksideRecoveryStage::RestoreFailed
            )
        );
    if !valid {
        return Err(format!(
            "invalid deskside recovery transition {:?} -> {next:?}",
            deskside.stage
        ));
    }
    deskside.stage = next;
    write_atomic(path, &journal)
}

/// What a LocalSystem replay (`restore-display --console`) may trust: the
/// account the broker bound the journal to, and the account whose session
/// the replay acts in (`None`: the sign-in screen).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrivilegedReplay {
    pub(crate) bound_account: Option<String>,
    pub(crate) console_account: Option<String>,
}

static PRIVILEGED_REPLAY: OnceLock<PrivilegedReplay> = OnceLock::new();

/// From now on, in this process, every agent record read
/// ([`read_agent_record`]: the display journal, the window record) must pass
/// the shared `record_replay` rule. Set once by a privileged replay before
/// it reads anything (#711 R4-01).
pub(crate) fn require_bound_writer(replay: PrivilegedReplay) {
    let _ = PRIVILEGED_REPLAY.set(replay);
}

/// Reads an agent record (`Ok(None)`: there is none) from one open handle,
/// so a privileged replay checks exactly the bytes it applies: whose the file
/// is and who may change it are read from the same handle as its contents.
pub(crate) fn read_agent_record(
    path: &Path,
    max_bytes: u64,
    description: &str,
) -> Result<Option<Vec<u8>>, String> {
    read_agent_record_in(path, max_bytes, description, PRIVILEGED_REPLAY.get())
}

/// [`read_agent_record`] for an explicit replay context. In a privileged
/// replay the file is opened without following a reparse point, must be the
/// one file at exactly `path` with no reparse point on the way
/// (`open_verified`), and must pass the shared rule.
pub(crate) fn read_agent_record_in(
    path: &Path,
    max_bytes: u64,
    description: &str,
    replay: Option<&PrivilegedReplay>,
) -> Result<Option<Vec<u8>>, String> {
    let opened = match replay {
        Some(_) => open_verified(path, false),
        None => std::fs::File::open(path),
    };
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("open {description} {path:?}: {error}")),
    };
    let length = file
        .metadata()
        .map_err(|error| format!("stat {description} {path:?}: {error}"))?
        .len();
    if length > max_bytes {
        return Err(format!(
            "{description} is {length} bytes; limit is {max_bytes}"
        ));
    }
    if let Some(replay) = replay {
        authorize_privileged_read(&file, replay).map_err(|refusal| {
            format!("{description} {path:?} refused for the service: {refusal}")
        })?;
    }
    let mut payload = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut payload)
        .map_err(|error| format!("read {description} {path:?}: {error}"))?;
    if payload.len() as u64 > max_bytes {
        return Err(format!("{description} exceeds {max_bytes} bytes"));
    }
    Ok(Some(payload))
}

/// Removes an agent record. In a privileged replay (`restore-display
/// --console`) nothing is removed by path: the file is opened as
/// [`read_agent_record_in`] opens it, verified, and deleted through that
/// handle, so a directory swapped for a junction meanwhile is refused and
/// nothing outside it is touched.
pub(crate) fn remove_agent_record(path: &Path, description: &str) -> Result<(), String> {
    remove_agent_record_in(path, description, PRIVILEGED_REPLAY.get().is_some())
}

pub(crate) fn remove_agent_record_in(
    path: &Path,
    description: &str,
    privileged: bool,
) -> Result<(), String> {
    if !privileged {
        return remove_file(path, description);
    }
    match open_verified(path, true) {
        Ok(file) => delete_by_handle(&file)
            .map_err(|error| format!("remove {description} {path:?}: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove {description} {path:?}: {error}")),
    }
}

/// Whether this process is a privileged replay: it never rewrites an agent
/// record, and never removes one it refused.
fn privileged_replay() -> bool {
    PRIVILEGED_REPLAY.get().is_some()
}

#[cfg(windows)]
fn open_verified(path: &Path, delete: bool) -> std::io::Result<std::fs::File> {
    platform_security::open_verified(path, delete)
}

#[cfg(not(windows))]
fn open_verified(path: &Path, _delete: bool) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

#[cfg(windows)]
fn delete_by_handle(file: &std::fs::File) -> Result<(), String> {
    platform_security::delete_by_handle(file)
}

#[cfg(not(windows))]
fn delete_by_handle(_file: &std::fs::File) -> Result<(), String> {
    Err("a privileged replay exists only on Windows".to_string())
}

#[cfg(windows)]
fn authorize_privileged_read(
    file: &std::fs::File,
    replay: &PrivilegedReplay,
) -> Result<(), String> {
    use arcen_outputs::display_lease::{record_replay, RecordReplayFacts};
    let security = platform_security::file_security(file)?;
    record_replay(&RecordReplayFacts {
        bound_account: replay.bound_account.as_deref(),
        writer: security.writer(),
        others_may_write: security.others_may_write,
        console_account: replay.console_account.as_deref(),
    })
    .map_err(|refusal| refusal.token().to_string())
}

#[cfg(not(windows))]
fn authorize_privileged_read(
    _file: &std::fs::File,
    _replay: &PrivilegedReplay,
) -> Result<(), String> {
    Ok(())
}

/// Where the broker records whose session agent may write the display
/// journal: beside the service's other recovery records, which only the
/// service can write.
pub(crate) fn journal_binding_path() -> PathBuf {
    crate::paths::recovery_dir().join("display-journal.owner")
}

const MAX_BINDING_BYTES: u64 = 256;

fn is_account_sid(text: &str) -> bool {
    text.len() <= 184
        && text.starts_with("S-1-")
        && text[4..]
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Binds the display journal to `sid`, the account whose session agent
/// the broker is about to start: only that account's journal (or the
/// service's own) is replayed by the service (#711 R4-01).
pub(crate) fn bind_journal_to(sid: &str) -> Result<(), String> {
    if !is_account_sid(sid) {
        return Err(format!("{sid:?} is not an account SID"));
    }
    write_atomic_bytes(
        &journal_binding_path(),
        sid.as_bytes(),
        MAX_BINDING_BYTES,
        "display journal binding",
    )
}

/// The account the display journal is bound to, if the broker bound one.
pub(crate) fn journal_bound_account() -> Option<String> {
    let path = journal_binding_path();
    reject_reparse_point(&path, "display journal binding").ok()?;
    let bytes = std::fs::read(&path).ok()?;
    if bytes.len() as u64 > MAX_BINDING_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let sid = text.trim();
    is_account_sid(sid).then(|| sid.to_owned())
}

#[cfg(windows)]
mod platform_security {
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
    use std::path::Path;

    use arcen_outputs::display_lease::RecordWriter;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{LocalFree, GENERIC_WRITE, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        GetAce, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
    };

    const SID_SYSTEM: &str = "S-1-5-18";
    const SID_ADMINISTRATORS: &str = "S-1-5-32-544";
    const SID_OWNER_RIGHTS: &str = "S-1-3-4";
    const SID_CREATOR_OWNER: &str = "S-1-3-0";
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    /// Rights that change a file's contents or who may: write data, append,
    /// extended attributes, attributes, WRITE_DAC, WRITE_OWNER, GENERIC_WRITE,
    /// GENERIC_ALL. DELETE is not among them: a file put in a removed one's
    /// place has a new owner.
    const WRITE_RIGHTS: u32 =
        0x2 | 0x4 | 0x10 | 0x100 | 0x0004_0000 | 0x0008_0000 | 0x4000_0000 | 0x1000_0000;

    #[cfg(test)]
    pub(super) fn process_user_sid_for_tests() -> String {
        process_user_sid().expect("process user")
    }

    /// This process's own account (its token's user), for a file's owner.
    fn process_user_sid() -> std::io::Result<String> {
        use windows::Win32::Security::TOKEN_QUERY;
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        let mut token = HANDLE::default();
        // SAFETY: this process's pseudo-handle; `token` is closed below.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(std::io::Error::other)?;
        let sid = crate::auth::token_string_sid(token);
        // SAFETY: the token opened above, closed once.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(token);
        }
        sid.map_err(std::io::Error::other)
    }

    /// Creates `path` (it must not exist) with the access rule `sddl`, owned
    /// by this process's own account: an elevated agent's default owner is
    /// Administrators, which the service refuses as a record's writer.
    pub(super) fn create_new(path: &Path, sddl: &str) -> std::io::Result<std::fs::File> {
        let sddl = format!("O:{}{sddl}", process_user_sid()?);
        let sddl: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: a NUL-terminated SDDL string; the descriptor is freed below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(std::io::Error::other)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let wide: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(path.as_os_str())
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: a NUL-terminated path; the descriptor lives for the call;
        // no other process may open the new file for writing meanwhile.
        let created = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_DELETE,
                Some(&attributes),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                HANDLE::default(),
            )
        };
        // SAFETY: allocated by the conversion above, freed once.
        unsafe {
            let _ = LocalFree(HLOCAL(descriptor.0));
        }
        let handle = created.map_err(std::io::Error::other)?;
        // SAFETY: a new handle owned from here by the File.
        Ok(unsafe { std::fs::File::from_raw_handle(handle.0) })
    }

    /// Opens the file at `path` for a privileged replay: never through a
    /// reparse point, sharing only reads, and only when it is one plain file
    /// (no reparse point, one link) whose final path is `path` itself, so no
    /// directory on the way is a junction or link.
    pub(super) fn open_verified(path: &Path, delete: bool) -> std::io::Result<std::fs::File> {
        use windows::Win32::Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_READ,
        };
        use windows::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, GetFinalPathNameByHandleW, BY_HANDLE_FILE_INFORMATION,
            DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED, OPEN_EXISTING, READ_CONTROL,
        };
        let refuse = |why: String| std::io::Error::new(std::io::ErrorKind::PermissionDenied, why);
        if !path.is_absolute() {
            return Err(refuse(format!("{path:?} is not an absolute path")));
        }
        let wide: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(path.as_os_str())
            .chain(std::iter::once(0))
            .collect();
        let mut access = GENERIC_READ.0 | READ_CONTROL.0;
        if delete {
            access |= DELETE.0;
        }
        // SAFETY: a NUL-terminated path; the handle is owned below.
        let opened = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                access,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                HANDLE::default(),
            )
        };
        let handle = match opened {
            Ok(handle) => handle,
            Err(error)
                if error.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                    || error.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
            {
                return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
            }
            Err(error) => return Err(std::io::Error::other(error)),
        };
        // SAFETY: a new handle owned from here by the File.
        let file = unsafe { std::fs::File::from_raw_handle(handle.0) };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: a live handle; `info` is a valid out-parameter.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
            .map_err(std::io::Error::other)?;
        if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0)
            != 0
        {
            return Err(refuse(format!(
                "{path:?} is a reparse point or a directory"
            )));
        }
        if info.nNumberOfLinks != 1 {
            return Err(refuse(format!(
                "{path:?} has {} links",
                info.nNumberOfLinks
            )));
        }
        let mut buffer = vec![0u16; 1024];
        // SAFETY: a live handle; the buffer's length is passed.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(file.as_raw_handle()),
                &mut buffer,
                FILE_NAME_NORMALIZED,
            )
        } as usize;
        if length == 0 || length >= buffer.len() {
            return Err(refuse(format!(
                "the final path of {path:?} could not be read"
            )));
        }
        let final_path = String::from_utf16_lossy(&buffer[..length]);
        let plain = |text: &str| -> String {
            text.strip_prefix(r"\\?\")
                .unwrap_or(text)
                .trim_end_matches('\\')
                .to_ascii_lowercase()
        };
        if plain(&final_path) != plain(&path.to_string_lossy()) {
            return Err(refuse(format!(
                "{path:?} resolves to {final_path:?}: a junction or link on the way"
            )));
        }
        Ok(file)
    }

    /// Deletes the file `file` was opened on (with DELETE access), whatever
    /// its path names now.
    pub(super) fn delete_by_handle(file: &std::fs::File) -> Result<(), String> {
        use windows::Win32::Storage::FileSystem::{
            FileDispositionInfo, SetFileInformationByHandle, FILE_DISPOSITION_INFO,
        };
        let disposition = FILE_DISPOSITION_INFO {
            DeleteFile: windows::Win32::Foundation::BOOLEAN(1),
        };
        // SAFETY: a live handle opened with DELETE; the structure and its
        // size are passed together.
        unsafe {
            SetFileInformationByHandle(
                HANDLE(file.as_raw_handle()),
                FileDispositionInfo,
                std::ptr::addr_of!(disposition).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        }
        .map_err(|error| format!("delete by handle: {error}"))
    }

    /// Whose a file is, and whether anyone else may change it.
    pub(super) struct FileSecurity {
        owner: String,
        pub(super) others_may_write: bool,
    }

    impl FileSecurity {
        pub(super) fn writer(&self) -> RecordWriter<'_> {
            if self.owner == SID_SYSTEM || self.owner == SID_ADMINISTRATORS {
                RecordWriter::Service
            } else {
                RecordWriter::Account(&self.owner)
            }
        }
    }

    fn sid_string(sid: PSID) -> Result<String, String> {
        let mut text = PWSTR::null();
        // SAFETY: a valid SID from the descriptor; the string is freed below.
        unsafe { ConvertSidToStringSidW(sid, &mut text) }
            .map_err(|error| format!("ConvertSidToStringSidW: {error}"))?;
        // SAFETY: a NUL-terminated string Windows allocated.
        let value = unsafe { text.to_string() }.map_err(|error| error.to_string());
        // SAFETY: allocated by ConvertSidToStringSidW, freed once.
        unsafe {
            let _ = LocalFree(HLOCAL(text.0.cast()));
        }
        value
    }

    /// The owner and access rule of the open `file`.
    pub(super) fn file_security(file: &std::fs::File) -> Result<FileSecurity, String> {
        let mut owner = PSID::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: a live handle; the out-parameters point into `descriptor`,
        // freed below.
        let status = unsafe {
            GetSecurityInfo(
                HANDLE(file.as_raw_handle()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                Some(&mut dacl),
                None,
                Some(&mut descriptor),
            )
        };
        let result = (|| {
            status
                .ok()
                .map_err(|error| format!("GetSecurityInfo: {error}"))?;
            let owner = sid_string(owner)?;
            // A missing access rule lets everyone in.
            let mut others_may_write = dacl.is_null();
            if !dacl.is_null() {
                // SAFETY: a valid ACL inside the descriptor.
                let count = u32::from(unsafe { (*dacl).AceCount });
                for index in 0..count {
                    let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
                    // SAFETY: index is below the ACL's count.
                    unsafe { GetAce(dacl, index, &mut ace) }
                        .map_err(|error| format!("GetAce: {error}"))?;
                    // SAFETY: every ACE starts with a header.
                    let header = unsafe { &*(ace as *const ACE_HEADER) };
                    if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
                        continue;
                    }
                    // SAFETY: an access-allowed ACE.
                    let allowed = unsafe { &*(ace as *const ACCESS_ALLOWED_ACE) };
                    if allowed.Mask & WRITE_RIGHTS == 0 {
                        continue;
                    }
                    let trustee =
                        sid_string(PSID(std::ptr::addr_of!(allowed.SidStart).cast_mut().cast()))?;
                    let trusted = trustee == owner
                        || [
                            SID_SYSTEM,
                            SID_ADMINISTRATORS,
                            SID_OWNER_RIGHTS,
                            SID_CREATOR_OWNER,
                        ]
                        .contains(&trustee.as_str());
                    if !trusted {
                        others_may_write = true;
                    }
                }
            }
            Ok(FileSecurity {
                owner,
                others_may_write,
            })
        })();
        if !descriptor.0.is_null() {
            // SAFETY: allocated by GetSecurityInfo, freed once.
            unsafe {
                let _ = LocalFree(HLOCAL(descriptor.0));
            }
        }
        result
    }
}

pub(crate) fn reject_reparse_point(path: &Path, description: &str) -> Result<(), String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("inspect {description} path {path:?}: {error}")),
    };
    if metadata.file_type().is_symlink() {
        return Err(format!("{description} path {path:?} is a symlink"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!("{description} path {path:?} is a reparse point"));
        }
    }
    Ok(())
}

pub fn mark_nvapi_ownership(
    path: &Path,
    active: &crate::nvapi::ActiveExactMode,
) -> Result<(), String> {
    let mut journal = read(path)?;
    if active.edid_write_stage != crate::nvapi::EdidWriteStage::None {
        let hash = active
            .intended_edid_sha256
            .as_deref()
            .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| "EDID write checkpoint has invalid intended fingerprint".to_string())?;
        let _ = hash;
        let display_id = journal
            .nvapi
            .as_ref()
            .and_then(|nvapi| nvapi.display_id)
            .ok_or_else(|| "EDID write checkpoint lacks stable display id".to_string())?;
        if !journal.stable_topology.as_ref().is_some_and(|topology| {
            topology
                .paths
                .iter()
                .any(|identity| identity.nvapi_display_id() == Some(display_id))
        }) {
            return Err("EDID write checkpoint lacks immutable connector binding".to_string());
        }
    }
    let nvapi = journal
        .nvapi
        .as_mut()
        .ok_or_else(|| "display recovery journal has no NVAPI state".to_string())?;
    let valid_edid_transition = nvapi.edid_write_stage == active.edid_write_stage
        || matches!(
            (nvapi.edid_write_stage, active.edid_write_stage),
            (
                crate::nvapi::EdidWriteStage::None,
                crate::nvapi::EdidWriteStage::Attempted
            ) | (
                crate::nvapi::EdidWriteStage::Attempted,
                crate::nvapi::EdidWriteStage::Verified
            )
        );
    if !valid_edid_transition {
        return Err(format!(
            "invalid NVAPI EDID transition {:?} -> {:?}",
            nvapi.edid_write_stage, active.edid_write_stage
        ));
    }
    let valid_transition = matches!(
        (nvapi.ownership, active.ownership),
        (
            crate::nvapi::TimingOwnership::NotTried,
            crate::nvapi::TimingOwnership::TrialAttemptedByUs
        ) | (
            crate::nvapi::TimingOwnership::TrialAttemptedByUs,
            crate::nvapi::TimingOwnership::TrialAppliedByUs
        ) | (
            crate::nvapi::TimingOwnership::TrialAppliedByUs,
            crate::nvapi::TimingOwnership::SaveAttemptedByUs
        ) | (
            crate::nvapi::TimingOwnership::SaveAttemptedByUs,
            crate::nvapi::TimingOwnership::SavedByUs
                | crate::nvapi::TimingOwnership::TrialAppliedByUs
                | crate::nvapi::TimingOwnership::SaveAttemptedByUs
        )
    ) || nvapi.ownership == active.ownership;
    if !valid_transition {
        return Err(format!(
            "invalid NVAPI ownership transition {:?} -> {:?}",
            nvapi.ownership, active.ownership
        ));
    }
    nvapi.ownership = active.ownership;
    nvapi.custom = active.custom.clone();
    nvapi.custom_snapshot_complete = active.custom_snapshot_complete;
    nvapi.pre_existing_custom = active.pre_existing_custom.clone();
    nvapi.edid_write_stage = active.edid_write_stage;
    nvapi.intended_edid_sha256 = active.intended_edid_sha256.clone();
    write_atomic(path, &journal)
}

pub fn nvapi_cleanup_stage(path: &Path) -> Result<crate::nvapi::CleanupStage, String> {
    read(path)?
        .nvapi
        .map(|nvapi| nvapi.cleanup_stage)
        .ok_or_else(|| "display recovery journal has no NVAPI state".to_string())
}

pub fn mark_nvapi_cleanup_stage(
    path: &Path,
    next: crate::nvapi::CleanupStage,
) -> Result<(), String> {
    mark_nvapi_cleanup_stage_in(path, next, privileged_replay())
}

fn mark_nvapi_cleanup_stage_in(
    path: &Path,
    next: crate::nvapi::CleanupStage,
    privileged: bool,
) -> Result<(), String> {
    // A privileged replay never rewrites the agent's journal: its progress
    // lives in that process only (the caller keeps the stage), and a later
    // replay repeats the steps, each idempotent: the effective EDID and the
    // original topology are set again, a custom-timing trial is reverted
    // again (it is reverted even after a save ends it), and a saved timing
    // is deleted only while it is still there.
    if privileged {
        return Ok(());
    }
    let mut journal = read(path)?;
    let nvapi = journal
        .nvapi
        .as_mut()
        .ok_or_else(|| "display recovery journal has no NVAPI state".to_string())?;
    if nvapi.cleanup_stage == next {
        return Ok(());
    }
    if nvapi.cleanup_stage.next() != Some(next) {
        return Err(format!(
            "invalid NVAPI cleanup transition {:?} -> {next:?}",
            nvapi.cleanup_stage
        ));
    }
    nvapi.cleanup_stage = next;
    if next == crate::nvapi::CleanupStage::Complete {
        nvapi.ownership = crate::nvapi::TimingOwnership::CleanupComplete;
        nvapi.custom = None;
    }
    write_atomic(path, &journal)
}

pub fn rearm_nvapi(path: &Path, replacement: crate::nvapi::RecoveryData) -> Result<(), String> {
    let mut journal = read(path)?;
    let current = journal
        .nvapi
        .as_ref()
        .ok_or_else(|| "display recovery journal has no NVAPI state".to_string())?;
    let unowned_pending = current.cleanup_stage == crate::nvapi::CleanupStage::Pending
        && current.ownership == crate::nvapi::TimingOwnership::NotTried
        && current.custom.is_none();
    let cleaned = current.cleanup_stage == crate::nvapi::CleanupStage::Complete
        && current.ownership == crate::nvapi::TimingOwnership::CleanupComplete;
    if !unowned_pending && !cleaned {
        return Err("cannot rearm NVAPI recovery before prior cleanup completes".to_string());
    }
    if replacement.device_name != journal.device_name
        || replacement.adapter_luid != current.adapter_luid
        || replacement.display_id != current.display_id
        || replacement.original_edid != current.original_edid
        || replacement.original_config != current.original_config
    {
        return Err("NVAPI retarget attempted to change original recovery state".to_string());
    }
    if replacement.cleanup_stage != crate::nvapi::CleanupStage::Pending
        || replacement.ownership != crate::nvapi::TimingOwnership::NotTried
        || replacement.custom.is_some()
    {
        return Err("NVAPI retarget recovery state is not freshly pending".to_string());
    }
    journal.nvapi = Some(replacement);
    write_atomic(path, &journal)
}

pub fn rearm_nvapi_timing(
    path: &Path,
    replacement: crate::nvapi::TimingRecoveryData,
) -> Result<(), String> {
    let mut journal = read(path)?;
    match journal.nvapi_timings.iter_mut().find(|entry| {
        entry.adapter_luid == replacement.adapter_luid && entry.display_id == replacement.display_id
    }) {
        Some(current) => {
            let unowned_pending = current.cleanup_stage == crate::nvapi::CleanupStage::Pending
                && current.ownership == crate::nvapi::TimingOwnership::NotTried
                && current.custom.is_none();
            let cleaned = current.cleanup_stage == crate::nvapi::CleanupStage::Complete
                && current.ownership == crate::nvapi::TimingOwnership::CleanupComplete;
            if !unowned_pending && !cleaned {
                return Err(
                    "cannot rearm NVAPI timing recovery before prior cleanup completes".to_string(),
                );
            }
            *current = replacement;
        }
        None => journal.nvapi_timings.push(replacement),
    }
    write_atomic(path, &journal)
}

pub fn mark_nvapi_timing_ownership(
    path: &Path,
    adapter_luid: crate::nvapi::AdapterLuid,
    display_id: u32,
    active: &crate::nvapi::ActiveExactMode,
) -> Result<(), String> {
    let mut journal = read(path)?;
    let timing = journal
        .nvapi_timings
        .iter_mut()
        .find(|entry| entry.adapter_luid == adapter_luid && entry.display_id == display_id)
        .ok_or_else(|| "display recovery journal has no NVAPI timing entry".to_string())?;
    let valid_transition = matches!(
        (timing.ownership, active.ownership),
        (
            crate::nvapi::TimingOwnership::NotTried,
            crate::nvapi::TimingOwnership::TrialAttemptedByUs
        ) | (
            crate::nvapi::TimingOwnership::TrialAttemptedByUs,
            crate::nvapi::TimingOwnership::TrialAppliedByUs
        ) | (
            crate::nvapi::TimingOwnership::TrialAppliedByUs,
            crate::nvapi::TimingOwnership::SaveAttemptedByUs
        ) | (
            crate::nvapi::TimingOwnership::SaveAttemptedByUs,
            crate::nvapi::TimingOwnership::SavedByUs
                | crate::nvapi::TimingOwnership::TrialAppliedByUs
                | crate::nvapi::TimingOwnership::SaveAttemptedByUs
        )
    ) || timing.ownership == active.ownership;
    if !valid_transition {
        return Err(format!(
            "invalid NVAPI timing ownership transition {:?} -> {:?}",
            timing.ownership, active.ownership
        ));
    }
    crate::nvapi::update_timing_recovery_from_active(timing, active);
    write_atomic(path, &journal)
}

pub fn nvapi_timing_cleanup_stage(
    path: &Path,
    adapter_luid: crate::nvapi::AdapterLuid,
    display_id: u32,
) -> Result<crate::nvapi::CleanupStage, String> {
    read(path)?
        .nvapi_timings
        .into_iter()
        .find(|entry| entry.adapter_luid == adapter_luid && entry.display_id == display_id)
        .map(|entry| entry.cleanup_stage)
        .ok_or_else(|| "display recovery journal has no NVAPI timing entry".to_string())
}

pub fn mark_nvapi_timing_cleanup_stage(
    path: &Path,
    adapter_luid: crate::nvapi::AdapterLuid,
    display_id: u32,
    next: crate::nvapi::CleanupStage,
) -> Result<(), String> {
    mark_nvapi_timing_cleanup_stage_in(path, adapter_luid, display_id, next, privileged_replay())
}

fn mark_nvapi_timing_cleanup_stage_in(
    path: &Path,
    adapter_luid: crate::nvapi::AdapterLuid,
    display_id: u32,
    next: crate::nvapi::CleanupStage,
    privileged: bool,
) -> Result<(), String> {
    // As `mark_nvapi_cleanup_stage`: no checkpoint in a privileged replay.
    if privileged {
        return Ok(());
    }
    let mut journal = read(path)?;
    let timing = journal
        .nvapi_timings
        .iter_mut()
        .find(|entry| entry.adapter_luid == adapter_luid && entry.display_id == display_id)
        .ok_or_else(|| "display recovery journal has no NVAPI timing entry".to_string())?;
    if timing.cleanup_stage == next {
        return Ok(());
    }
    if timing.cleanup_stage.next() != Some(next) {
        return Err(format!(
            "invalid NVAPI timing cleanup transition {:?} -> {next:?}",
            timing.cleanup_stage
        ));
    }
    timing.cleanup_stage = next;
    if next == crate::nvapi::CleanupStage::Complete {
        timing.ownership = crate::nvapi::TimingOwnership::CleanupComplete;
        timing.custom = None;
    }
    write_atomic(path, &journal)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn decode_hex(value: &str) -> Result<Vec<u8>, String> {
    if value.len() % 2 != 0 {
        return Err("display recovery hex field has odd length".to_string());
    }
    let decode = |byte: u8| match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err("display recovery hex field contains a non-hex byte".to_string()),
    };
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| Ok((decode(pair[0])? << 4) | decode(pair[1])?))
        .collect()
}

/// A journal that reads back, for the tests of this crate.
#[cfg(test)]
pub(crate) fn test_journal() -> DisplayRecoveryJournal {
    DisplayRecoveryJournal::new(
        r"\\.\DISPLAY6".to_string(),
        1680,
        1050,
        59,
        &[1, 2, 3],
        &[4, 5],
        &[6, 7, 8, 9],
        None,
    )
    .with_stable_topology(StableTopologySnapshot {
        paths: vec![StableOutputIdentity {
            adapter_stable_id: "pci:test-adapter".to_string(),
            monitor_device_path: r"\\?\DISPLAY#TEST#UID1".to_string(),
            adapter_output_index: 0,
            output_technology: 4,
            connector_instance: 1,
            edid_manufacture_id: 1,
            edid_product_code_id: 2,
            edid_sha256: Some("0".repeat(64)),
            binding: StableOutputBackend::WindowsNative,
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The journal is armed by the per-session agent under the signed-in
    /// user's unelevated token. The Arcen data root carries a protected DACL
    /// with exactly SYSTEM and Administrators, so a default path in the root
    /// makes every display-mutating session fail with
    /// `create display recovery journal ...: Access is denied`. That shipped
    /// once; this pins the directory so it cannot come back.
    #[test]
    fn default_journal_path_is_agent_writable_not_the_protected_root() {
        let previous = std::env::var_os("ARCEN_DISPLAY_RECOVERY_JOURNAL");
        std::env::remove_var("ARCEN_DISPLAY_RECOVERY_JOURNAL");
        let path = default_path();
        if let Some(previous) = previous {
            std::env::set_var("ARCEN_DISPLAY_RECOVERY_JOURNAL", previous);
        }

        assert_eq!(
            path,
            crate::paths::agent_runtime_dir().join("display-recovery.json")
        );
        assert_ne!(
            path,
            crate::paths::arcen_data_root().join("display-recovery.json"),
            "the agent cannot create files in the protected data root"
        );
        assert_ne!(
            path,
            crate::paths::recovery_dir().join("display-recovery.json"),
            "recovery/ is written by the service, not by the agent"
        );
    }

    /// A directory with the installer's agent-writable rule: every
    /// authenticated account may create and modify files in it.
    #[cfg(windows)]
    fn agent_writable_directory(tag: &str) -> PathBuf {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        use windows::Win32::Storage::FileSystem::CreateDirectoryW;

        let directory =
            std::env::temp_dir().join(format!("arcen-agent-record-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let sddl: Vec<u16> =
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)(A;OICI;0x1301bf;;;AU)"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: a NUL-terminated SDDL string; freed below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .expect("descriptor");
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let wide: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(directory.as_os_str())
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: a NUL-terminated path; the descriptor lives for the call.
        unsafe { CreateDirectoryW(PCWSTR(wide.as_ptr()), Some(&attributes)) }.expect("directory");
        // SAFETY: allocated above, freed once.
        unsafe {
            let _ = LocalFree(HLOCAL(descriptor.0));
        }
        directory
    }

    #[cfg(windows)]
    #[test]
    fn a_journal_in_the_agent_directory_lets_no_other_account_change_it() {
        let directory = agent_writable_directory("journal");
        let path = directory.join("display-recovery.json");
        write_atomic(&path, &journal()).expect("write");
        let file = std::fs::File::open(&path).expect("open");
        let security = platform_security::file_security(&file).expect("security");
        assert!(
            !security.others_may_write,
            "another account may change the journal the service replays"
        );
        // A file another account left there keeps the directory's rule.
        let planted = directory.join("planted.json");
        std::fs::write(&planted, b"{}").expect("plant");
        let file = std::fs::File::open(&planted).expect("open");
        assert!(
            platform_security::file_security(&file)
                .expect("security")
                .others_may_write
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[cfg(windows)]
    #[test]
    fn the_service_refuses_a_journal_it_cannot_trust() {
        let directory = agent_writable_directory("replay");
        let path = directory.join("display-recovery.json");
        write_atomic(&path, &journal()).expect("write");
        let file = std::fs::File::open(&path).expect("open");
        let owner = match platform_security::file_security(&file)
            .expect("security")
            .writer()
        {
            arcen_outputs::display_lease::RecordWriter::Account(sid) => Some(sid.to_owned()),
            arcen_outputs::display_lease::RecordWriter::Service => None,
        };
        let bound = owner
            .clone()
            .unwrap_or_else(|| "S-1-5-21-1-2-3-1001".to_owned());
        let trusted = PrivilegedReplay {
            bound_account: Some(bound.clone()),
            console_account: Some(bound.clone()),
        };
        // Even an elevated writer (this test runs elevated on the lab) owns
        // the record as its own account, never as Administrators, and the
        // service accepts it.
        assert_eq!(
            owner.as_deref(),
            Some(platform_security::process_user_sid_for_tests().as_str())
        );
        assert_eq!(authorize_privileged_read(&file, &trusted), Ok(()));
        assert_eq!(
            authorize_privileged_read(
                &file,
                &PrivilegedReplay {
                    bound_account: None,
                    ..trusted.clone()
                }
            ),
            Err("unbound".to_owned())
        );
        if owner.is_some() {
            assert_eq!(
                authorize_privileged_read(
                    &file,
                    &PrivilegedReplay {
                        console_account: Some("S-1-5-21-1-2-3-1002".to_owned()),
                        ..trusted.clone()
                    }
                ),
                Err("another_accounts_console".to_owned())
            );
            assert_eq!(
                authorize_privileged_read(
                    &file,
                    &PrivilegedReplay {
                        bound_account: Some("S-1-5-21-1-2-3-1002".to_owned()),
                        console_account: None,
                    }
                ),
                Err("foreign_writer".to_owned())
            );
        }
        let planted = directory.join("planted.json");
        std::fs::write(&planted, b"{}").expect("plant");
        let file = std::fs::File::open(&planted).expect("open");
        assert_eq!(
            authorize_privileged_read(&file, &trusted),
            Err("others_may_write".to_owned())
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// `link` made a junction to `target` (no privilege needed).
    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("mklink");
        assert!(status.success(), "mklink /J failed");
    }

    #[cfg(windows)]
    #[test]
    fn a_privileged_remove_through_a_swapped_junction_touches_nothing() {
        let base = std::env::temp_dir().join(format!("arcen-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime = base.join("runtime");
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir_all(&runtime).expect("runtime");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        let path = runtime.join("display-recovery.json");
        // A plain file in place is removed through its own handle.
        std::fs::write(&path, b"{}").expect("journal");
        remove_agent_record_in(&path, "journal", true).expect("plain remove");
        assert!(!path.exists());
        // The directory is swapped for a junction between the service's
        // read and its remove: the remove refuses and the file the junction
        // reaches is untouched.
        std::fs::write(&path, b"{}").expect("journal");
        let victim = elsewhere.join("display-recovery.json");
        std::fs::write(&victim, b"keep").expect("victim");
        std::fs::rename(&runtime, base.join("runtime-moved")).expect("move away");
        junction(&runtime, &elsewhere);
        let refused = remove_agent_record_in(&path, "journal", true).expect_err("refused");
        assert!(refused.contains("junction or link"), "{refused}");
        assert_eq!(std::fs::read(&victim).expect("victim"), b"keep");
        let replay = PrivilegedReplay {
            bound_account: Some("S-1-5-21-1-2-3-1001".to_owned()),
            console_account: None,
        };
        assert!(read_agent_record_in(&path, 64, "journal", Some(&replay)).is_err());
        // And a refused journal is never removed as a fallback.
        assert!(remove_preserving_advanced_color_in(&path, Some(&replay), false).is_err());
        assert_eq!(std::fs::read(&victim).expect("victim"), b"keep");
        let _ = std::fs::remove_dir(&runtime);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn a_privileged_replay_checkpoints_nothing_and_completes_every_stage() {
        use crate::nvapi::CleanupStage;
        let directory = agent_writable_directory("nvapi");
        let path = directory.join("display-recovery.json");
        let mut value = journal();
        let nvapi = crate::nvapi::test_recovery_data(value.device_name.clone());
        value.stable_topology.as_mut().expect("stable").paths[0].binding =
            StableOutputBackend::Nvidia {
                nvapi_display_id: nvapi.display_id.expect("display id"),
                nvapi_output_id: 1,
                nvapi_head: 0,
            };
        value.nvapi = Some(nvapi);
        write_atomic(&path, &value).expect("write");
        let before = std::fs::read(&path).expect("journal");
        let timing = nvapi_timing_entry();
        let mut stage = CleanupStage::Pending;
        // Each stage in turn, as a restore checkpoints them: none fails, and
        // the journal the agent wrote is never rewritten.
        while let Some(next) = stage.next() {
            mark_nvapi_cleanup_stage_in(&path, next, true).expect("nvapi checkpoint");
            mark_nvapi_timing_cleanup_stage_in(
                &path,
                timing.adapter_luid,
                timing.display_id,
                next,
                true,
            )
            .expect("timing checkpoint");
            stage = next;
        }
        assert_eq!(stage, CleanupStage::Complete);
        assert_eq!(std::fs::read(&path).expect("journal"), before);
        // Outside a privileged replay the same checkpoints are written.
        mark_nvapi_cleanup_stage_in(&path, CleanupStage::TopologyRestored, false).expect("written");
        assert_ne!(std::fs::read(&path).expect("journal"), before);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[cfg(windows)]
    #[test]
    fn a_fully_restored_journal_is_removed_and_an_outstanding_one_kept() {
        let directory = agent_writable_directory("restored");
        let path = directory.join("display-recovery.json");
        let mut value = journal();
        value.advanced_color = vec![advanced_color_entry()];
        let owner = platform_security::process_user_sid_for_tests();
        let replay = PrivilegedReplay {
            bound_account: Some(owner.clone()),
            console_account: Some(owner),
        };
        // Advanced Color still outstanding: kept, untouched.
        write_atomic(&path, &value).expect("write");
        remove_preserving_advanced_color_in(&path, Some(&replay), false).expect("kept");
        assert!(path.exists());
        // Advanced Color restored in this replay too: removed.
        remove_preserving_advanced_color_in(&path, Some(&replay), true).expect("removed");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[cfg(windows)]
    #[test]
    fn a_refused_journal_is_left_where_it_is() {
        let directory = agent_writable_directory("refused");
        let path = directory.join("display-recovery.json");
        // Planted with the directory's own rule: others may write it.
        std::fs::write(&path, serde_json::to_vec(&journal()).expect("json")).expect("plant");
        let replay = PrivilegedReplay {
            bound_account: Some("S-1-5-21-1-2-3-1001".to_owned()),
            console_account: None,
        };
        let refused =
            remove_preserving_advanced_color_in(&path, Some(&replay), false).expect_err("refused");
        assert!(refused.contains("refused for the service"), "{refused}");
        assert!(path.exists(), "a refused journal must never be removed");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_journal_binding_is_an_account_sid_only() {
        assert!(is_account_sid(
            "S-1-5-21-1004336348-1177238915-682003330-1001"
        ));
        for bad in ["", "S-1-", "S-1-5--1", "S-1-5-x", "alice", "S-1-5-21 1"] {
            assert!(!is_account_sid(bad), "{bad:?}");
        }
    }

    fn journal() -> DisplayRecoveryJournal {
        super::test_journal()
    }

    #[test]
    fn journal_round_trip_is_atomic_and_lossless() {
        let path = std::env::temp_dir().join(format!(
            "arcen-display-recovery-test-{}.json",
            std::process::id()
        ));
        remove(&path).unwrap();
        let value = journal();
        write_atomic(&path, &value).unwrap();
        let loaded = read(&path).unwrap();
        assert!(!loaded.mutation_started);
        assert_eq!(loaded.topology_paths().unwrap(), vec![1, 2, 3]);
        assert_eq!(loaded.topology_modes().unwrap(), vec![4, 5]);
        assert_eq!(loaded.devmode().unwrap(), vec![6, 7, 8, 9]);
        assert_eq!(loaded.stable_topology, value.stable_topology);
        mark_mutation_started(&path).unwrap();
        assert!(read(&path).unwrap().mutation_started);
        remove(&path).unwrap();
    }

    #[test]
    fn legacy_journal_without_deskside_metadata_remains_compatible() {
        let mut value = serde_json::to_value(journal()).unwrap();
        value
            .as_object_mut()
            .expect("journal object")
            .remove("deskside");
        let decoded: DisplayRecoveryJournal = serde_json::from_value(value).unwrap();
        assert!(decoded.deskside.is_none());
    }

    #[test]
    fn legacy_journal_without_advanced_color_remains_compatible() {
        let mut value = serde_json::to_value(journal()).unwrap();
        value["version"] = serde_json::json!(5);
        value
            .as_object_mut()
            .expect("journal object")
            .remove("advanced_color");
        let decoded: DisplayRecoveryJournal = serde_json::from_value(value).unwrap();
        assert!(decoded.advanced_color.is_empty());
    }

    #[test]
    fn legacy_journal_without_stable_topology_deserializes_for_fail_closed_recovery() {
        let mut value = serde_json::to_value(journal()).unwrap();
        value["version"] = serde_json::json!(3);
        value
            .as_object_mut()
            .expect("journal object")
            .remove("stable_topology");
        let decoded: DisplayRecoveryJournal = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.version, 3);
        assert!(decoded.stable_topology.is_none());
    }

    #[test]
    fn stable_topology_serialization_preserves_all_output_identity_fields() {
        let value = journal();
        let encoded = serde_json::to_vec(&value).unwrap();
        let decoded: DisplayRecoveryJournal = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.version, 7);
        assert_eq!(decoded.stable_topology, value.stable_topology);
    }

    #[test]
    fn current_journal_preserves_headless_edid_rollback_authority() {
        let mut value = journal();
        value.headless_nvapi_edids = vec![crate::nvapi_headless::HeadlessEdidRecovery {
            display_id: 0x8206_1081,
            output_id: 0x400,
            adapter_luid: crate::nvapi::AdapterLuid {
                low_part: 47_171,
                high_part: 0,
            },
            original_edid: None,
            intended_edid_sha256: "0".repeat(64),
            empty_baseline: None,
        }];
        let encoded = serde_json::to_vec(&value).unwrap();
        let decoded: DisplayRecoveryJournal = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.version, 7);
        assert_eq!(decoded.headless_nvapi_edids.len(), 1);
        assert_eq!(decoded.headless_nvapi_edids[0].display_id, 0x8206_1081);
        assert_eq!(decoded.headless_nvapi_edids[0].output_id, 0x400);
    }

    #[test]
    fn current_journal_round_trips_advanced_color_rollback_authority() {
        let mut value = journal();
        value.advanced_color = vec![advanced_color_entry()];
        let encoded = serde_json::to_vec(&value).unwrap();
        let decoded: DisplayRecoveryJournal = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.version, 7);
        assert_eq!(decoded.advanced_color, value.advanced_color);
    }

    #[test]
    fn current_journal_round_trips_adopted_nvapi_timing_authority() {
        let mut value = journal();
        value.nvapi_timings = vec![nvapi_timing_entry()];
        let encoded = serde_json::to_vec(&value).unwrap();
        let decoded: DisplayRecoveryJournal = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.version, 7);
        assert_eq!(decoded.nvapi_timings.len(), 1);
        assert_eq!(decoded.nvapi_timings[0].display_id, 0x8206_1081);
    }

    fn advanced_color_entry() -> AdvancedColorRecoveryEntry {
        AdvancedColorRecoveryEntry {
            adapter_device_path: r"\\?\PCI#TEST".to_string(),
            monitor_device_path: r"\\?\DISPLAY#TEST".to_string(),
            adapter_low: 42,
            adapter_high: 1,
            target_id: 7,
            original_hdr_enabled: false,
            arcen_changed: true,
        }
    }

    fn nvapi_timing_entry() -> crate::nvapi::TimingRecoveryData {
        crate::nvapi::TimingRecoveryData {
            device_name: r"\\.\DISPLAY6".to_string(),
            adapter_luid: crate::nvapi::AdapterLuid {
                low_part: 47_171,
                high_part: 0,
            },
            display_id: 0x8206_1081,
            width: 1512,
            height: 950,
            refresh_hz: 60,
            ownership: crate::nvapi::TimingOwnership::TrialAppliedByUs,
            custom: Some(crate::nvapi::CustomDisplay::test_value(1512, 950, 60)),
            custom_snapshot_complete: true,
            pre_existing_custom: Vec::new(),
            cleanup_stage: crate::nvapi::CleanupStage::Pending,
        }
    }

    #[test]
    fn clearing_advanced_color_disarms_hdr_only_journal() {
        let value = DisplayRecoveryJournal::advanced_color_only(vec![advanced_color_entry()]);
        assert!(journal_after_clearing_advanced_color(value).is_none());
    }

    #[test]
    fn clearing_advanced_color_keeps_topology_journal_without_hdr_entries() {
        let mut value = journal();
        value.advanced_color = vec![advanced_color_entry()];
        let cleared = journal_after_clearing_advanced_color(value).expect("topology retained");
        assert!(cleared.advanced_color.is_empty());
        assert!(!cleared.advanced_color_only);
        assert!(cleared.stable_topology.is_some());
    }

    #[test]
    fn clearing_advanced_color_keeps_headless_topology_recovery_authority() {
        let mut value = journal();
        value.headless_nvapi_edids = vec![crate::nvapi_headless::HeadlessEdidRecovery {
            display_id: 0x8206_1081,
            output_id: 0x400,
            adapter_luid: crate::nvapi::AdapterLuid {
                low_part: 47_171,
                high_part: 0,
            },
            original_edid: None,
            intended_edid_sha256: "0".repeat(64),
            empty_baseline: None,
        }];
        value.advanced_color = vec![advanced_color_entry()];

        let cleared = journal_after_clearing_advanced_color(value).expect("topology retained");

        assert!(cleared.advanced_color.is_empty());
        assert!(!cleared.advanced_color_only);
        assert_eq!(cleared.headless_nvapi_edids.len(), 1);
        assert!(cleared.stable_topology.is_some());
    }

    #[test]
    fn adopted_nvapi_timing_retarget_rearms_after_cleanup() {
        let path = std::env::temp_dir().join(format!(
            "arcen-display-recovery-timing-rearm-test-{}.json",
            std::process::id()
        ));
        remove(&path).unwrap();
        let mut value = journal();
        value.nvapi_timings = vec![nvapi_timing_entry()];
        value.nvapi_timings[0].cleanup_stage = crate::nvapi::CleanupStage::Complete;
        value.nvapi_timings[0].ownership = crate::nvapi::TimingOwnership::CleanupComplete;
        value.nvapi_timings[0].custom = None;
        write_atomic(&path, &value).unwrap();

        let mut replacement = nvapi_timing_entry();
        replacement.width = 1800;
        replacement.height = 1130;
        replacement.ownership = crate::nvapi::TimingOwnership::NotTried;
        replacement.custom = None;
        replacement.cleanup_stage = crate::nvapi::CleanupStage::Pending;
        rearm_nvapi_timing(&path, replacement).unwrap();

        let mut loaded = read(&path).unwrap();
        let rearmed = loaded.nvapi_timings.remove(0);
        assert_eq!((rearmed.width, rearmed.height), (1800, 1130));
        assert_eq!(rearmed.cleanup_stage, crate::nvapi::CleanupStage::Pending);
        assert_eq!(rearmed.ownership, crate::nvapi::TimingOwnership::NotTried);
        remove(&path).unwrap();
    }

    #[test]
    fn preserving_advanced_color_keeps_only_outstanding_hdr_entries() {
        let mut value = journal();
        value.advanced_color = vec![advanced_color_entry()];
        let preserved = journal_preserving_advanced_color(value).expect("advanced color retained");
        assert!(preserved.is_advanced_color_only());
        assert_eq!(preserved.advanced_color.len(), 1);
    }

    #[test]
    fn a_watchdog_judges_the_journal_at_its_path_by_the_generation_that_armed_it() {
        use arcen_outputs::display_authority::WatchedJournal;
        let path = std::env::temp_dir().join(format!(
            "arcen-display-recovery-generation-test-{}.json",
            std::process::id()
        ));
        remove(&path).unwrap();
        let mine = session_generation();
        assert_eq!(watched_journal(&path, Some(mine)), WatchedJournal::Gone);

        let armed = journal();
        assert_eq!(armed.generation.as_deref(), Some(mine));
        write_atomic(&path, &armed).unwrap();
        assert_eq!(watched_journal(&path, Some(mine)), WatchedJournal::Watched);
        // A watchdog started without a generation proves no journal its
        // own, this session's included.
        assert_eq!(watched_journal(&path, None), WatchedJournal::Unproven);

        // The next session replayed this one's journal and armed its own at
        // the same path: this session's watchdog never takes it for its own.
        let mut successor = journal();
        successor.generation = Some("0b7f2c9e-3a51-4d2e-9f1c-5d6e7a8b9c0d".to_string());
        write_atomic(&path, &successor).unwrap();
        assert_eq!(
            watched_journal(&path, Some(mine)),
            WatchedJournal::Successor
        );
        // Read back with its own generation; rewriting it keeps it.
        mark_mutation_started(&path).unwrap();
        assert_eq!(
            read(&path).unwrap().generation,
            successor.generation,
            "a rewrite keeps the generation of the session that armed it"
        );

        // A journal left with only its Advanced Color entries is still its
        // session's.
        let mut with_colour = successor.clone();
        with_colour.advanced_color = vec![advanced_color_entry()];
        let preserved = journal_preserving_advanced_color(with_colour).unwrap();
        assert_eq!(preserved.generation, successor.generation);

        // A journal that cannot be read may be the next session's: watched
        // for, never taken as this session's.
        std::fs::write(&path, b"{ not a journal").unwrap();
        let unreadable = watched_journal(&path, Some(mine));
        assert_eq!(unreadable, WatchedJournal::Unproven);
        assert!(unreadable.keeps_watching());
        assert!(!unreadable.is_watched());
        remove(&path).unwrap();
    }

    #[test]
    fn malformed_v4_authority_fields_are_never_defaulted() {
        let base = serde_json::to_value(journal()).unwrap();
        for field in [
            "mutation_started",
            "selected_path_index",
            "topology_paths_hex",
            "topology_modes_hex",
            "devmode_hex",
            "nvapi",
            "stable_topology",
        ] {
            let mut value = base.clone();
            value.as_object_mut().unwrap().remove(field);
            assert!(
                require_v4_authority(&value).unwrap_err().contains(field),
                "omitted top-level field {field} was accepted"
            );
        }

        let identity_fields = [
            "adapter_stable_id",
            "monitor_device_path",
            "adapter_output_index",
            "output_technology",
            "connector_instance",
            "edid_manufacture_id",
            "edid_product_code_id",
            "edid_sha256",
            "binding",
        ];
        for field in identity_fields {
            let mut value = base.clone();
            value["stable_topology"]["paths"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(
                require_v4_authority(&value).unwrap_err().contains(field),
                "omitted stable identity field {field} was accepted"
            );
        }
    }

    #[test]
    fn malformed_v4_nvapi_authority_fields_are_never_defaulted() {
        let mut value = journal();
        let nvapi = crate::nvapi::test_recovery_data(value.device_name.clone());
        value.stable_topology.as_mut().unwrap().paths[0].binding = StableOutputBackend::Nvidia {
            nvapi_display_id: nvapi.display_id.unwrap(),
            nvapi_output_id: 1,
            nvapi_head: 0,
        };
        value.nvapi = Some(nvapi);
        let base = serde_json::to_value(value).unwrap();
        for field in ["kind", "nvapi_display_id", "nvapi_output_id", "nvapi_head"] {
            let mut malformed = base.clone();
            malformed["stable_topology"]["paths"][0]["binding"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(
                require_v4_authority(&malformed)
                    .unwrap_err()
                    .contains(field),
                "omitted NVIDIA binding field {field} was accepted"
            );
        }
        for field in [
            "original_edid",
            "display_id",
            "ownership",
            "custom",
            "custom_snapshot_complete",
            "pre_existing_custom",
            "cleanup_stage",
            "edid_write_stage",
            "intended_edid_sha256",
        ] {
            let mut malformed = base.clone();
            malformed["nvapi"].as_object_mut().unwrap().remove(field);
            assert!(
                require_v4_authority(&malformed)
                    .unwrap_err()
                    .contains(field),
                "omitted NVAPI authority field {field} was accepted"
            );
        }
    }

    #[test]
    fn legacy_migration_requires_explicit_non_nvidia_ownership_evidence() {
        let mut value = serde_json::to_value(journal()).unwrap();
        value["version"] = serde_json::json!(3);
        value["mutation_started"] = serde_json::json!(true);
        value["nvapi"] = serde_json::Value::Null;
        assert!(validate_legacy_windows_migration_value(&value).is_ok());

        value.as_object_mut().unwrap().remove("mutation_started");
        assert!(validate_legacy_windows_migration_value(&value)
            .unwrap_err()
            .contains("mutation-started"));
        value["mutation_started"] = serde_json::json!(true);
        value["nvapi"] = serde_json::to_value(crate::nvapi::test_recovery_data(
            r"\\.\DISPLAY6".to_string(),
        ))
        .unwrap();
        assert!(validate_legacy_windows_migration_value(&value)
            .unwrap_err()
            .contains("legacy NVIDIA"));
    }

    #[test]
    fn guarded_legacy_upgrade_is_atomic_and_preserves_mutation_state() {
        let path = std::env::temp_dir().join(format!(
            "arcen-display-recovery-upgrade-test-{}.json",
            std::process::id()
        ));
        remove(&path).unwrap();
        let stable = journal().stable_topology.unwrap();
        let mut legacy = journal();
        legacy.version = 3;
        legacy.mutation_started = true;
        legacy.stable_topology = None;
        write_atomic(&path, &legacy).unwrap();

        upgrade_legacy_stable_topology(&path, stable.clone(), 0).unwrap();
        let upgraded = read(&path).unwrap();
        assert_eq!(upgraded.version, 7);
        assert!(upgraded.mutation_started);
        assert_eq!(upgraded.stable_topology, Some(stable));
        remove(&path).unwrap();
    }

    #[test]
    fn injected_edid_changes_mutable_identity_but_not_immutable_output_binding() {
        let mut original = journal()
            .stable_topology
            .unwrap()
            .paths
            .into_iter()
            .next()
            .unwrap();
        original.binding = StableOutputBackend::Nvidia {
            nvapi_display_id: 0x1234,
            nvapi_output_id: 1,
            nvapi_head: 0,
        };
        let mut injected = original.clone();
        injected.monitor_device_path = r"\\?\DISPLAY#TRGA05E#INJECTED".to_string();
        injected.edid_manufacture_id = 0x4752;
        injected.edid_product_code_id = 0xA05E;
        injected.edid_sha256 = Some("f".repeat(64));

        assert!(original.immutable_binding_matches(&injected));
        assert_ne!(original, injected);
        let restored = original.clone();
        assert_eq!(original, restored);
    }

    #[test]
    fn windows_native_binding_requires_complete_windows_identity() {
        let original = journal()
            .stable_topology
            .unwrap()
            .paths
            .into_iter()
            .next()
            .unwrap();
        let mut changed = original.clone();
        changed.monitor_device_path.push_str("-other");
        assert!(!original.immutable_binding_matches(&changed));
    }

    #[test]
    fn stable_nvidia_binding_without_standalone_nvapi_state_reads() {
        let path = std::env::temp_dir().join(format!(
            "arcen-display-recovery-backend-test-{}.json",
            std::process::id()
        ));
        remove(&path).unwrap();
        let software = journal();
        write_atomic(&path, &software).unwrap();
        assert!(read(&path).is_ok());

        let mut stable_nvidia = software;
        stable_nvidia.stable_topology.as_mut().unwrap().paths[0].binding =
            StableOutputBackend::Nvidia {
                nvapi_display_id: 0x1234,
                nvapi_output_id: 1,
                nvapi_head: 0,
            };
        write_atomic(&path, &stable_nvidia).unwrap();
        read(&path).expect("stable topology carries the NVIDIA recovery authority");
        remove(&path).unwrap();
    }

    /// A journal whose SELECTED display is Windows-native is valid even when
    /// another attached adapter is NVIDIA.
    ///
    /// pier-windows.example.internal is exactly this shape: two NVIDIA GRID adapters plus a
    /// Microsoft Basic Display Adapter driving the hypervisor console. The
    /// session mutates the console, so there is correctly no NVAPI recovery
    /// state, but a topology-wide `any` test saw the GRID adapters and refused
    /// every session on the machine.
    #[test]
    fn a_windows_native_selection_is_valid_beside_an_unselected_nvidia_path() {
        let path = std::env::temp_dir().join(format!(
            "arcen-display-recovery-mixed-adapter-test-{}.json",
            std::process::id()
        ));
        remove(&path).unwrap();

        let mut mixed = journal();
        let mut nvidia_path = mixed.stable_topology.as_ref().unwrap().paths[0].clone();
        nvidia_path.adapter_stable_id = "pci:test-nvidia-grid".to_string();
        nvidia_path.monitor_device_path = r"\\?\DISPLAY#TEST#UID2".to_string();
        nvidia_path.adapter_output_index = 1;
        nvidia_path.binding = StableOutputBackend::Nvidia {
            nvapi_display_id: 0x1234,
            nvapi_output_id: 1,
            nvapi_head: 0,
        };
        mixed
            .stable_topology
            .as_mut()
            .unwrap()
            .paths
            .push(nvidia_path);
        // Index 0 stays selected: the Windows-native console display.
        assert_eq!(mixed.selected_path_index, 0);
        assert!(mixed.nvapi.is_none());

        write_atomic(&path, &mixed).unwrap();
        read(&path).expect("an unselected NVIDIA path must not invalidate the journal");
        remove(&path).unwrap();
    }

    #[test]
    fn deskside_stage_updates_are_bounded_and_idempotent() {
        let path = std::env::temp_dir().join(format!(
            "arcen-display-recovery-deskside-test-{}.json",
            std::process::id()
        ));
        remove(&path).unwrap();
        let value =
            journal().with_deskside(Some(DesksideRecoveryEntry::armed([1; 32], [2; 32], 2)));
        write_atomic(&path, &value).unwrap();
        mark_deskside_stage(&path, DesksideRecoveryStage::Protected).unwrap();
        mark_deskside_stage(&path, DesksideRecoveryStage::Protected).unwrap();
        assert_eq!(
            read(&path).unwrap().deskside.unwrap().stage,
            DesksideRecoveryStage::Protected
        );
        remove(&path).unwrap();
    }

    #[test]
    fn journal_rejects_corruption_and_unsupported_versions() {
        let mut value = journal();
        value.topology_paths_hex = "xyz".to_string();
        assert!(value.topology_paths().is_err());
        value.version = 99;
        let path = std::env::temp_dir().join(format!(
            "arcen-display-recovery-version-test-{}.json",
            std::process::id()
        ));
        remove(&path).unwrap();
        write_atomic(&path, &value).unwrap();
        assert!(read(&path).unwrap_err().contains("version"));
        remove(&path).unwrap();
    }

    #[test]
    fn journal_nvapi_state_can_be_durably_updated() {
        let path = std::env::temp_dir().join(format!(
            "arcen-display-recovery-trial-test-{}.json",
            std::process::id()
        ));
        remove(&path).unwrap();
        let mut value = journal();
        let nvapi = crate::nvapi::test_recovery_data(value.device_name.clone());
        value.stable_topology.as_mut().unwrap().paths[0].binding = StableOutputBackend::Nvidia {
            nvapi_display_id: nvapi.display_id.unwrap(),
            nvapi_output_id: 1,
            nvapi_head: 0,
        };
        value.nvapi = Some(nvapi);
        write_atomic(&path, &value).unwrap();

        let mut active = crate::nvapi::ActiveExactMode {
            custom: None,
            ownership: crate::nvapi::TimingOwnership::NotTried,
            save_error: None,
            custom_snapshot_complete: true,
            pre_existing_custom: Vec::new(),
            edid_write_stage: crate::nvapi::EdidWriteStage::Attempted,
            intended_edid_sha256: Some("0".repeat(64)),
        };
        mark_nvapi_ownership(&path, &active).unwrap();
        active.edid_write_stage = crate::nvapi::EdidWriteStage::Verified;
        mark_nvapi_ownership(&path, &active).unwrap();
        active.custom = Some(crate::nvapi::CustomDisplay::test_value(3600, 2338, 60));
        active.ownership = crate::nvapi::TimingOwnership::TrialAttemptedByUs;
        mark_nvapi_ownership(&path, &active).unwrap();
        active.ownership = crate::nvapi::TimingOwnership::TrialAppliedByUs;
        mark_nvapi_ownership(&path, &active).unwrap();
        assert_eq!(
            read(&path).unwrap().nvapi.unwrap().ownership,
            crate::nvapi::TimingOwnership::TrialAppliedByUs
        );
        active.ownership = crate::nvapi::TimingOwnership::SaveAttemptedByUs;
        mark_nvapi_ownership(&path, &active).unwrap();
        active.ownership = crate::nvapi::TimingOwnership::SavedByUs;
        mark_nvapi_ownership(&path, &active).unwrap();
        assert_eq!(
            read(&path).unwrap().nvapi.unwrap().ownership,
            crate::nvapi::TimingOwnership::SavedByUs
        );
        for stage in [
            crate::nvapi::CleanupStage::TopologyRestored,
            crate::nvapi::CleanupStage::TrialReverted,
            crate::nvapi::CleanupStage::SavedTimingDeleted,
            crate::nvapi::CleanupStage::EdidRestored,
            crate::nvapi::CleanupStage::Complete,
        ] {
            mark_nvapi_cleanup_stage(&path, stage).unwrap();
            assert_eq!(nvapi_cleanup_stage(&path).unwrap(), stage);
            mark_nvapi_cleanup_stage(&path, stage).unwrap();
        }
        assert_eq!(
            read(&path).unwrap().nvapi.unwrap().ownership,
            crate::nvapi::TimingOwnership::CleanupComplete
        );
        let mut replacement = crate::nvapi::test_recovery_data(value.device_name.clone());
        replacement.width = 1920;
        replacement.height = 1072;
        rearm_nvapi(&path, replacement).unwrap();
        let rearmed = read(&path).unwrap().nvapi.unwrap();
        assert_eq!(rearmed.cleanup_stage, crate::nvapi::CleanupStage::Pending);
        assert_eq!(rearmed.ownership, crate::nvapi::TimingOwnership::NotTried);
        assert_eq!((rearmed.width, rearmed.height), (1920, 1072));
        remove(&path).unwrap();
        remove(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn isolation_only_pending_nvapi_state_can_rearm_for_media_retarget() {
        let path = std::env::temp_dir().join(format!(
            "arcen-display-recovery-pending-retarget-test-{}.json",
            std::process::id()
        ));
        remove(&path).unwrap();
        let mut value = journal();
        let nvapi = crate::nvapi::test_recovery_data(value.device_name.clone());
        value.stable_topology.as_mut().unwrap().paths[0].binding = StableOutputBackend::Nvidia {
            nvapi_display_id: nvapi.display_id.unwrap(),
            nvapi_output_id: 1,
            nvapi_head: 0,
        };
        value.nvapi = Some(nvapi);
        write_atomic(&path, &value).unwrap();

        let mut replacement = crate::nvapi::test_recovery_data(value.device_name);
        replacement.width = 1920;
        replacement.height = 1072;
        rearm_nvapi(&path, replacement).unwrap();

        let rearmed = read(&path).unwrap().nvapi.unwrap();
        assert_eq!((rearmed.width, rearmed.height), (1920, 1072));
        assert_eq!(rearmed.cleanup_stage, crate::nvapi::CleanupStage::Pending);
        assert_eq!(rearmed.ownership, crate::nvapi::TimingOwnership::NotTried);
        remove(&path).unwrap();
    }
}
