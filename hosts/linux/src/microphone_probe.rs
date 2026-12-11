// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! `arcen-pier probe-microphone`: records the Arcen microphone source in the
//! signed-in user's audio server, as a recording application does, and says
//! whether it holds the headless Deck smoke's tone
//! (`arcen_media::audio::tone_check`).
//!
//! The microphone helper publishes the Deck's microphone as a per-user
//! `module-pipe-source` named `arcen_microphone_<generation>`. Run the probe
//! as that user, in their session (it needs their `XDG_RUNTIME_DIR`), while a
//! Deck streams `media-smoke --microphone-tone`. It only reads: it loads,
//! unloads and selects nothing.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use arcen_media::audio::tone_check::{ProbeRequest, ToneCheck, PROBE_USAGE};

/// The rate the probe asks the audio server to record at; the helper's
/// source is 48 kHz mono, so no conversion happens on the way.
const PROBE_RATE_HZ: u32 = 48_000;
const PACTL_TIMEOUT: Duration = Duration::from_secs(2);
/// How long `parec` may take to stop after the recording window.
const RECORDER_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_INVENTORY_BYTES: usize = 1024 * 1024;

/// `arcen-pier probe-microphone [...]`: 0 heard, 3 silent, 4 other sound,
/// 2 when nothing could be recorded.
pub fn probe_main(arguments: &[String]) -> ExitCode {
    if arguments
        .iter()
        .any(|argument| argument == "-h" || argument == "--help")
    {
        println!(
            "USAGE:\n  arcen-pier {PROBE_USAGE}\n\n\
             Records the Arcen microphone source (the helper's \
             arcen_microphone_<generation> pipe source) in your audio server and \
             checks it for the headless Deck smoke's tone \
             (media-smoke --microphone-tone). Run it as the signed-in user, in \
             their session, while the Deck streams. Needs pactl and parec \
             (PulseAudio or PipeWire-Pulse). \
             Exit 0 heard, 3 silent, 4 other sound, 2 no recording."
        );
        return ExitCode::SUCCESS;
    }
    let status = match ProbeRequest::parse(arguments) {
        Ok(request) => run(&request),
        Err(error) => {
            eprintln!("probe-microphone: {error}");
            2
        }
    };
    ExitCode::from(u8::try_from(status).unwrap_or(2))
}

fn run(request: &ProbeRequest) -> i32 {
    match record(request) {
        Ok((source, check)) => {
            let (line, status) = request.outcome(&source, &check.report());
            println!("{line}");
            status
        }
        Err(error) => {
            eprintln!("probe-microphone: {error}");
            2
        }
    }
}

fn record(request: &ProbeRequest) -> Result<(String, ToneCheck), String> {
    let pactl = tool("pactl")?;
    let inventory = bounded_output(
        Command::new(&pactl).args(["list", "short", "modules"]),
        PACTL_TIMEOUT,
    )?;
    let source = match arcen_sources(&inventory).as_slice() {
        [] => {
            return Err(
                "no Arcen microphone source in this user's audio server: is a Deck streaming \
                 its microphone to this session, and is this the signed-in user?"
                    .to_string(),
            )
        }
        [source] => source.clone(),
        several => {
            return Err(format!(
                "more than one Arcen microphone source ({}); refusing to guess",
                several.join(", ")
            ))
        }
    };
    let parec = tool("parec")?;
    let mut recorder = Command::new(parec)
        .arg(format!("--device={source}"))
        .args([
            "--raw",
            "--format=float32le",
            &format!("--rate={PROBE_RATE_HZ}"),
            "--channels=1",
            "--latency-msec=20",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("start parec: {error}"))?;
    let stdout = recorder
        .stdout
        .take()
        .ok_or_else(|| "parec gave no output pipe".to_string())?;
    let check = ToneCheck::new(PROBE_RATE_HZ).map_err(|error| format!("tone check: {error:?}"))?;
    let reader = std::thread::spawn(move || check_samples(stdout, check));
    std::thread::sleep(request.duration());
    let _ = recorder.kill();
    reap(&mut recorder, RECORDER_STOP_TIMEOUT)?;
    let check = reader
        .join()
        .map_err(|_| "the parec reader failed".to_string())??;
    if check.report().samples == 0 {
        return Err(format!("parec recorded nothing from {source}"));
    }
    Ok((source, check))
}

/// The helper's sources in `pactl list short modules`: a
/// `module-pipe-source` with the helper's exact source name form and its
/// description, the same identity the helper's recovery checks.
fn arcen_sources(inventory: &str) -> Vec<String> {
    inventory
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let _id = fields.next()?;
            if fields.next()? != "module-pipe-source" {
                return None;
            }
            let arguments = fields.next()?;
            let described = arguments.split_ascii_whitespace().any(|argument| {
                argument == "source_properties=device.description=Arcen_Microphone"
            });
            let name = arguments
                .split_ascii_whitespace()
                .find_map(|argument| argument.strip_prefix("source_name="))?;
            let generation = name.strip_prefix("arcen_microphone_")?;
            (described
                && !generation.is_empty()
                && generation.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| name.to_string())
        })
        .collect()
}

/// Feeds `parec --raw --format=float32le` output to the check as it
/// arrives, a sample split across reads included, until the pipe closes.
fn check_samples(mut stdout: impl Read, mut check: ToneCheck) -> Result<ToneCheck, String> {
    let mut buffer = [0_u8; 4096];
    let mut pending = 0;
    let mut samples = Vec::with_capacity(buffer.len() / 4);
    loop {
        let read = match stdout.read(&mut buffer[pending..]) {
            Ok(0) => return Ok(check),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("read parec: {error}")),
        };
        let filled = pending + read;
        let whole = filled - filled % 4;
        samples.clear();
        samples.extend(
            buffer[..whole]
                .chunks_exact(4)
                .map(|sample| f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]])),
        );
        check.push(&samples);
        buffer.copy_within(whole..filled, 0);
        pending = filled - whole;
    }
}

fn tool(name: &str) -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain([PathBuf::from("/usr/bin"), PathBuf::from("/bin")])
        .map(|directory| directory.join(name))
        .find(|candidate| is_executable(candidate))
        .ok_or_else(|| {
            format!("{name} not found: install the PulseAudio utilities (pulseaudio-utils)")
        })
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn bounded_output(command: &mut Command, timeout: Duration) -> Result<String, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("start pactl: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "pactl gave no output pipe".to_string())?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout
            .take(MAX_INVENTORY_BYTES as u64 + 1)
            .read_to_end(&mut bytes);
        read.map(|_| bytes)
    });
    let status = reap(&mut child, timeout)?;
    let bytes = reader
        .join()
        .map_err(|_| "the pactl reader failed".to_string())?
        .map_err(|error| format!("read pactl: {error}"))?;
    if !status.success() {
        return Err(format!(
            "pactl list short modules failed ({status}): is this the signed-in user, in their session?"
        ));
    }
    if bytes.len() > MAX_INVENTORY_BYTES {
        return Err("pactl module list is implausibly large".to_string());
    }
    String::from_utf8(bytes).map_err(|_| "pactl module list is not UTF-8".to_string())
}

/// Waits for `child` until `timeout`, then kills it and reports the overrun.
fn reap(child: &mut Child, timeout: Duration) -> Result<std::process::ExitStatus, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("a helper tool did not finish within {timeout:?}"));
            }
            Err(error) => return Err(format!("wait for a helper tool: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{arcen_sources, check_samples, PROBE_RATE_HZ};
    use arcen_media::audio::tone_check::ToneCheck;

    #[test]
    fn only_the_helpers_own_pipe_source_is_the_arcen_microphone() {
        let inventory = concat!(
            "1\tmodule-device-restore\t\n",
            "42\tmodule-pipe-source\tsource_name=someone_else file=/run/user/1000/other.pcm format=s16le rate=48000 channels=1 source_properties=device.description=Arcen_Microphone\n",
            "73\tmodule-pipe-source\tsource_name=arcen_microphone_77 file=/run/user/1000/arcen-microphone-77.pcm format=s16le rate=48000 channels=1 source_properties=device.description=Arcen_Microphone\n",
            "74\tmodule-pipe-source\tsource_name=arcen_microphone_78 file=/run/user/1000/x.pcm format=s16le rate=48000 channels=1 source_properties=device.description=Other\n",
            "75\tmodule-null-source\tsource_name=arcen_microphone_79 source_properties=device.description=Arcen_Microphone\n",
            "76\tmodule-pipe-source\tsource_name=arcen_microphone_x1 source_properties=device.description=Arcen_Microphone\n",
            "77\tmodule-pipe-source\tsource_name=arcen_microphone_ source_properties=device.description=Arcen_Microphone\n",
        );
        assert_eq!(arcen_sources(inventory), ["arcen_microphone_77"]);
        assert!(arcen_sources("").is_empty());
    }

    /// A reader that hands out its bytes a few at a time, so samples split
    /// across reads.
    struct Trickle(Vec<u8>, usize);

    impl std::io::Read for Trickle {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let end = (self.1 + 3).min(self.0.len()).min(self.1 + buffer.len());
            let count = end - self.1;
            buffer[..count].copy_from_slice(&self.0[self.1..end]);
            self.1 = end;
            Ok(count)
        }
    }

    #[test]
    fn the_recording_is_checked_as_it_arrives_split_samples_included() {
        let tone: Vec<f32> = (0..PROBE_RATE_HZ * 2)
            .map(|index| {
                (std::f64::consts::TAU * 1_000.0 * f64::from(index) / f64::from(PROBE_RATE_HZ))
                    .sin() as f32
                    * 0.25
            })
            .collect();
        let mut bytes: Vec<u8> = tone
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        bytes.extend_from_slice(&[0, 0]);
        let check =
            check_samples(Trickle(bytes, 0), ToneCheck::new(PROBE_RATE_HZ).unwrap()).unwrap();
        let mut whole = ToneCheck::new(PROBE_RATE_HZ).unwrap();
        whole.push(&tone);
        assert_eq!(check.report(), whole.report());
        assert_eq!(check.report().samples, u64::from(PROBE_RATE_HZ) * 2);
        assert!(check.report().tone_blocks > 0);
    }
}
