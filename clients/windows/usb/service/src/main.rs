// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! `arcen-usb-service.exe`: the Windows Deck's optional Arcen USB component
//! (ADR 0024).
//!
//! A `LocalSystem` service linking no UI, transport or media code. When the
//! verified Deck connects on its named pipe it swaps the attached, prepared
//! tablet to Microsoft's in-box `WinUSB` (per session, with transient trust),
//! re-runs the shared tablet admission on descriptors it read itself, serves
//! the Deck the same frames as the macOS helper, and puts the tablet's own
//! driver back when the Deck goes away. A claim journal undoes whatever a
//! crash left at the next start. Off Windows this is an empty program.
//!
//! ```text
//! arcen-usb-service                      run under the service control manager
//! arcen-usb-service console [--allow-client EXE]... [--allow-unnamed-capture] [--emulate]
//!                            [--lab-any-session]
//! arcen-usb-service recover              undo a crashed claim, then exit
//! arcen-usb-service uninstall            remove every trace (installer; service stopped)
//! arcen-usb-service repair-root          take over a ProgramData\Arcen a user made (installer)
//! arcen-usb-service status               prepared models, attached tablets, journal
//! arcen-usb-service claim-probe ID       claim one instance, read it, release it
//! ```

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

mod codec;
#[cfg(windows)]
mod win;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows_main::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("arcen-usb-service runs on Windows only");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
mod windows_main {
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::atomic::AtomicBool;

    use arcen_usb_bridge::winusb_package::TabletModel;
    use arcen_usb_bridge::{CapturedUsbDevice, UsbExporter};

    use arcen_usb_bridge::component_root::{FolderFacts, RootFolder};

    use crate::win::UNINSTALL_REPORT;
    use crate::win::at::{FILE_LIST_DIRECTORY, open_at, remove_tree_at};
    use crate::win::claim::{self, Package};
    use crate::win::common::{
        DELETE, SHARE_NO_DELETE, component_root, delete_if_empty, folder_facts, folder_path,
        handle_facts, hold_trusted_folder,
    };
    use crate::win::eventlog::{self, Event};
    use crate::win::runtime::{self, Config};
    use crate::win::{devices, repair, scm, secure_component_root, winusb};

    pub(crate) fn main() -> ExitCode {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.is_empty() {
            if scm::dispatch() {
                return ExitCode::SUCCESS;
            }
            eprintln!("arcen-usb-service: not started by the service control manager; see --help");
            return ExitCode::FAILURE;
        }
        // Run by the installer as SYSTEM: neither may depend on a folder a
        // user could have made, or an untrusted folder would strand the
        // install or the uninstall.
        match args[0].as_str() {
            "repair-root" => return repair_root(),
            "uninstall" => return finish(uninstall()),
            _ => {}
        }
        // Held (Arcen and USB open, not deletable) until this command ends.
        let held = match secure_component_root() {
            Ok(held) => held,
            Err(error) => {
                eprintln!("arcen-usb-service: {error} (run elevated)");
                return ExitCode::FAILURE;
            }
        };
        let root = held.path().to_path_buf();
        let outcome = match args[0].as_str() {
            "console" => console(root, &args[1..]),
            "recover" => {
                for line in claim::recover(&Config::installed(root).journal()) {
                    println!("{line}");
                }
                Ok(())
            }
            "status" => status(&Config::installed(root)),
            "claim-probe" => match args.get(1) {
                Some(instance) => claim_probe(&Config::installed(root), instance),
                None => Err("claim-probe needs a device instance ID".to_owned()),
            },
            _ => Err(format!(
                "unknown command {:?}; commands: console, recover, uninstall, repair-root, status, \
                 claim-probe",
                args[0]
            )),
        };
        finish(outcome)
    }

    fn finish(outcome: Result<(), String>) -> ExitCode {
        match outcome {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("arcen-usb-service: {error}");
                ExitCode::FAILURE
            }
        }
    }

    /// The installer's repair of a `ProgramData\Arcen` it did not make. Its
    /// outcome is in the event log; the installer goes on either way, and a
    /// folder it could not repair leaves the service running refused.
    fn repair_root() -> ExitCode {
        match repair::repair_root() {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("arcen-usb-service: repair refused: {error}");
                ExitCode::FAILURE
            }
        }
    }

    /// Removes every trace of the component. A folder that cannot be
    /// trusted is still removed (without following any link), but its
    /// claim journal is not acted on: the service never served from it.
    fn uninstall() -> Result<(), String> {
        let root = component_root();
        let arcen = folder_path(RootFolder::Arcen);
        // Arcen is opened once, as itself (never through a link), and held
        // without delete sharing for the whole step. Only when that handle
        // shows a trusted, plain folder, and USB opened relative to it is
        // trusted too, is anything below it read or deleted, and only
        // relative to the held handles. An untrusted Arcen was never used
        // by the component: nothing below it is opened, and the event log
        // records it.
        let held = hold_trusted_folder(&arcen, DELETE | FILE_LIST_DIRECTORY);
        let usb = held.as_ref().ok().map(|folder| {
            match open_at(folder, "USB", FILE_LIST_DIRECTORY, SHARE_NO_DELETE, None) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    (FolderFacts::Missing, None)
                }
                Err(error) => (
                    FolderFacts::Unreadable,
                    Some(format!("{}: {error}", root.display())),
                ),
                Ok(usb) => handle_facts(&usb, &root, true),
            }
        });
        let ours = usb
            .as_ref()
            .is_some_and(|(facts, _)| *facts == FolderFacts::Trusted);
        // The installed configuration (allowed-clients.txt, the journal) is
        // read only from a folder the component used.
        let journal = ours.then(|| Config::installed(root.clone()).journal());
        let (mut log, mut leftovers) = claim::uninstall(journal.as_ref());
        match (&held, &usb) {
            (Ok(folder), _) if ours => match remove_tree_at(folder, "USB") {
                Ok(()) => log.push(format!("removed {}", root.display())),
                Err(error) => {
                    log.push(format!("remove {}: {error}", root.display()));
                    leftovers.push(format!("directory {}", root.display()));
                }
            },
            (Ok(_), Some((facts, reason))) if *facts != FolderFacts::Missing => log.push(format!(
                "left {} in place, untouched: {} (the component never used it)",
                root.display(),
                reason.clone().unwrap_or_default()
            )),
            (Err(reason), _) if folder_facts(&arcen).0 != FolderFacts::Missing => log.push(format!(
                "{reason}: nothing below {} was opened or removed (the component never used it)",
                arcen.display()
            )),
            _ => {}
        }
        let held = held.ok();
        for line in &log {
            println!("{line}");
        }
        for leftover in &leftovers {
            println!("LEFTOVER {leftover}");
        }
        // The installer discards stdout: on failure, leave the list where a
        // supporter finds it after a rolled-back uninstall, in the trusted
        // Arcen only, and in the event log.
        let report = held.as_ref().map(|_| arcen.join(UNINSTALL_REPORT));
        if leftovers.is_empty() {
            if let Some(report) = &report {
                let _ = std::fs::remove_file(report);
            }
            // The installer lists no ProgramData\Arcen, so the last one out
            // removes it, through the held handle: only when it is empty (a
            // Pier's files keep it).
            if let Some(folder) = &held
                && delete_if_empty(folder).is_ok()
            {
                println!("removed the empty {}", arcen.display());
            }
            eventlog::write(
                Event::Uninstalled,
                &format!(
                    "The Arcen USB component was removed{}: {}",
                    if ours {
                        ""
                    } else {
                        " (its folder was not trusted; nothing in it was read or removed)"
                    },
                    log.join("; ")
                ),
            );
            println!("clean: no package, certificate or state of the component is left");
            Ok(())
        } else {
            if let Some(report) = &report {
                let text: String = leftovers
                    .iter()
                    .flat_map(|leftover| ["LEFTOVER ", leftover.as_str(), "\r\n"])
                    .collect();
                let _ = std::fs::write(report, text);
                println!("leftovers written to {}", report.display());
            }
            eventlog::write(
                Event::UninstallLeftovers,
                &format!(
                    "Removing the Arcen USB component left: {}{}",
                    leftovers.join("; "),
                    report
                        .as_ref()
                        .map(|report| format!(" (list in {})", report.display()))
                        .unwrap_or_default()
                ),
            );
            Err(format!("{} leftover(s)", leftovers.len()))
        }
    }

    fn console(root: PathBuf, args: &[String]) -> Result<(), String> {
        let mut config = Config::installed(root);
        config.echo = true;
        let mut allowed = Vec::new();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--allow-client" => {
                    allowed.push(PathBuf::from(
                        iter.next().ok_or("--allow-client needs a path")?,
                    ));
                }
                "--emulate" => config.emulate = true,
                "--allow-unnamed-capture" => {
                    config.silent = arcen_usb_bridge::component_ipc::SilentDeck::FirstTablet;
                }
                #[cfg(feature = "lab-emulate")]
                "--lab-any-session" => config.policy.any_session = true,
                other => return Err(format!("unknown console option {other:?}")),
            }
        }
        if !allowed.is_empty() {
            config.policy.allowed_images = allowed;
        }
        let stop = AtomicBool::new(false);
        runtime::run(&config, &stop);
        Ok(())
    }

    fn status(config: &Config) -> Result<(), String> {
        let models = Package::prepared_models(&config.packages());
        println!("prepared models: {}", models.len());
        for model in &models {
            println!("  {}", model.hardware_id());
        }
        for instance in devices::present_usb_instances()? {
            if let Some(model) = TabletModel::from_device_id(&instance) {
                println!(
                    "attached {instance} prepared={} driver={}",
                    models.contains(&model),
                    devices::driver_inf(&instance)?.unwrap_or_else(|| "(none)".to_owned())
                );
            }
        }
        println!("journal: {:?}", config.journal().load());
        Ok(())
    }

    /// Claims one instance, reads it through `WinUSB` and the shared
    /// admission, and releases it: the lab proof of one whole swap.
    fn claim_probe(config: &Config, instance: &str) -> Result<(), String> {
        let model = devices::hardware_ids(instance)?
            .iter()
            .find_map(|id| TabletModel::from_device_id(id))
            .ok_or("the device's hardware IDs name no USB device model")?;
        let package = Package::load(&config.packages(), model)?;
        println!("prior driver: {:?}", devices::driver_inf(instance)?);
        let started = std::time::Instant::now();
        let journal = config.journal();
        let path = claim::claim(&mut claim::exclusive(), &journal, &package, instance)?;
        println!("claimed in {} ms: {path}", started.elapsed().as_millis());
        let hook_journal = journal.clone();
        let hook_instance = instance.to_owned();
        let device = winusb::WinUsbDevice::open(
            &path,
            (model.vendor_id, model.product_id),
            false,
            Box::new(move |_| claim::release(&hook_journal, &hook_instance)),
        );
        match device {
            Ok(device) => {
                println!("facts: {:?}", device.facts().snapshot.id);
                match UsbExporter::new(Box::new(device)) {
                    Ok(exporter) => {
                        println!("admitted by the shared policy");
                        drop(exporter);
                    }
                    Err((refusal, outcome)) => {
                        println!("refused by the shared policy: {refusal} ({outcome:?})");
                    }
                }
            }
            Err(error) => {
                println!("open failed: {error}");
                claim::release(&journal, instance)?;
            }
        }
        println!(
            "released after {} ms; driver now: {:?}",
            started.elapsed().as_millis(),
            devices::driver_inf(instance)?
        );
        Ok(())
    }
}
