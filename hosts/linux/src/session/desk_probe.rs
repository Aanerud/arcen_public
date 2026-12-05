// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The desk's monitors before a login session Arcen creates takes the GPU
//! (ADR 0025 §10, #520): the Linux adapter.
//!
//! The session's X server forces its own heads (`ConnectedMonitor`), and
//! NVIDIA then detects nothing else: a monitor plugged into the
//! workstation would stay dark for the whole session. So, before that X
//! server starts and while no X server holds the GPU (the login-session
//! route requires it), `login-session` starts the packaged template once
//! with no head forced, on the session's own virtual terminal and display
//! number, and reads what the driver lit: each monitor's `RandR` output,
//! EDID, mode, place, rotation and the primary, and the driver's
//! type-based name for it (NV-CONTROL). The shared
//! `arcen_outputs::desk_layout::DeskLayout::from_probe` decides which are
//! the desk's monitors; that record is what the hand-back sets back.
//! Nothing here changes the host: the probe X server takes no input device,
//! listens on no TCP port and is stopped (SIGTERM, then SIGKILL) before
//! the session's own X server starts.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use arcen_outputs::desk_layout::{DeskLayout, ProbedMode, ProbedOutput};

use super::console::SessionDisplay;
use crate::logging::target;

/// How long the probe X server may take to answer.
const PROBE_READY: Duration = Duration::from_secs(6);
/// How long it may take to close after `SIGTERM`.
const PROBE_STOP_GRACE: Duration = Duration::from_secs(3);

/// What the desk showed before the session took the GPU.
#[derive(Debug, Clone, Default)]
pub(crate) struct DeskProbe {
    pub(crate) layout: DeskLayout,
    /// Each desk monitor's own EDID, by head (`DFP-N`).
    pub(crate) edids: HeadEdids,
}

/// The probe X server's configuration from the packaged template: every
/// line that would force or choose a head (`ConnectedMonitor`,
/// `UseDisplayDevice`, `MetaModes`, `CustomEDID`, `PreferredMode`) and the
/// configured `Virtual` removed, so the driver lights what is plugged in at
/// its own modes and arrangement. Input stays as the template has it (off).
pub(crate) fn probe_config(template: &str) -> String {
    let mut out = String::with_capacity(template.len());
    for line in template.lines() {
        let trimmed = line.trim_start();
        let words: Vec<&str> = trimmed.split_whitespace().collect();
        let chooses_head = words.first() == Some(&"Option")
            && matches!(
                words.get(1),
                Some(
                    &"\"ConnectedMonitor\""
                        | &"\"UseDisplayDevice\""
                        | &"\"MetaModes\""
                        | &"\"CustomEDID\""
                        | &"\"PreferredMode\""
                )
            );
        if chooses_head || words.first() == Some(&"Virtual") {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// One `Xauthority` entry for any host: family `FamilyWild`, display
/// `number`, `MIT-MAGIC-COOKIE-1` `cookie`.
fn xauthority_entry(number: u32, cookie: &[u8]) -> Vec<u8> {
    let display = number.to_string();
    let mut entry = 0xffff_u16.to_be_bytes().to_vec();
    for field in [&b""[..], display.as_bytes(), b"MIT-MAGIC-COOKIE-1", cookie] {
        let length = u16::try_from(field.len()).unwrap_or(u16::MAX);
        entry.extend_from_slice(&length.to_be_bytes());
        entry.extend_from_slice(field);
    }
    entry
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Each desk monitor's own EDID, by head (`DFP-N`).
type HeadEdids = Vec<(String, Vec<u8>)>;

/// The desk's outputs as the probe's `RandR` and NV-CONTROL read them.
fn read_probe(display: &SessionDisplay) -> Result<(Vec<ProbedOutput>, HeadEdids), String> {
    let connection = super::console::connect(display)?;
    let root = super::console_layout::root_of(&connection)?;
    let truth = super::console_layout::read_truth(&connection, root)?;
    let names = crate::display::nv_control::display_devices(&connection, 0)
        .map_err(|error| error.to_string())
        .and_then(|devices| {
            arcen_outputs::NvidiaRandrNames::from_driver(devices).map_err(|error| error.to_string())
        })?;
    let mut probed = Vec::new();
    let mut edids = Vec::new();
    for output in &truth.outputs {
        let head = names.head_of(&output.id).map(str::to_owned);
        if let (Some(head), Some(edid)) = (&head, &output.edid) {
            edids.push((head.clone(), edid.clone()));
        }
        probed.push(ProbedOutput {
            head,
            connected: true,
            has_edid: output.edid.is_some(),
            lit: output
                .mode
                .filter(|_| output.active)
                .map(|mode| ProbedMode {
                    width: mode.width,
                    height: mode.height,
                    refresh_mhz: mode.refresh_mhz,
                    x: output.x,
                    y: output.y,
                    rotation: output.rotation,
                }),
            primary: output.primary,
        });
    }
    Ok((probed, edids))
}

/// Reads the desk's monitors with a short-lived X server on `vt` and
/// `x_display` (both the session's, free until its own X server starts).
///
/// # Errors
///
/// When the template cannot be read, the X server does not start or
/// answer, or its outputs cannot be read: the session then starts as
/// before, without the desk's monitors.
pub(crate) fn probe(
    xorg_binary: &Path,
    template: &Path,
    runtime_root: &Path,
    x_display: &str,
    vt: u32,
) -> Result<DeskProbe, String> {
    let number = arcen_session::console_session::local_display_number(x_display)
        .ok_or_else(|| format!("{x_display} is not a local display"))?;
    let template_text = crate::display::nvidia_discovery::read_trusted_template(template)
        .map_err(|error| error.to_string())?;
    let (template_text, _) =
        crate::display::nvidia_discovery::resolve_xorg_template_gpu(template, &template_text);
    let dir: PathBuf = runtime_root.join(format!("desk-probe-{number}"));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|error| format!("{}: {error}", dir.display()))?;
    let result = probe_in(xorg_binary, &template_text, &dir, x_display, number, vt);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn probe_in(
    xorg_binary: &Path,
    template_text: &str,
    dir: &Path,
    x_display: &str,
    number: u32,
    vt: u32,
) -> Result<DeskProbe, String> {
    let config = dir.join("xorg.conf");
    write_private(&config, probe_config(template_text).as_bytes())
        .map_err(|error| format!("write the probe configuration: {error}"))?;
    let mut cookie = [0_u8; 16];
    getrandom(&mut cookie)?;
    let xauthority = dir.join("Xauthority");
    write_private(&xauthority, &xauthority_entry(number, &cookie))
        .map_err(|error| format!("write the probe X authority: {error}"))?;
    let mut server = Command::new(xorg_binary)
        .arg(x_display)
        .arg(format!("vt{vt}"))
        .arg("-config")
        .arg(&config)
        .arg("-logfile")
        .arg(dir.join("Xorg.log"))
        .arg("-auth")
        .arg(&xauthority)
        .args(["-noreset", "-novtswitch", "-nolisten", "tcp"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("start the probe X server: {error}"))?;
    let display = SessionDisplay {
        display: x_display.to_owned(),
        number,
        xauthority,
        uid: Some(0),
    };
    let started = Instant::now();
    let read = loop {
        if let Ok(Some(status)) = server.try_wait() {
            break Err(format!("the probe X server exited ({status})"));
        }
        if super::console::connect(&display).is_ok() {
            break read_probe(&display);
        }
        if started.elapsed() >= PROBE_READY {
            break Err("the probe X server did not answer in time".to_owned());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    stop(&mut server);
    let (outputs, edids) = read?;
    let layout = DeskLayout::from_probe(&outputs);
    let heads = layout.heads();
    let edids = edids
        .into_iter()
        .filter(|(head, _)| heads.contains(head))
        .collect();
    tracing::info!(
        target: target::SESSION,
        outputs = outputs.len(),
        desk = ?layout.monitors(),
        "the desk's monitors are read before the login session takes the GPU"
    );
    Ok(DeskProbe { layout, edids })
}

fn getrandom(buffer: &mut [u8]) -> Result<(), String> {
    use std::io::Read as _;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(buffer))
        .map_err(|error| format!("read random bytes: {error}"))
}

/// `SIGTERM`, so Xorg gives its terminal back in text mode, then
/// `SIGKILL` after [`PROBE_STOP_GRACE`].
fn stop(server: &mut std::process::Child) {
    if matches!(server.try_wait(), Ok(None)) {
        if let Ok(pid) = i32::try_from(server.id()) {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        let deadline = Instant::now() + PROBE_STOP_GRACE;
        while matches!(server.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = server.kill();
    let _ = server.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probe_forces_no_head_and_takes_no_input() {
        let template = include_str!("../../../../packaging/linux/arcen-xorg.conf");
        let config = probe_config(template);
        for chosen in [
            "\"ConnectedMonitor\"",
            "\"MetaModes\"",
            "\"CustomEDID\"",
            "\"UseDisplayDevice\"",
            "\"PreferredMode\"",
        ] {
            assert!(
                !config
                    .lines()
                    .any(|line| line.trim_start().starts_with("Option") && line.contains(chosen)),
                "{chosen}"
            );
        }
        assert!(!config
            .lines()
            .any(|line| line.trim_start().starts_with("Virtual")));
        assert!(
            config.contains("\"AutoAddDevices\" \"false\""),
            "no input device"
        );
        assert!(config.contains("Driver         \"nvidia\""));
    }

    #[test]
    fn the_probe_authority_holds_one_cookie_for_its_display() {
        let entry = xauthority_entry(7, &[0xab; 16]);
        assert_eq!(
            arcen_session::console_session::mit_magic_cookie(&entry, 7),
            Some(vec![0xab; 16])
        );
    }
}
