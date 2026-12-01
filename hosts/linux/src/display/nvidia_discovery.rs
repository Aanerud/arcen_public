// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Linux adapter for NVIDIA head discovery.
//!
//! The pure parser/ranker lives in `arcen_outputs`; this module only starts a
//! short-lived Xorg probe and reads its log.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arcen_media::MAX_MULTI_MONITOR_COUNT;
use thiserror::Error;

use crate::cli::Config;

const PROBE_DISPLAY: &str = ":97";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVERY_CACHE_FILE: &str = "nvidia-heads.json";
const DISCOVERY_CACHE_VERSION: u8 = 1;

#[derive(Debug, Clone)]
pub struct NvidiaHeadDiscovery {
    pub heads: Vec<String>,
    pub source: DiscoverySource,
    pub log_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoverySource {
    Probe,
}

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("multi-monitor advertisement disabled by configuration")]
    Disabled,
    #[error("administrator configured explicit multi-monitor heads")]
    ExplicitOverride,
    #[error("Xorg binary is not executable: {0}")]
    MissingXorg(PathBuf),
    #[error("Xorg template is not readable: {0}")]
    MissingTemplate(PathBuf),
    #[error("Xorg template {0} is not trusted: {1}")]
    UntrustedTemplate(PathBuf, String),
    #[error("create discovery directory {0}: {1}")]
    CreateDirectory(PathBuf, io::Error),
    #[error("write probe Xorg template {0}: {1}")]
    WriteTemplate(PathBuf, io::Error),
    #[error("start Xorg NVIDIA head probe: {0}")]
    Spawn(io::Error),
    #[error("Xorg NVIDIA head probe timed out")]
    Timeout,
    #[error("read Xorg NVIDIA head probe log {0}: {1}")]
    ReadLog(PathBuf, io::Error),
    #[error("NVIDIA head probe found no DFP outputs with pixel clocks")]
    NoHeads,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct DiscoveryCache {
    version: u8,
    heads: Vec<String>,
    log_path: String,
}

/// Settles the start-time heads (configured, probed, or this boot's cache)
/// and records them as the GPU's own heads
/// ([`crate::config::LinuxMultiMonitorConfig::gpu_heads`]).
pub fn apply_startup_discovery(config: &mut Config) {
    discover_startup_heads(config);
    config.multi_monitor.gpu_heads =
        arcen_outputs::console_layout::gpu_heads(&config.multi_monitor.heads)
            .map(<[String]>::to_vec)
            .unwrap_or_default();
}

fn discover_startup_heads(config: &mut Config) {
    if !config.multi_monitor.advertise_enabled || !config.multi_monitor.heads.is_empty() {
        return;
    }
    // A headless Wayland session's monitors are compositor virtual outputs,
    // not NVIDIA heads; probing an Xorg server there proves nothing.
    if config.desktop_provider == arcen_session::desktop_provider::DesktopProvider::Wayland {
        tracing::info!(
            target: crate::logging::target::SESSION,
            "Linux multi-monitor serves Wayland virtual outputs; NVIDIA head discovery skipped"
        );
        return;
    }
    // A joined console's outputs are read from its live X server at each
    // sign-in. A probe X server started beside one that holds the GPU (a
    // login screen, a user's desktop, another product's server) hangs after
    // loading the driver and may disturb it: never start one then.
    if config.joins_console() {
        if let Some(pid) = running_x_server() {
            // A restarted Pier keeps the heads an earlier probe found in
            // this boot (the cache lives under /run): once that X server
            // ends, a sign-in that starts a login session still has heads
            // to offer and create.
            let cached = load_cache(&discovery_dir(config));
            tracing::info!(
                target: crate::logging::target::SESSION,
                x_server_pid = pid,
                cached_heads = ?cached,
                "console mode: an X server holds the GPU; no NVIDIA head probe is started, outputs are read from the console's X server at each sign-in"
            );
            if let Some(heads) = cached {
                config.multi_monitor.heads = heads;
            }
            return;
        }
    }
    if config.encoder != crate::media::capenc::EncoderSelection::Auto
        && config.encoder != crate::media::capenc::EncoderSelection::NativeNvenc
    {
        tracing::warn!(
            target: crate::logging::target::SESSION,
            encoder = ?config.encoder,
            "Linux multi-monitor automatic discovery requires auto/nvenc; multi-monitor will not be advertised"
        );
        config.multi_monitor.heads.clear();
        return;
    }
    match discover_nvidia_heads(config) {
        Ok(discovery) => {
            config.multi_monitor.heads = discovery.heads;
            tracing::info!(
                target: crate::logging::target::SESSION,
                heads = ?config.multi_monitor.heads,
                source = ?discovery.source,
                log = %discovery.log_path.display(),
                configured_encoder = ?config.encoder,
                multi_monitor_encoder = ?config.resolved_multi_monitor_encoder(),
                "Linux multi-monitor NVIDIA head discovery succeeded"
            );
        }
        Err(error) => {
            config.multi_monitor.heads.clear();
            tracing::warn!(
                target: crate::logging::target::SESSION,
                %error,
                "Linux multi-monitor NVIDIA head discovery found no usable heads; multi-monitor will not be advertised"
            );
        }
    }
}

pub fn discover_nvidia_heads(config: &Config) -> Result<NvidiaHeadDiscovery, DiscoveryError> {
    if !config.multi_monitor.advertise_enabled {
        return Err(DiscoveryError::Disabled);
    }
    if !config.multi_monitor.heads.is_empty() {
        return Err(DiscoveryError::ExplicitOverride);
    }
    if !is_executable(&config.xorg_bin) {
        return Err(DiscoveryError::MissingXorg(config.xorg_bin.clone()));
    }
    if !config.xorg_config_template.is_file() {
        return Err(DiscoveryError::MissingTemplate(
            config.xorg_config_template.clone(),
        ));
    }
    let discovery_dir = discovery_dir(config);
    fs::create_dir_all(&discovery_dir)
        .map_err(|error| DiscoveryError::CreateDirectory(discovery_dir.clone(), error))?;
    run_xorg_probe(config, &discovery_dir)
}

fn discovery_dir(config: &Config) -> PathBuf {
    if config.session_runtime_root.is_absolute() {
        config.session_runtime_root.join("discovery")
    } else {
        PathBuf::from("/var/lib/arcen/discovery")
    }
}

fn run_xorg_probe(
    config: &Config,
    discovery_dir: &Path,
) -> Result<NvidiaHeadDiscovery, DiscoveryError> {
    let template = read_trusted_template(&config.xorg_config_template)?;
    let (template, _gpu) = resolve_xorg_template_gpu(&config.xorg_config_template, &template);
    let probe_config_path = discovery_dir.join("nvidia-head-probe-xorg.conf");
    fs::write(&probe_config_path, probe_template(&template))
        .map_err(|error| DiscoveryError::WriteTemplate(probe_config_path.clone(), error))?;
    let _ = fs::set_permissions(&probe_config_path, fs::Permissions::from_mode(0o600));

    let log_path = discovery_dir.join(format!("nvidia-head-probe-{}.log", timestamp_secs()));
    let mut child = Command::new(&config.xorg_bin)
        .arg(PROBE_DISPLAY)
        .arg("-config")
        .arg(&probe_config_path)
        .arg("-logfile")
        .arg(&log_path)
        .arg("-noreset")
        .arg("-novtswitch")
        .arg("-nolisten")
        .arg("tcp")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(DiscoveryError::Spawn)?;

    let start = Instant::now();
    loop {
        if child.try_wait().map_err(DiscoveryError::Spawn)?.is_some() {
            break;
        }
        if start.elapsed() >= PROBE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();

    let log = fs::read_to_string(&log_path)
        .map_err(|error| DiscoveryError::ReadLog(log_path.clone(), error))?;
    let heads = arcen_outputs::choose_nvidia_xorg_heads(&log, MAX_MULTI_MONITOR_COUNT);
    if heads.is_empty() {
        return Err(DiscoveryError::NoHeads);
    }
    store_cache(discovery_dir, &heads, &log_path);
    Ok(NvidiaHeadDiscovery {
        heads,
        source: DiscoverySource::Probe,
        log_path,
    })
}

/// Reads the template the probe's root Xorg will load, under the launcher's
/// rule: not through a symlink, a regular root-owned file, not group- or
/// other-writable.
fn read_trusted_template(path: &Path) -> Result<String, DiscoveryError> {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    let read_error = |error| DiscoveryError::ReadLog(path.to_path_buf(), error);
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(nix::libc::O_NOFOLLOW);
    }
    let mut file = options.open(path).map_err(read_error)?;
    let metadata = file.metadata().map_err(read_error)?;
    let trust = super::xorg_template_trust::template_trust(
        metadata.file_type().is_file(),
        metadata.uid(),
        metadata.mode(),
        0,
    );
    if trust != super::xorg_template_trust::TemplateTrust::Trusted {
        return Err(DiscoveryError::UntrustedTemplate(
            path.to_path_buf(),
            trust.describe(),
        ));
    }
    let mut template = String::new();
    file.read_to_string(&mut template).map_err(read_error)?;
    Ok(template)
}

/// Points the template's NVIDIA `Device` section at a GPU this host has.
///
/// The runtime backstop for a stale `BusID`: the installer writes the right
/// one, but a file from an older package, a cloned VM, or a GPU that moved to
/// another slot names a device that is not there, and then the NVIDIA driver
/// reports `No devices detected` and no session can start. The decision is the
/// shared [`arcen_outputs::decide_xorg_gpu`]; this only gathers sysfs facts and
/// logs the outcome. It changes the text in memory and never writes the file.
/// Anything it cannot decide leaves the template exactly as read.
///
/// Also returns the PCI address of the GPU the text now names, when it names
/// one this host has, so capture can open CUDA on that same GPU.
pub fn resolve_xorg_template_gpu(
    template_path: &Path,
    template: &str,
) -> (String, Option<arcen_outputs::PciAddress>) {
    use super::gpu_pci;

    let name = template_path.display().to_string();
    let candidates = match gpu_pci::pci_candidates(Path::new(gpu_pci::SYSFS_ROOT)) {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!(
                target: crate::logging::target::SESSION,
                template = %name,
                %error,
                "cannot list PCI devices; using the Xorg template's BusID unchecked"
            );
            return (template.to_owned(), None);
        }
    };
    match arcen_outputs::resolve_xorg_gpu(template, &candidates) {
        Ok((resolved, decision)) => {
            let mut text = gpu_pci::describe_decision(&name, &decision, "using");
            if let Some(others) = gpu_pci::describe_other_gpus(&name, &decision) {
                text.push_str("; ");
                text.push_str(&others);
            }
            let gpu = match &decision {
                arcen_outputs::XorgGpuDecision::Keep { address, .. }
                | arcen_outputs::XorgGpuDecision::Set { address, .. } => Some(*address),
                arcen_outputs::XorgGpuDecision::NoNvidiaGpu { .. } => None,
            };
            match decision {
                arcen_outputs::XorgGpuDecision::Keep { .. } => tracing::info!(
                    target: crate::logging::target::SESSION,
                    template = %name,
                    outcome = "kept",
                    "Xorg GPU: {text}"
                ),
                arcen_outputs::XorgGpuDecision::Set { .. } => tracing::warn!(
                    target: crate::logging::target::SESSION,
                    template = %name,
                    outcome = "corrected",
                    "Xorg GPU: {text}. Applied in memory only; the file is unchanged, rerun the installer to correct it"
                ),
                arcen_outputs::XorgGpuDecision::NoNvidiaGpu { .. } => tracing::warn!(
                    target: crate::logging::target::SESSION,
                    template = %name,
                    outcome = "no_nvidia_gpu",
                    nvidia_devices = %gpu_pci::describe_nvidia_gpus(&candidates),
                    "Xorg GPU: {text}"
                ),
            }
            (resolved, gpu)
        }
        Err(error) => {
            tracing::warn!(
                target: crate::logging::target::SESSION,
                template = %name,
                outcome = "unresolved",
                "Xorg GPU: {}; using it unchanged",
                gpu_pci::describe_template_error(&name, &error)
            );
            (template.to_owned(), None)
        }
    }
}

/// Outputs the probe asks the driver for. A vGPU reports only the heads its
/// profile provides, and only when they are requested; a physical board
/// reports its outputs with their pixel clocks either way.
const PROBE_CONNECTED_MONITORS: &str = "DFP-0,DFP-1,DFP-2,DFP-3,DFP-4,DFP-5,DFP-6,DFP-7";

fn probe_template(template: &str) -> String {
    let mut out = String::with_capacity(template.len() + 128);
    let mut in_nvidia_device = false;
    let mut asked = false;
    for line in template.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Section") && trimmed.contains("\"Device\"") {
            in_nvidia_device = true;
            asked = false;
        }
        // The session's own head selection would hide every other output.
        if trimmed.starts_with("Option")
            && (trimmed.contains("\"ConnectedMonitor\"")
                || trimmed.contains("\"UseDisplayDevice\"")
                || trimmed.contains("\"MetaModes\""))
        {
            continue;
        }
        if in_nvidia_device && trimmed == "EndSection" {
            if !asked {
                out.push_str(&format!(
                    "    Option         \"ConnectedMonitor\" \"{PROBE_CONNECTED_MONITORS}\"\n"
                ));
                asked = true;
            }
            in_nvidia_device = false;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.replace(
        "\"AutoAddDevices\" \"false\"",
        "\"AutoAddDevices\" \"true\"",
    )
    .replace(
        "\"AutoEnableDevices\" \"false\"",
        "\"AutoEnableDevices\" \"true\"",
    )
}

fn store_cache(discovery_dir: &Path, heads: &[String], log_path: &Path) {
    let cache = DiscoveryCache {
        version: DISCOVERY_CACHE_VERSION,
        heads: heads.to_vec(),
        log_path: log_path.display().to_string(),
    };
    let Ok(bytes) = serde_json::to_vec_pretty(&cache) else {
        return;
    };
    let _ = fs::write(discovery_dir.join(DISCOVERY_CACHE_FILE), bytes);
}

/// The heads an earlier probe of this boot found (`store_cache`), when the
/// cache is Arcen's and every head is an NVIDIA `DFP-N` token.
fn load_cache(discovery_dir: &Path) -> Option<Vec<String>> {
    let text = fs::read_to_string(discovery_dir.join(DISCOVERY_CACHE_FILE)).ok()?;
    cached_heads(&text)
}

fn cached_heads(text: &str) -> Option<Vec<String>> {
    let cache: DiscoveryCache = serde_json::from_str(text).ok()?;
    let mut heads = cache.heads;
    heads.truncate(MAX_MULTI_MONITOR_COUNT);
    (cache.version == DISCOVERY_CACHE_VERSION
        && !heads.is_empty()
        && heads
            .iter()
            .all(|head| arcen_outputs::is_nvidia_dfp_head_token(head)))
    .then_some(heads)
}

/// A running X server (`Xorg`/`X`), by its process id.
fn running_x_server() -> Option<u32> {
    fs::read_dir("/proc").ok()?.flatten().find_map(|entry| {
        let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
        let comm = fs::read_to_string(entry.path().join("comm")).ok()?;
        matches!(comm.trim(), "Xorg" | "X").then_some(pid)
    })
}

fn is_executable(path: &Path) -> bool {
    path.is_file()
        && fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

fn timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restarted_pier_reads_this_boots_discovered_heads() {
        let cache = |version: u8, heads: &[&str]| {
            serde_json::to_string(&DiscoveryCache {
                version,
                heads: heads.iter().map(|head| (*head).to_owned()).collect(),
                log_path: "/run/arcen/sessions/discovery/probe.log".to_owned(),
            })
            .expect("json")
        };
        assert_eq!(
            cached_heads(&cache(1, &["DFP-0", "DFP-2", "DFP-4", "DFP-6"])),
            Some(
                ["DFP-0", "DFP-2", "DFP-4", "DFP-6"]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
        assert_eq!(cached_heads(&cache(2, &["DFP-0"])), None);
        assert_eq!(cached_heads(&cache(1, &[])), None);
        assert_eq!(cached_heads(&cache(1, &["DFP-0", "DP-1"])), None);
        assert_eq!(cached_heads("{"), None);
    }

    #[test]
    fn the_probe_asks_for_every_head_instead_of_the_sessions_one() {
        let template = "Section \"Device\"\n    Identifier \"Device0\"\n    Driver \"nvidia\"\n    Option \"ConnectedMonitor\" \"DFP-0\"\n    Option \"MetaModes\" \"DFP-0: nvidia-auto-select +0+0\"\nEndSection\nSection \"ServerFlags\"\n    Option \"AutoAddDevices\" \"false\"\nEndSection\n";
        let probe = probe_template(template);
        assert!(!probe.contains("MetaModes"));
        assert!(!probe.contains("\"ConnectedMonitor\" \"DFP-0\"\n"));
        assert_eq!(probe.matches(PROBE_CONNECTED_MONITORS).count(), 1);
        assert!(probe.contains("\"AutoAddDevices\" \"true\""));
    }
}
