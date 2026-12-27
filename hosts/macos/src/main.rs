// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#![deny(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

#[allow(clippy::too_many_lines)]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("arcen-pier-macos {}", arcen_pier_macos::VERSION);
        println!("{}", arcen_pier_macos::SOURCE_OFFER);
        println!("Source: {}", arcen_pier_macos::SOURCE_URL);
        return ExitCode::SUCCESS;
    }
    if wants_general_help(&args) {
        println!(
            "Usage: arcen-pier-macos [--config PATH] [daemon|agent|serve|install-service|uninstall-service|validate-config|inventory|diagnose displays [--json]|permissions|diagnostics|probe-media|probe-input|probe-keyboard|probe-keymap|probe-clipboard|probe-cursor|probe-desk-privacy|probe-modes|probe-scroll|probe-audio|probe-microphone|register-audio-consent|core-audio-ready|request-permissions|new-host-cert|paired-peers [--directory DIR] list|revoke ID|revoke-all|support-bundle]"
        );
        return ExitCode::SUCCESS;
    }

    let (command, config_path, support_args) = match parse_args(&args[1..]) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    if command == "diagnose" {
        return diagnose(&support_args);
    }
    if command == "inventory" {
        return match arcen_pier_macos::displays::probe() {
            Ok(displays) => {
                let report = arcen_pier_macos::displays::InventoryReport::from_displays(displays);
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => {
                        println!("{json}");
                        ExitCode::SUCCESS
                    }
                    Err(error) => {
                        eprintln!("display inventory serialization failed: {error}");
                        ExitCode::FAILURE
                    }
                }
            }
            Err(error) => {
                eprintln!("display inventory failed: {error:?}");
                ExitCode::FAILURE
            }
        };
    }
    if command == "permissions" {
        let report = arcen_pier_macos::permissions::PermissionReport::from_snapshot(
            arcen_pier_macos::permissions::probe(),
        );
        return match serde_json::to_string_pretty(&report) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("permission report serialization failed: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if command == "install-service" || command == "uninstall-service" {
        return run_service(command, &support_args);
    }
    if command == "activate" {
        return run_activate(&support_args);
    }
    if command == "serve" {
        return run_serve(&support_args, &config_path);
    }
    if command == "daemon" {
        return run_daemon(&support_args, &config_path);
    }
    // The virtual HID helper a desktop agent starts. Owns one device and
    // reads reports; nothing else.
    if command == "hid-injector" {
        return match support_args.first().map(String::as_str) {
            None => arcen_pier_macos::input::virtual_keyboard::run_injector(),
            // The same child, owning a bridged tablet's devices (ADR 0022).
            #[cfg(feature = "native-tablet")]
            Some("--bridged-usb") if support_args.len() == 1 => {
                arcen_pier_macos::input::bridged_hid::run_bridged_injector(
                    arcen_pier_macos::input::bridged_hid::DriverCheck::Off,
                )
            }
            // A forwarded HID device's (ADR 0030): its drivers are checked.
            #[cfg(feature = "native-tablet")]
            Some("--bridged-usb")
                if support_args.get(1).map(String::as_str) == Some("--forwarded")
                    && support_args.len() == 2 =>
            {
                arcen_pier_macos::input::bridged_hid::run_bridged_injector(
                    arcen_pier_macos::input::bridged_hid::DriverCheck::BoundDrivers,
                )
            }
            #[cfg(not(feature = "native-tablet"))]
            Some("--bridged-usb") => {
                eprintln!(
                    "hid-injector: {}",
                    arcen_pier_macos::bridged_tablet::NOT_BUILT
                );
                ExitCode::FAILURE
            }
            Some(other) => {
                eprintln!("hid-injector: unknown argument: {other}");
                ExitCode::FAILURE
            }
        };
    }
    // The process that locks the session if the agent serving a Deck dies
    // (`lock_guard`). Started by the agent; nothing else.
    if command == arcen_pier_macos::lock_guard::SUBCOMMAND {
        return arcen_pier_macos::lock_guard::run(&support_args);
    }
    // What the HID system sees of a bridged tablet (ADR 0022). Lab builds
    // only: it sends the Wacom mode switch (a feature report) to the device,
    // so a shipped Pier must not contain it.
    #[cfg(feature = "lab-bridged-hid-probe")]
    if command == "probe-bridged-hid" {
        return arcen_pier_macos::bridged_hid_probe::run(&support_args);
    }
    // The session's keyboard-layout watcher (`host_keymap`): Text Input
    // Sources want a main thread, and the agent's belongs to its runtime.
    if command == "keymap-watch" {
        return arcen_pier_macos::input::layout::run_keymap_watch();
    }
    // This Mac's current layout as a Deck would be told it.
    if command == "probe-keymap" {
        return match arcen_pier_macos::input::layout::read_layout()
            .and_then(|notice| serde_json::to_string_pretty(&notice).ok())
        {
            Some(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            None => {
                eprintln!("probe-keymap: no keyboard layout could be read");
                ExitCode::FAILURE
            }
        };
    }
    if command == "virtual-display-child" {
        return match arcen_pier_macos::virtual_display::run_child_stdio() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("virtual-display-child: {error}");
                ExitCode::FAILURE
            }
        };
    }
    // The installer's launchd definitions, printed from the same code the
    // tests check, so the package cannot ship a hand-edited copy that drifts.
    if command == "launchd-plist" {
        return match support_args.first().map(String::as_str) {
            Some("daemon") => {
                print!(
                    "{}",
                    arcen_pier_macos::service::daemon_plist(
                        std::path::Path::new(arcen_pier_macos::service::PIER_PROGRAM),
                        std::path::Path::new(arcen_pier_macos::service::TLS_DIRECTORY),
                    )
                );
                ExitCode::SUCCESS
            }
            Some("agent") => {
                print!(
                    "{}",
                    arcen_pier_macos::service::agent_plist(std::path::Path::new(
                        arcen_pier_macos::service::AGENT_PROGRAM
                    ))
                );
                ExitCode::SUCCESS
            }
            _ => {
                eprintln!("launchd-plist needs daemon or agent");
                ExitCode::FAILURE
            }
        };
    }
    if command == "agent" {
        return run_agent(&support_args, &config_path);
    }
    if command == "new-host-cert" {
        return run_host_cert(&support_args);
    }
    if command == "paired-peers" {
        return match run_paired_peers(&support_args) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("paired-peers: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if command == "probe-keyboard" {
        return match arcen_pier_macos::input::probe_keyboard() {
            Ok(report) => {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(error) => {
                        eprintln!("probe serialization failed: {error}");
                        return ExitCode::FAILURE;
                    }
                }
                if report.usable {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(error) => {
                eprintln!("probe-keyboard failed: {error}");
                ExitCode::FAILURE
            }
        };
    }
    // Asks for the permissions rather than reporting them. This is what puts
    // the helper in Privacy & Security at all: TCC lists a subject only after
    // it has requested access, so a host that merely checks is invisible
    // there and an operator has nothing to switch on.
    if command == "request-permissions" {
        let snapshot = arcen_pier_macos::permissions::request();
        match serde_json::to_string_pretty(&snapshot) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("serialization failed: {error}");
                return ExitCode::FAILURE;
            }
        }
        // A refusal is a decision, not a failure of this command.
        return ExitCode::SUCCESS;
    }
    if command == "core-audio-ready" {
        // For the package scripts, after they restart Core Audio: succeeds
        // once Core Audio serves again with the Arcen microphone driver
        // loaded. A fresh process for every question, so a Core Audio
        // connection opened mid-restart is never asked twice.
        return if arcen_pier_macos::microphone_input::hal_device_published() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    if command == "register-audio-consent" {
        // macOS lists a subject under Privacy & Security only once it has
        // asked, and for system audio a Core Audio process tap is what asks.
        // There is no preflight call. Until something asks, the grant cannot
        // be given at all — which is why audio on an otherwise healthy host
        // stayed unavailable with no prompt to approve and nothing in the
        // pane to switch on.
        //
        // Deliberately its own command rather than something `serve` does.
        // Creating a tap holds the output device briefly, and doing that on
        // every launch would contend with the first session's own tap. Run it
        // once, from the account that will serve.
        return match arcen_pier_macos::audio::register_capture_consent() {
            arcen_pier_macos::audio::CaptureConsent::Registered => {
                println!(
                    "Asked for system audio capture. \"Arcen Agent Helper\" is now listed \
                     under System Settings > Privacy & Security > Screen & System Audio \
                     Recording; switch it on there, then run probe-audio to confirm samples \
                     arrive."
                );
                ExitCode::SUCCESS
            }
            arcen_pier_macos::audio::CaptureConsent::Unavailable => {
                eprintln!(
                    "No audio tap could be created, so there is nothing to grant. This host \
                     has no capturable output device, or the request was refused outright."
                );
                ExitCode::FAILURE
            }
        };
    }
    if command == "probe-microphone" {
        if support_args
            .iter()
            .any(|arg| arg == "-h" || arg == "--help")
        {
            eprintln!(
                "USAGE:\n  arcen-pier-macos {}\n\n\
                 Records the Arcen Microphone device as a recording application does \
                 and checks it for the headless Deck smoke's tone \
                 (media-smoke --microphone-tone). Run it from the served account's \
                 Aqua session; without the Microphone permission macOS records silence. \
                 Exit 0 heard, 3 silent, 4 other sound, 2 no recording.",
                arcen_media::audio::tone_check::PROBE_USAGE
            );
            return ExitCode::SUCCESS;
        }
        return match arcen_media::audio::tone_check::ProbeRequest::parse(&support_args) {
            Ok(request) => ExitCode::from(
                u8::try_from(arcen_pier_macos::microphone_probe::run(request)).unwrap_or(2),
            ),
            Err(error) => {
                eprintln!("probe-microphone: {error}");
                ExitCode::from(2)
            }
        };
    }
    if command == "probe-audio" {
        // Defaults to the policy the host actually ships: muted. An operator
        // checking whether audio works must be checking the configuration
        // they will run, not a laxer one.
        let playback = if support_args.iter().any(|arg| arg == "--audible") {
            arcen_session::pier_config::LocalPlayback::Audible
        } else {
            arcen_session::pier_config::LocalPlayback::Muted
        };
        let report = arcen_pier_macos::audio::probe(playback);
        match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("probe serialization failed: {error}");
                return ExitCode::FAILURE;
            }
        }
        return if report.usable {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    // Whether this signature may publish a virtual input device: the
    // entitlement is granted to a signing identity, not compiled in, so the
    // only honest answer is to try.
    if command == "probe-virtual-hid" {
        let support = arcen_pier_macos::virtual_hid::probe();
        println!(
            "virtual_hid={} uid={}",
            if support.is_available() {
                "available"
            } else {
                "refused"
            },
            arcen_pier_macos::service::current_uid()
        );
        if let Some(reason) = support.refusal() {
            println!("{reason}");
        }
        return if support.is_available() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    // What a Deck's Tablet support pen delivers to applications here, posted
    // through the session input path and read back from AppKit. Hovers only
    // unless --strokes. Lab builds only: it injects input under the agent's
    // Accessibility approval, so a shipped Pier must not contain it.
    #[cfg(feature = "lab-pen-probe")]
    if command == "probe-pen" {
        let options = match arcen_pier_macos::pen_probe::parse_options(&support_args) {
            Ok(options) => options,
            Err(message) => {
                eprintln!("{message}");
                return ExitCode::FAILURE;
            }
        };
        let evidence = arcen_pier_macos::pen_probe::probe(options);
        match serde_json::to_string_pretty(&evidence) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("probe serialization failed: {error}");
                return ExitCode::FAILURE;
            }
        }
        println!(
            "pen={}",
            if evidence.observed() {
                "observed"
            } else {
                "unobserved"
            }
        );
        return if evidence.observed() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    // What a generic virtual pen digitizer delivers to applications here,
    // read back from the events macOS posts. Hovers only; never presses.
    if command == "probe-pen-hid" {
        let evidence = arcen_pier_macos::virtual_hid::probe_pen();
        match serde_json::to_string_pretty(&evidence) {
            Ok(json) => println!("{json}"),
            Err(error) => {
                eprintln!("probe serialization failed: {error}");
                return ExitCode::FAILURE;
            }
        }
        println!(
            "pen_hid={} tablet_surface={}",
            if evidence.observed() {
                "observed"
            } else {
                "unobserved"
            },
            if evidence.carries_tablet_surface() {
                "carried"
            } else {
                "empty (Basic Tablet stays on CGEvent)"
            }
        );
        return if evidence.observed() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    // Types through the virtual HID keyboard exactly as a session does — the
    // entitled injector child, started by this process — so the whole path
    // is proven on a real desktop: "arcen hid ok", then Command-S.
    if command == "probe-virtual-keyboard" {
        return probe_virtual_keyboard();
    }
    if command == "probe-virtual-display" {
        let before = arcen_pier_macos::displays::probe().map_or(0, |displays| displays.len());
        match arcen_pier_macos::virtual_display::VirtualDisplay::create(2560, 1440, 60.0) {
            Ok(display) => {
                // Give the window server a moment to publish it before asking.
                std::thread::sleep(std::time::Duration::from_millis(1500));
                let after = arcen_pier_macos::displays::probe().unwrap_or_default();
                println!(
                    "created {}x{} id={}",
                    display.size().0,
                    display.size().1,
                    display.display_id()
                );
                println!("displays before={before} after={}", after.len());
                for entry in &after {
                    println!(
                        "  display {} {}x{}",
                        entry.display_id, entry.pixel_width, entry.pixel_height
                    );
                }
                println!("modes on the new display:");
                for (width, height) in
                    arcen_pier_macos::displays::available_modes(display.display_id())
                {
                    println!("  {width}x{height}");
                }
                return ExitCode::SUCCESS;
            }
            Err(error) => {
                eprintln!("virtual display unavailable: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    if command == "probe-scroll" {
        let Ok(displays) = arcen_pier_macos::displays::probe() else {
            eprintln!("probe-scroll: no display to scroll on");
            return ExitCode::FAILURE;
        };
        let Some(display) = displays.first() else {
            eprintln!("probe-scroll: no display to scroll on");
            return ExitCode::FAILURE;
        };
        let bounds = arcen_pier_macos::input::DesktopBounds::new(
            display.origin_x,
            display.origin_y,
            pixels_to_f64(display.pixel_width),
            pixels_to_f64(display.pixel_height),
        );
        return match arcen_pier_macos::input::probe_scroll(bounds, -5) {
            Ok(report) => {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(error) => eprintln!("probe-scroll: {error}"),
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("probe-scroll failed: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if command == "probe-modes" {
        let displays = match arcen_pier_macos::displays::probe() {
            Ok(displays) => displays,
            Err(error) => {
                eprintln!("probe-modes: {error:?}");
                return ExitCode::FAILURE;
            }
        };
        for display in &displays {
            println!(
                "display {} currently {}x{}",
                display.display_id, display.pixel_width, display.pixel_height
            );
            for (width, height) in arcen_pier_macos::displays::available_modes(display.display_id) {
                println!("  {width}x{height}");
            }
        }
        return ExitCode::SUCCESS;
    }
    // Desk privacy's facts on this Mac (ADR 0025 §5): which displays would go
    // dark, who the window server says posted the input it sees, and with
    // `--blank SECS [--capture]` the displays darkened for that long (and
    // the main display captured before and while dark). Run it from the Aqua
    // session at the Mac: it darkens the screens it is asked to.
    if command == "probe-desk-privacy" {
        return probe_desk_privacy(&support_args);
    }
    // Whether this host can follow the desktop's pointer (ADR 0029). It moves
    // the pointer in a lap and puts it back, unless `--passive`; `--pump`
    // runs the main run loop between samples; `--seconds N` (default 6).
    if command == "probe-cursor" {
        let options = match cursor_probe_options(&support_args) {
            Ok(options) => options,
            Err(message) => {
                eprintln!("probe-cursor: {message}");
                return ExitCode::from(2);
            }
        };
        let report = arcen_pier_macos::cursor_probe::probe(options);
        match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{json}"),
            Err(error) => eprintln!("probe-cursor: {error}"),
        }
        return if report.image_readable {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    if command == "probe-clipboard" {
        return match arcen_pier_macos::clipboard::probe() {
            Ok(report) => {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(error) => {
                        eprintln!("probe serialization failed: {error}");
                        return ExitCode::FAILURE;
                    }
                }
                if report.usable {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(error) => {
                eprintln!("probe-clipboard failed: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if command == "probe-input" {
        let displays = match arcen_pier_macos::displays::probe() {
            Ok(displays) => displays,
            Err(error) => {
                eprintln!("display inventory failed: {error:?}");
                return ExitCode::FAILURE;
            }
        };
        let Some(display) = displays.first() else {
            eprintln!("probe-input failed: no display to map coordinates onto");
            return ExitCode::FAILURE;
        };
        let bounds = arcen_pier_macos::input::DesktopBounds::new(
            display.origin_x,
            display.origin_y,
            pixels_to_f64(display.pixel_width),
            pixels_to_f64(display.pixel_height),
        );
        return match arcen_pier_macos::input::probe(bounds) {
            Ok(report) => {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(error) => {
                        eprintln!("probe serialization failed: {error}");
                        return ExitCode::FAILURE;
                    }
                }
                if report.usable {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(error) => {
                eprintln!("probe-input failed: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if command == "probe-media" {
        let options = match arcen_pier_macos::media_probe::parse_options(&support_args) {
            Ok(options) => options,
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        };
        return match arcen_pier_macos::media_probe::run(&options) {
            Ok(report) => {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(error) => {
                        eprintln!("probe serialization failed: {error}");
                        return ExitCode::FAILURE;
                    }
                }
                // A probe that ran but proved nothing usable must not report
                // success, or it becomes evidence for a capability we do not
                // actually have.
                if report.usable {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(error) => {
                eprintln!("probe-media failed: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let (config, startup) = match arcen_pier_macos::load_config(&config_path) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("configuration failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    if command == "validate-config" {
        println!("Pier configuration is valid.");
        println!("effective {}", startup.multi_monitor.summary());
        println!("effective {}", startup.logging.summary());
        let legacy_keys: Vec<&str> = startup
            .multi_monitor
            .legacy_keys
            .iter()
            .chain(&startup.logging.legacy_keys)
            .copied()
            .collect();
        if !legacy_keys.is_empty() {
            println!(
                "earlier platform keys in use (the common multi_monitor and logging keys replace them): {}",
                legacy_keys.join(", ")
            );
        }
        for notice in startup.multi_monitor.earlier_key_notices() {
            println!("warning: {notice}");
        }
        return ExitCode::SUCCESS;
    }
    if command == "diagnostics" {
        return match arcen_pier_macos::DiagnosticsReport::collect(&config, &startup) {
            Ok(report) => match serde_json::to_string_pretty(&report) {
                Ok(json) => {
                    println!("{json}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("diagnostics serialization failed: {error}");
                    ExitCode::FAILURE
                }
            },
            Err(error) => {
                eprintln!("diagnostics failed: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if command == "support-bundle" {
        return run_support_bundle(&support_args, &config, &startup);
    }

    let observability = match arcen_pier_macos::initialize_diagnostics(startup.profile) {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("diagnostic setup failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    let source = match startup.profile_source {
        arcen_session::pier_config::LoggingProfileSource::Level => "config_level",
        arcen_session::pier_config::LoggingProfileSource::LegacyVerbosity => {
            "config_legacy_verbosity"
        }
        arcen_session::pier_config::LoggingProfileSource::ProductionDefault => "production_default",
    };
    let sid = match arcen_telemetry::CorrelationId::new("macos-pier-startup") {
        Ok(sid) => sid,
        Err(error) => {
            eprintln!("startup correlation setup failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    let context = arcen_observability::LifecycleContext {
        sid,
        user: None,
        host: None,
        peer_addr: None,
        health_state: None,
    };
    // At every logging level: the profile and the effective operator
    // settings, each with its source.
    if let Err(error) = observability.handle().emit_effective_profile_with(
        startup.profile,
        source,
        arcen_session::operator_policy::effective_settings_fields(
            &startup.multi_monitor,
            &startup.logging,
        ),
        context,
    ) {
        eprintln!("startup profile record failed: {error}");
        return ExitCode::FAILURE;
    }
    arcen_pier_macos::report_operator_settings(&startup);
    match arcen_pier_macos::run(&config, &startup) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("macOS Pier stopped: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Starts the installed service and agents and proves they run, for the
/// package's `postinstall`. The exit status is the shared installer
/// transaction's verdict.
fn run_activate(arguments: &[String]) -> ExitCode {
    let mut agent_uids = Vec::new();
    let mut port = arcen_pier_macos::net::DEFAULT_PORT;
    let mut index = 0;
    while index < arguments.len() {
        let value = arguments.get(index + 1);
        match (arguments[index].as_str(), value) {
            ("--agent-uid", Some(value)) => match value.parse::<u32>() {
                Ok(uid) => agent_uids.push(uid),
                Err(_) => {
                    eprintln!("activate: --agent-uid needs a number, not {value:?}");
                    return ExitCode::FAILURE;
                }
            },
            ("--port", Some(value)) => match value.parse::<u16>() {
                Ok(parsed) => port = parsed,
                Err(_) => {
                    eprintln!("activate: --port needs a port number, not {value:?}");
                    return ExitCode::FAILURE;
                }
            },
            (other, _) => {
                eprintln!("activate: unknown or incomplete argument {other}");
                return ExitCode::FAILURE;
            }
        }
        index += 2;
    }
    if !arcen_pier_macos::service::is_root() {
        eprintln!("activate: must run as root");
        return ExitCode::FAILURE;
    }
    let plan = arcen_pier_macos::activation::ActivationPlan::installed(agent_uids, port);
    match arcen_pier_macos::activation::activate(
        &mut arcen_pier_macos::activation::SystemLaunchd,
        &plan,
    ) {
        Ok(report) => {
            for line in report {
                println!("Arcen Pier: {line}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Arcen Pier: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Runs `serve`: provisions material if needed, binds QUIC, and handshakes.
///
/// This is the command that makes the Mac reachable by a Deck.
/// Installs or removes the launchd service.
fn run_service(command: &str, arguments: &[String]) -> ExitCode {
    let mut program = std::env::current_exe()
        .unwrap_or_else(|_| std::path::PathBuf::from("/usr/local/bin/arcen-pier-macos"));
    let mut tls = std::path::PathBuf::from(arcen_pier_macos::host_cert::DEFAULT_DIRECTORY);
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--program" => {
                index += 1;
                let Some(path) = arguments.get(index) else {
                    eprintln!("--program requires a path");
                    return ExitCode::FAILURE;
                };
                program = std::path::PathBuf::from(path);
            }
            "--tls-directory" => {
                index += 1;
                let Some(path) = arguments.get(index) else {
                    eprintln!("--tls-directory requires a path");
                    return ExitCode::FAILURE;
                };
                tls = std::path::PathBuf::from(path);
            }
            other => {
                eprintln!("unknown {command} argument: {other}");
                return ExitCode::FAILURE;
            }
        }
        index += 1;
    }

    let outcome = if command == "install-service" {
        arcen_pier_macos::service::install(&program, &tls)
    } else {
        arcen_pier_macos::service::uninstall()
    };
    match outcome {
        Ok(()) => {
            if command == "install-service" {
                println!(
                    "installed {} running {}",
                    arcen_pier_macos::service::DAEMON_LABEL,
                    program.display()
                );
            } else {
                println!("removed {}", arcen_pier_macos::service::DAEMON_LABEL);
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{command}: {error}");
            ExitCode::FAILURE
        }
    }
}

#[allow(clippy::too_many_lines)]
/// Loads the QUIC server configuration from provisioned material.
///
/// # Errors
///
/// Returns a message naming the command that fixes it, because a missing
/// certificate is the most common first-run failure and an operator should not
/// have to guess.
fn load_server_config(
    directory: &std::path::Path,
) -> Result<
    (
        quinn::ServerConfig,
        std::sync::Arc<arcen_pier_macos::tls_material::TlsLifecycle>,
    ),
    String,
> {
    let paths = arcen_pier_macos::host_cert::MaterialPaths::in_directory(directory);
    arcen_pier_macos::net::served_material(&paths.certificate, &paths.key).map_err(|error| {
        format!(
            "serve: {error}\nRun `arcen-pier-macos new-host-cert --directory {}` first.",
            directory.display()
        )
    })
}

/// What `serve` was asked to do.
struct ServeOptions {
    directory: std::path::PathBuf,
    port: Option<u16>,
    once: bool,
    stream_frames: Option<u64>,
    local_playback: Option<arcen_session::pier_config::LocalPlayback>,
    /// How long to wait for the authenticated account to reach the console.
    first_login_timeout: std::time::Duration,
}

/// Parses `serve` arguments.
///
/// # Errors
///
/// Returns the message to show the operator when an argument is unusable.
fn parse_serve_options(arguments: &[String]) -> Result<ServeOptions, String> {
    let mut options = ServeOptions {
        directory: std::path::PathBuf::from(arcen_pier_macos::host_cert::DEFAULT_DIRECTORY),
        port: None,
        once: false,
        stream_frames: None,
        local_playback: None,
        first_login_timeout: arcen_pier_macos::console::DEFAULT_FIRST_LOGIN_TIMEOUT,
    };

    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--tls-directory" => {
                index += 1;
                let path = arguments
                    .get(index)
                    .ok_or_else(|| "--tls-directory requires a path".to_owned())?;
                options.directory = std::path::PathBuf::from(path);
            }
            "--port" => {
                index += 1;
                let value = arguments
                    .get(index)
                    .ok_or_else(|| "--port requires a number".to_owned())?;
                options.port = Some(
                    value
                        .parse()
                        .map_err(|_| format!("--port expects a number, got '{value}'"))?,
                );
            }
            // Accept one Deck and exit, so an end-to-end test can run without
            // a supervisor.
            "--once" => options.once = true,
            // Leave the host's own speakers working. Explicit because the
            // failure it permits — sound from an unattended machine — is not
            // something to enable by accident.
            "--audible" => {
                options.local_playback = Some(arcen_session::pier_config::LocalPlayback::Audible);
            }
            // Matches the Windows host's first_login_timeout_secs, so one
            // runbook covers both.
            "--first-login-timeout-secs" => {
                index += 1;
                let value = arguments
                    .get(index)
                    .ok_or_else(|| "--first-login-timeout-secs requires a number".to_owned())?;
                let secs: u64 = value.parse().map_err(|_| {
                    format!("--first-login-timeout-secs expects a number, got '{value}'")
                })?;
                options.first_login_timeout = std::time::Duration::from_secs(secs);
            }
            "--frames" => {
                index += 1;
                let value = arguments
                    .get(index)
                    .ok_or_else(|| "--frames requires a count".to_owned())?;
                options.stream_frames = Some(
                    value
                        .parse()
                        .map_err(|_| format!("--frames expects a number, got '{value}'"))?,
                );
            }
            other => return Err(format!("unknown serve argument: {other}")),
        }
        index += 1;
    }
    Ok(options)
}

/// Streams one authenticated desktop until the client leaves.
///
/// # Errors
///
/// The session summary on `SESSION_END` (#467): the Deck's build identity
/// from its `client_hello`, the monitors asked for and served, and what the
/// stream counted (committed-text messages, Caps Lock, worst health).
fn session_summary(
    handshake: &arcen_pier_macos::session::Handshake,
    stats: Option<&arcen_pier_macos::stream::StreamStats>,
) -> arcen_telemetry::SessionSummary {
    let deck =
        serde_json::from_str::<arcen_protocol::messages::ClientHelloMsg>(&handshake.client_hello)
            .ok()
            .and_then(|hello| hello.build_identity().ok().flatten());
    arcen_telemetry::SessionSummary {
        monitors_requested: Some(handshake.monitors_requested),
        monitors_served: stats.map(|stats| stats.monitors_served),
        text_commits: stats.map(|stats| stats.input.text_commits),
        caps_lock_used: stats.map(|stats| stats.input.caps_lock_used),
        worst_health: stats.and_then(|stats| stats.worst_health),
        ..arcen_telemetry::SessionSummary::default()
    }
    .with_deck(
        deck.as_ref().map(|identity| identity.product.as_str()),
        deck.as_ref().map(|identity| identity.version.as_str()),
    )
}

/// Returns the reason streaming stopped, when it stopped for a reason worth
/// reporting rather than the client simply disconnecting.
async fn serve_desktop(
    socket: &mut arcen_pier_macos::net::PierSocket,
    handshake: &arcen_pier_macos::session::Handshake,
    stream_frames: Option<u64>,
    telemetry: arcen_pier_macos::observability::HostTelemetry,
    session_id: arcen_telemetry::CorrelationId,
    microphone: Option<
        &mut arcen_pier_macos::microphone_input::MicrophoneIngress<
            arcen_pier_macos::microphone_input::NativeMicrophoneDevice,
        >,
    >,
    audio: Option<&mut arcen_pier_macos::audio::AudioCaptureSession>,
    audio_channel: Option<tokio::net::UnixStream>,
    desk_privacy: Option<arcen_pier_macos::desk_privacy::DeskPrivacyUpdates>,
    sent_frames: arcen_telemetry::SentFrames,
) -> Result<arcen_pier_macos::stream::StreamStats, Box<arcen_pier_macos::stream::StreamEnded>> {
    if let Some(multi_monitor) = handshake.multi_monitor.as_ref() {
        return serve_multi_desktop(
            socket,
            handshake,
            multi_monitor,
            stream_frames,
            telemetry,
            session_id,
            audio,
            desk_privacy,
            sent_frames,
        )
        .await;
    }
    // Separate providers per contract, chosen by the plan resolved at the
    // handshake. Not a flag on one capture path: Grading and the 8-bit path
    // have different surface formats and different copy costs, and the fast
    // path stays fast by not carrying the other one.
    // What the Deck asked to receive, which is not always this host's own
    // screen size. Input bounds below stay on the host geometry, because
    // pointer coordinates arrive normalised and are mapped onto the desktop
    // the pointer actually moves across.
    let width = handshake.capture_width as usize;
    let height = handshake.capture_height as usize;
    let display_id = handshake.display_id;
    // Host cursor means the compositor draws the pointer into the frame.
    // Local means the Deck draws it, with the desktop cursor's images when
    // this session sends them (ADR 0029), so the capture leaves it out.
    // `cursor_mode` is the settled authority: a Deck that asked for the
    // automatic cursor gets Local when this agent could read the cursor at
    // sign-in, and Host when it could not.
    let shows_cursor = handshake.cursor_mode == arcen_protocol::messages::CursorMode::Host;
    let capture = match handshake.plan.tier {
        arcen_media::session_plan::VideoTier::Standard => {
            arcen_pier_macos::capture::CaptureConfig::sdr(display_id, width, height, handshake.fps)
                .showing_cursor(shows_cursor)
        }
        arcen_media::session_plan::VideoTier::Grading => {
            arcen_pier_macos::capture::CaptureConfig::grading(
                display_id,
                width,
                height,
                handshake.fps,
            )
            .showing_cursor(shows_cursor)
            .stating_sdr_transfer(handshake.plan.transfer)
        }
        // Only resolved when the display being captured reported headroom
        // above SDR white; see the handshake's HDR desktop proof.
        arcen_media::session_plan::VideoTier::HighDynamicRange => {
            arcen_pier_macos::capture::CaptureConfig::hdr(display_id, width, height, handshake.fps)
                .showing_cursor(shows_cursor)
        }
    };
    if let Some(reason) = handshake.plan.degraded {
        eprintln!(
            "serving {:?} instead of what was requested: {reason:?}",
            handshake.plan.tier
        );
    }
    let streamed = arcen_pier_macos::stream::stream(
        socket,
        arcen_pier_macos::stream::StreamSession {
            capture,
            codec: handshake.codec,
            motion_priority: handshake.motion_priority,
            requested_pipeline: handshake.requested_pipeline,
            served_pipeline: handshake.active_pipeline.clone(),
            // The login window has no pasteboard: AppKit returns none, and
            // asking for one panicked the clipboard thread.
            clipboard: handshake.clipboard.filter(|_| !handshake.login_window),
            cursor_mode: handshake.cursor_mode,
            input_mode_results: handshake.input_mode_results.clone(),
            audio_channel,
            audio_encoding: arcen_pier_macos::stream::AudioEncoding::for_stream(handshake.audio),
            frame_budget: stream_frames,
            // The desktop being captured, which is not the host's own when a
            // display was arranged for this session. Pointer coordinates
            // arrive normalised against the picture and are mapped onto this;
            // using the host's own size while serving a larger arranged
            // display put every click three quarters of the way to where it
            // was aimed.
            //
            // The display's own rectangle in the space events are posted in,
            // points rather than pixels and at its real origin. The capture
            // size stands in only when the display cannot be read.
            input_bounds: arcen_pier_macos::displays::point_bounds(display_id).map_or_else(
                || {
                    arcen_pier_macos::input::DesktopBounds::new(
                        0.0,
                        0.0,
                        pixels_to_f64(width),
                        pixels_to_f64(height),
                    )
                },
                |(x, y, w, h)| arcen_pier_macos::input::DesktopBounds::new(x, y, w, h),
            ),
            telemetry,
            session_id,
            microphone,
            audio,
            path_signal_connection: socket.get_ref().path_signal_connection(),
            refine: handshake.refine,
            host_keymap: handshake.host_keymap,
            desk_privacy,
            sent_frames,
        },
    )
    .await;
    // On every ending, not only the clean one: a stream that capture or the
    // client ended has done exactly the work someone will want to read.
    let stats = match &streamed {
        Ok(stats) => stats,
        Err(ended) => &ended.stats,
    };
    print_stream_summary(stats);
    streamed
}

/// A stream not started because nobody read where the displays are: the Deck
/// is told the capture did not start (shared `StreamEnd`).
fn unread_places() -> Box<arcen_pier_macos::stream::StreamEnded> {
    Box::new(arcen_pier_macos::stream::StreamEnded {
        stats: arcen_pier_macos::stream::StreamStats::default(),
        error: arcen_pier_macos::stream::StreamError::Capture(
            arcen_pier_macos::capture::CaptureError::StartFailed(
                "the displays' places could not be read for input".to_owned(),
            ),
        ),
    })
}

/// The agent log's line for a single-display stream that ended. Its counts
/// are the stream's own `StreamStats`, which the `SESSION_END` summary
/// (`session_summary`) reads too. The audio packet count stays here, not in
/// that summary: `SESSION_INTERRUPTED` already carries the 16 fields an
/// event may have (`MAX_STRUCTURED_FIELDS`).
fn print_stream_summary(stats: &arcen_pier_macos::stream::StreamStats) {
    println!(
        "streamed {} frames ({} keyframes, {:.1} fps, {:.2} ms mean, {:.2} ms worst, \
         {} bytes); audio packets {}; input applied {}, out of order {}",
        stats.frames_sent,
        stats.keyframes,
        stats.sent_fps,
        stats.mean_frame_ms,
        stats.max_frame_ms,
        stats.bytes_sent,
        stats.audio_packets_sent,
        stats.input.applied,
        stats.input.out_of_order
    );
}

#[allow(clippy::too_many_arguments)]
async fn serve_multi_desktop(
    socket: &mut arcen_pier_macos::net::PierSocket,
    handshake: &arcen_pier_macos::session::Handshake,
    multi_monitor: &arcen_pier_macos::multi_monitor::MacOsMultiMonitorPlan,
    stream_frames: Option<u64>,
    telemetry: arcen_pier_macos::observability::HostTelemetry,
    session_id: arcen_telemetry::CorrelationId,
    audio: Option<&mut arcen_pier_macos::audio::AudioCaptureSession>,
    desk_privacy: Option<arcen_pier_macos::desk_privacy::DeskPrivacyUpdates>,
    sent_frames: arcen_telemetry::SentFrames,
) -> Result<arcen_pier_macos::stream::StreamStats, Box<arcen_pier_macos::stream::StreamEnded>> {
    let epoch =
        arcen_media::MediaStreamEpoch::new(multi_monitor.generation.get()).map_err(|error| {
            Box::new(arcen_pier_macos::stream::StreamEnded {
                stats: arcen_pier_macos::stream::StreamStats::default(),
                error: arcen_pier_macos::stream::StreamError::Encode(error.to_string()),
            })
        })?;
    let monitors = multi_monitor
        .monitors
        .iter()
        .map(|monitor| arcen_pier_macos::stream::RegionStreamPlan {
            capture: multi_capture_config(handshake.plan, monitor.fps, monitor).showing_cursor(
                handshake.cursor_mode == arcen_protocol::messages::CursorMode::Host,
            ),
            monitor_id: monitor.session_monitor_id,
            topology_generation: multi_monitor.generation,
            stream_epoch: epoch,
        })
        .collect();
    let streamed = arcen_pier_macos::stream::stream_multi(
        socket,
        arcen_pier_macos::stream::MultiStreamSession {
            monitors,
            codec: handshake.codec,
            motion_priority: handshake.motion_priority,
            requested_pipeline: handshake.requested_pipeline,
            served_pipeline: handshake.active_pipeline.clone(),
            // The login window has no pasteboard: AppKit returns none, and
            // asking for one panicked the clipboard thread.
            clipboard: handshake.clipboard.filter(|_| !handshake.login_window),
            cursor_mode: handshake.cursor_mode,
            input_mode_results: handshake.input_mode_results.clone(),
            audio_encoding: arcen_pier_macos::stream::AudioEncoding::for_stream(handshake.audio),
            frame_budget: stream_frames,
            input: arcen_pier_macos::input_session::InputMode::Region(
                arcen_pier_macos::input_session::RegionInputSession::new(
                    multi_monitor.applied_regions.clone(),
                    multi_monitor
                        .monitors
                        .iter()
                        .map(|monitor| {
                            (
                                monitor.session_monitor_id,
                                arcen_pier_macos::input::DesktopBounds::new(
                                    monitor.display.origin_x,
                                    monitor.display.origin_y,
                                    monitor.display.pixel_width as f64,
                                    monitor.display.pixel_height as f64,
                                ),
                            )
                        })
                        .collect(),
                ),
            ),
            telemetry,
            session_id,
            audio,
            path_signal_connection: socket.get_ref().path_signal_connection(),
            host_keymap: handshake.host_keymap,
            desk_privacy,
            sent_frames,
        },
    )
    .await;
    let stats = match &streamed {
        Ok(stats) => stats,
        Err(ended) => &ended.stats,
    };
    println!(
        "streamed {} region frames across {} monitors ({:.1} fps, {} bytes); audio packets {}",
        stats.frames_sent,
        multi_monitor.monitors.len(),
        stats.sent_fps,
        stats.bytes_sent,
        stats.audio_packets_sent
    );
    streamed
}

fn multi_capture_config(
    plan: arcen_media::session_plan::ResolvedVideoPlan,
    fps: u32,
    monitor: &arcen_pier_macos::multi_monitor::MacOsMonitorPlan,
) -> arcen_pier_macos::capture::CaptureConfig {
    match plan.tier {
        arcen_media::session_plan::VideoTier::Standard => {
            arcen_pier_macos::capture::CaptureConfig::sdr(
                monitor.display.display_id,
                monitor.display.pixel_width,
                monitor.display.pixel_height,
                fps,
            )
        }
        arcen_media::session_plan::VideoTier::Grading => {
            arcen_pier_macos::capture::CaptureConfig::grading(
                monitor.display.display_id,
                monitor.display.pixel_width,
                monitor.display.pixel_height,
                fps,
            )
            .stating_sdr_transfer(plan.transfer)
        }
        arcen_media::session_plan::VideoTier::HighDynamicRange => {
            arcen_pier_macos::capture::CaptureConfig::hdr(
                monitor.display.display_id,
                monitor.display.pixel_width,
                monitor.display.pixel_height,
                fps,
            )
        }
    }
}

/// Decides whether a session may be served, and takes the mute lease if so.
///
/// Two gates, both fail-closed.
///
/// The first is ownership: this Pier can only serve the desktop its own window
/// server session owns. Authenticating a different PAM-permitted account and
/// then handing over the console user's screen, input and pasteboard would be
/// a straightforward privilege escalation, so a mismatch is refused until real
/// session activation exists.
///
/// The second is privacy: local playback is silenced for the whole session
/// before anything is served, because someone beside this Mac hearing the
/// remote user is a failure whether or not audio is being transmitted. A mute
/// that cannot be established refuses the session rather than proceeding
/// quietly.
///
/// # Errors
///
/// Returns the reason the session must not proceed.
async fn admit_session(
    authenticated: &str,
    first_login_timeout: std::time::Duration,
) -> Result<(), String> {
    // The console owner is read from the system, not from this process's
    // environment: a service never runs as the person at the screen. The wait
    // exists because switching users at the machine is an ordinary thing to
    // do, and refusing instantly would make Fast User Switching unusable. It
    // is the same procedure the Windows host follows for a first interactive
    // login.
    let authenticated = authenticated.to_owned();
    let owner = arcen_pier_macos::blocking::run_exclusive(
        "arcen-macos-console-owner",
        &CONSOLE_OWNER_SLOT,
        console_owner_failure,
        move || {
            arcen_pier_macos::console::wait_for_console_owner(&authenticated, first_login_timeout)
                .map_err(|error| error.to_string())
        },
    )
    .await??;
    tracing::info!(
        target: "arcen::session",
        user = %owner,
        "serving the console session owned by the authenticated account"
    );

    Ok(())
}

fn console_owner_failure(failure: arcen_pier_macos::blocking::ExclusiveFailure) -> String {
    match failure {
        arcen_pier_macos::blocking::ExclusiveFailure::Busy => {
            "a previous console-owner check is still running".to_owned()
        }
        arcen_pier_macos::blocking::ExclusiveFailure::Spawn(error) => {
            format!("start console-owner worker: {error}")
        }
        arcen_pier_macos::blocking::ExclusiveFailure::Disconnected => {
            "console-owner worker did not complete".to_owned()
        }
    }
}

/// The logging profile the configuration asks for.
///
/// Read rather than pinned. `serve` used a constant `Info`, which meant the
/// one command that streams ignored `logging.level` entirely: setting it to
/// `debug` changed nothing, no debug record was ever written, and every
/// measurement taken to diagnose this host was taken at a verbosity nobody had
/// chosen.
///
/// A host that cannot read its configuration still serves, at the profile a
/// production host would want.
fn configured_profile(config_path: &std::path::Path) -> arcen_telemetry::OperationalProfile {
    arcen_pier_macos::load_config(config_path)
        .map_or(arcen_telemetry::OperationalProfile::Info, |(_, startup)| {
            startup.profile
        })
}

/// What every process that serves a desktop reads before it starts.
struct SessionHost {
    /// Kept alive for the life of the process; a service flushes it before
    /// it exits.
    observability: Option<arcen_observability::InstalledObservability>,
    telemetry: arcen_pier_macos::observability::HostTelemetry,
    file_config: arcen_pier_macos::PierFileConfig,
}

impl SessionHost {
    /// The policy a desktop-serving process advertises and enforces.
    ///
    /// Separate from loading, because only a desktop-serving process starts
    /// the media warm-up (`warmup::start`), and the network service, which
    /// never encodes, should not start VideoToolbox.
    fn session_policy(&self) -> Result<arcen_pier_macos::session::SessionPolicy, ExitCode> {
        arcen_pier_macos::session::SessionPolicy::from_config(&self.file_config).map_err(|error| {
            eprintln!("configuration failed: {error}");
            ExitCode::FAILURE
        })
    }
}

/// Opens the structured log and reads the configuration.
///
/// # Errors
///
/// Returns the exit code to use when the configuration cannot be used.
fn load_session_host(config_path: &std::path::Path) -> Result<SessionHost, ExitCode> {
    // `serve` is dispatched before the startup path that installs the
    // canonical runtime, so without this the one command that actually
    // streams would emit no structured records at all — exactly the command
    // whose frame rate and latency someone needs to read afterwards.
    //
    // A host that cannot open its log directory must still serve desktops:
    // losing telemetry is a degradation, and refusing to run because of it
    // would turn a logging fault into an outage. The failure is printed once
    // and the session continues with a disabled emitter.
    let observability =
        match arcen_pier_macos::initialize_diagnostics(configured_profile(config_path)) {
            Ok(runtime) => Some(runtime),
            Err(error) => {
                eprintln!("structured logging unavailable, continuing without it: {error}");
                None
            }
        };
    let telemetry = observability.as_ref().map_or_else(
        arcen_pier_macos::observability::HostTelemetry::disabled,
        |runtime| {
            arcen_pier_macos::observability::HostTelemetry::new(
                runtime.handle().clone(),
                Some(hostname()),
            )
        },
    );

    // Absent, explicitly named, and malformed are three different things, and
    // Linux already settled which is which in `hosts/linux/src/config.rs`:
    // absent at the default path is a default installation and uses defaults;
    // absent at a path the operator *named* is an error, because a typo must
    // not silently hand back defaults; malformed is always an error.
    //
    // These had been collapsed into one failure, and it turned every fresh
    // install into a crash loop — the installer wrote no `pier.json`, so the
    // agent refused to start, launchd restarted it on its throttle, and the
    // operator saw a connection time out against a host that had never once
    // listened.
    let file_config = match arcen_pier_macos::load_config(config_path) {
        Ok((config, startup)) => {
            arcen_pier_macos::report_operator_settings(&startup);
            config
        }
        Err(error)
            if arcen_pier_macos::is_missing_config(&error)
                && config_path == std::path::Path::new(arcen_pier_macos::DEFAULT_CONFIG_PATH) =>
        {
            eprintln!(
                "no configuration at {}; serving built-in defaults",
                config_path.display()
            );
            arcen_pier_macos::default_config()
        }
        Err(error) => {
            eprintln!("configuration failed: {error}");
            return Err(ExitCode::FAILURE);
        }
    };
    if file_config.video.qp_map.is_some() {
        tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            "video.qp_map is accepted but not supported by the macOS Pier VideoToolbox encoder"
        );
    }
    let (desk_private, desk_notes) = arcen_pier_macos::desk_privacy_startup_notes(&file_config);
    // Off, or a desk it cannot make private, at error level: every log
    // profile records it.
    for (index, note) in desk_notes.into_iter().enumerate() {
        if index == 0 && desk_private {
            tracing::info!(target: arcen_telemetry::names::target::SESSION, "{note}");
        } else {
            tracing::error!(target: arcen_telemetry::names::target::SESSION, "{note}");
        }
    }
    Ok(SessionHost {
        observability,
        telemetry,
        file_config,
    })
}

/// The address and port the configuration asks to listen on.
fn listen_address(
    file_config: &arcen_pier_macos::PierFileConfig,
    port: Option<u16>,
) -> (String, u16) {
    let port = port
        .or(file_config.listen.quic_port)
        .or(file_config.listen.port)
        .unwrap_or(arcen_pier_macos::net::DEFAULT_PORT);
    let host = file_config
        .listen
        .host
        .as_deref()
        .unwrap_or("0.0.0.0")
        .to_owned();
    (host, port)
}

fn run_serve(arguments: &[String], config_path: &std::path::Path) -> ExitCode {
    let options = match parse_serve_options(arguments) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let ServeOptions {
        directory,
        port,
        once,
        stream_frames,
        local_playback,
        first_login_timeout,
    } = options;

    let host_setup = match load_session_host(config_path) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let session_policy = match host_setup.session_policy() {
        Ok(policy) => policy,
        Err(code) => return code,
    };
    arcen_pier_macos::warmup::start();
    let local_playback = local_playback.unwrap_or(host_setup.file_config.audio.local_playback);
    let (host, port) = listen_address(&host_setup.file_config, port);
    // One process serves everything here, so the child is this executable.
    if let Ok(program) = std::env::current_exe() {
        arcen_pier_macos::bridged_tablet::set_injector_program(program);
    }

    let (config, tls) = match load_server_config(&directory) {
        Ok(loaded) => loaded,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };

    // Before the main thread is given to the runtime, and only from here:
    // NSApplication must be created on the main thread, and the cursor
    // accessors return NULL until it exists. Prohibited activation means no
    // Dock icon and no menu bar, so a background agent stays one.
    if !arcen_pier_macos::cursor_probe::connect_to_window_server() {
        tracing::warn!(
            target: arcen_telemetry::names::target::HID,
            "no window-server connection; cursor shapes will not be reported"
        );
    }

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("serve: start runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(serve_loop(
        config,
        tls,
        host,
        port,
        once,
        stream_frames,
        local_playback,
        first_login_timeout,
        session_policy,
        host_setup.telemetry,
        arcen_pier_macos::timezone_redirection_enabled(&host_setup.file_config),
    ))
}

/// How long the service holds an admitted Deck while the console session's
/// agent appears.
///
/// Long enough to cover an agent starting after a login or restarting after a
/// crash; short enough that a Deck asking for a desktop nobody is logged in to
/// is told so while the person is still looking at it.
const AGENT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a Deck whose change of account signed the other account out
/// waits for the login window's agent (within the shared `ENTRY_DEADLINE`).
const LOGIN_WINDOW_AGENT_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Runs the network service: the listener, the TLS key and admission, and no
/// desktop.
///
/// This is what launchd starts at boot as the service account. It survives
/// logout and user switching because it belongs to the machine rather than to
/// whoever is at the screen, and it hands each admitted Deck to the agent of
/// the session on the console.
fn run_daemon(arguments: &[String], config_path: &std::path::Path) -> ExitCode {
    let options = match parse_serve_options(arguments) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    // The service parses untrusted network input and holds the host key. It
    // has no reason to be able to rewrite the system.
    if arcen_pier_macos::service::is_root() && std::env::var_os("ARCEN_DAEMON_ALLOW_ROOT").is_none()
    {
        eprintln!(
            "daemon: refusing to run as root; launchd starts it as {}",
            arcen_pier_macos::service::SERVICE_ACCOUNT
        );
        return ExitCode::FAILURE;
    }
    let host_setup = match load_session_host(config_path) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let (host, port) = listen_address(&host_setup.file_config, options.port);
    let (config, tls) = match load_server_config(&options.directory) {
        Ok(loaded) => loaded,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("daemon: start runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let reconnect_window_secs = host_setup
        .file_config
        .auth
        .reconnect_window_secs
        .unwrap_or(arcen_session::direct_reconnect::DEFAULT_RECONNECT_WINDOW_SECONDS);
    // Exact still image: the grant offers the refine lane only when this
    // host may refine at all.
    let refine_allowed = arcen_pier_macos::refine::COMPILED
        && arcen_session::pier_config::LosslessRefinementSetting::resolve(
            host_setup.file_config.video.lossless_refinement,
        );
    // Off until the lab proves `_arcen` can verify another account's
    // password through PAM/OpenDirectory (#708 L26, #712 R5-03).
    let checks_sign_in = host_setup.file_config.platform.service_checks_sign_in;
    if checks_sign_in {
        tracing::info!(
            target: arcen_telemetry::names::target::AUTH,
            "platform.service_checks_sign_in: the service checks Deck passwords for signed-in \
             accounts and gives their agents a grant instead"
        );
    }
    // The administrator's `sharing` key (ADR 0037) is read again while a
    // session is served, so blocking it ends the shares that are live.
    let sharing_path = config_path.to_path_buf();
    let sharing_source: arcen_pier_macos::share::PolicySource = std::sync::Arc::new(move || {
        arcen_pier_macos::load_config(&sharing_path)
            .ok()
            .map(|(config, _)| config.sharing)
    });
    let paired = std::sync::Arc::new(
        arcen_pier_macos::relay::PairedPeers::new(
            std::sync::Arc::clone(&tls),
            options.directory.clone(),
        )
        .with_sharing(host_setup.file_config.sharing, Some(sharing_source)),
    );
    let code = runtime.block_on(daemon_loop(
        config,
        tls,
        paired,
        host,
        port,
        host_setup.telemetry,
        reconnect_window_secs,
        refine_allowed,
        checks_sign_in,
    ));
    // The stop record is written only once it is durable, inside the part of
    // the shutdown grant the departure leaves for it.
    if let Some(observability) = &host_setup.observability
        && let Err(error) = observability.flush(arcen_session::host_shutdown::STOP_RECORD_RESERVE)
    {
        eprintln!("daemon: structured log flush failed: {error}");
    }
    code
}

/// The daemon's `SIGTERM`, taken before the service listens so a stop that
/// arrives while it starts is still recorded. Without a handler launchd's
/// signal ends the process as it always did, with no stop record.
fn daemon_stop_signal() -> Option<tokio::signal::unix::Signal> {
    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .inspect_err(|error| {
            eprintln!("daemon: no stop record on SIGTERM ({error})");
        })
        .ok()
}

/// Resolves when the service manager asks the daemon to stop.
async fn daemon_stop_requested(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal {
        Some(signal) => {
            let _ = signal.recv().await;
        }
        None => std::future::pending().await,
    }
}

async fn daemon_loop(
    config: quinn::ServerConfig,
    tls: std::sync::Arc<arcen_pier_macos::tls_material::TlsLifecycle>,
    paired: std::sync::Arc<arcen_pier_macos::relay::PairedPeers>,
    host: String,
    port: u16,
    telemetry: arcen_pier_macos::observability::HostTelemetry,
    reconnect_window_secs: u32,
    refine_allowed: bool,
    checks_sign_in: bool,
) -> ExitCode {
    let started = std::time::Instant::now();
    let mut stop_signal = daemon_stop_signal();
    let address = match resolve_bind_addr(&host, port).await {
        Ok(address) => address,
        Err(error) => {
            eprintln!("daemon: {error}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match arcen_pier_macos::net::Listener::bind(address, config) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("daemon: {error}");
            return ExitCode::FAILURE;
        }
    };
    let socket_path = std::path::Path::new(arcen_pier_macos::relay::AGENT_SOCKET);
    let agent_listener = match arcen_pier_macos::relay::AgentRegistry::bind(socket_path) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("daemon: {error}");
            return ExitCode::FAILURE;
        }
    };
    let own_uid = arcen_pier_macos::service::current_uid();
    // Pinned to the installed helper when this is the installed service. A
    // service whose agent cannot be pinned (run by hand from a build tree,
    // or its own path unreadable) starts only when that is asked for
    // explicitly: a failed lookup never turns the check off (#712 R5-06).
    let expected_agent = std::env::current_exe()
        .ok()
        .and_then(|path| arcen_pier_macos::relay::expected_agent_program(&path));
    let expected_agent = match agent_pin(
        expected_agent,
        std::env::var_os(UNPINNED_AGENTS_ENV).is_some(),
    ) {
        Ok(Some(program)) => Some(program),
        Ok(None) => {
            eprintln!("daemon: {UNPINNED_AGENTS_ENV} is set; any local agent may register");
            None
        }
        Err(UnpinnedAgents) => {
            eprintln!(
                "daemon: cannot tell which agent may register (not running from the \
                     installed bundle); refusing to start. A service run by hand from a build \
                     tree sets {UNPINNED_AGENTS_ENV}=1"
            );
            return ExitCode::FAILURE;
        }
    };
    let _ = reconnect_window_secs;
    let Some(release_signed) = agent_signing_policy(expected_agent.is_some()) else {
        return ExitCode::FAILURE;
    };
    let registry = arcen_pier_macos::relay::AgentRegistry::new(
        (own_uid != 0).then_some(own_uid),
        expected_agent,
    );
    // A release-signed service accepts only the release-signed Agent Helper:
    // each registering socket's agent proves itself over the Mach service
    // below, whose kernel audit trailer names the sender (#712 R5-06).
    if release_signed {
        registry.require_release_signed_agents();
    } else {
        eprintln!(
            "daemon: this service is not release-signed; agents are pinned by the path of the \
             socket's last user only, which a forked holder of the socket can pass"
        );
    }
    registry.set_telemetry(telemetry.clone());
    // The service's minute `HEALTH_SNAPSHOT`: the worst state any attached
    // session committed, as its agent reports it, by the rule the Linux and
    // Windows Piers share (`ServiceHealth`).
    tokio::spawn({
        let registry = std::sync::Arc::clone(&registry);
        async move {
            let mut minute = tokio::time::interval(std::time::Duration::from_millis(
                arcen_observability::session_health::SNAPSHOT_INTERVAL_MS,
            ));
            minute.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick is at once, before any session could report.
            minute.tick().await;
            loop {
                minute.tick().await;
                registry.emit_service_health_snapshot();
            }
        }
    });
    // The Mach service first: it receives the agents' identity proofs.
    start_mach_service(release_signed);
    tokio::spawn(std::sync::Arc::clone(&registry).run(agent_listener));

    if let Some(fields) = arcen_telemetry::lifecycle_fields::service_start(
        "arcen-pier-macos",
        arcen_pier_macos::VERSION,
        std::process::id(),
    ) {
        telemetry.emit(
            arcen_telemetry::LifecycleEventKind::ServiceStart,
            &arcen_pier_macos::observability::SessionScope::service(
                arcen_telemetry::CorrelationId::from_uuid_v4_bytes(
                    arcen_pier_macos::observability::random_correlation_bytes(),
                ),
            ),
            fields,
            arcen_telemetry::names::target::HEALTH,
            "service start",
        );
    }
    watch_tls(tls, &telemetry);
    println!(
        "{}",
        arcen_pier_macos::startup_build_line(&arcen_pier_macos::build_identity())
    );
    match listener.local_addr() {
        Ok(bound) => println!(
            "listening on {bound}/udp; agents on {}",
            socket_path.display()
        ),
        Err(error) => {
            eprintln!("daemon: {error}");
            return ExitCode::FAILURE;
        }
    }

    tokio::select! {
        code = serve_decks(&listener, &registry, &paired, refine_allowed, checks_sign_in) => code,
        () = daemon_stop_requested(&mut stop_signal) => {
            // A Deck's session lives in its agent, which locks the desk when
            // the relay goes: the service ends no session and waits for none.
            if let Some(fields) =
                arcen_pier_macos::observability::service_stop_fields(started.elapsed())
            {
                telemetry.emit(
                    arcen_telemetry::LifecycleEventKind::ServiceStop,
                    &arcen_pier_macos::observability::SessionScope::service(
                        arcen_telemetry::CorrelationId::from_uuid_v4_bytes(
                            arcen_pier_macos::observability::random_correlation_bytes(),
                        ),
                    ),
                    fields,
                    arcen_telemetry::names::target::HEALTH,
                    "service stop",
                );
            }
            ExitCode::SUCCESS
        }
    }
}

/// Reports the served certificate and starts its lifecycle: `SIGHUP`
/// reloads it, and expiring and expired are reported as they happen, the
/// same events the Linux and Windows Piers emit.
fn watch_tls(
    tls: std::sync::Arc<arcen_pier_macos::tls_material::TlsLifecycle>,
    telemetry: &arcen_pier_macos::observability::HostTelemetry,
) {
    arcen_pier_macos::tls_material::emit(telemetry, tls.startup_events());
    let sink_telemetry = telemetry.clone();
    if let Err(error) = arcen_pier_macos::tls_material::spawn_watch(tls, move |events| {
        arcen_pier_macos::tls_material::emit(&sink_telemetry, events);
    }) {
        eprintln!("tls: no SIGHUP reload ({error}); restart the service to load new material");
    }
}

/// Admits Decks side by side and relays each to its desktop agent; returns
/// only when the endpoint closes.
async fn serve_decks(
    listener: &arcen_pier_macos::net::Listener,
    registry: &std::sync::Arc<arcen_pier_macos::relay::AgentRegistry>,
    paired: &std::sync::Arc<arcen_pier_macos::relay::PairedPeers>,
    refine_allowed: bool,
    checks_sign_in: bool,
) -> ExitCode {
    // Handshakes run side by side, each holding one of the shared
    // pre-sign-in places from its first packet until its control lane is
    // open, so a peer that never finishes delays nobody else.
    let handshakes =
        std::sync::Arc::new(arcen_session::session_admission::PreauthAdmission::default());
    let relays = std::sync::Arc::new(arcen_session::session_admission::PreauthAdmission::new(
        RELAY_LIMIT,
        arcen_session::session_admission::PREAUTH_PER_SOURCE,
    ));
    loop {
        let incoming = match listener.next_incoming().await {
            Ok(incoming) => incoming,
            Err(error) => {
                eprintln!("daemon: {error}");
                return ExitCode::FAILURE;
            }
        };
        let peer = incoming.remote_address();
        let handshake =
            match handshakes.try_enter_unproved(peer.ip(), incoming.remote_address_validated()) {
                Ok(place) => place,
                Err(arcen_session::session_admission::PreauthRefusal::AddressUnproved) => {
                    // A stateless Retry: a forged source cannot answer it, so
                    // it cannot hold another machine's places.
                    if let Err(error) = incoming.retry() {
                        error.into_incoming().refuse();
                    }
                    continue;
                }
                Err(refusal) => {
                    tracing::info!(
                        target: "arcen::net",
                        %peer,
                        reason = refusal.as_str(),
                        "QUIC connection refused before TLS: {refusal}"
                    );
                    incoming.refuse();
                    continue;
                }
            };
        let relays = std::sync::Arc::clone(&relays);
        let registry = std::sync::Arc::clone(registry);
        let paired = std::sync::Arc::clone(paired);
        tokio::spawn(async move {
            let admitted = arcen_pier_macos::net::Listener::admit(
                incoming,
                arcen_pier_macos::net::admission_deadline(),
            )
            .await;
            drop(handshake);
            let Some((mut deck, peer)) = admitted else {
                return;
            };
            // The one-session rule is the agent's, applied after the password.
            // The service only bounds how many Decks it relays at once, overall
            // and per address, so a silent peer holds one sign-in slot rather
            // than the whole host.
            match relays.try_enter(peer.ip()) {
                Ok(held)
                    if deck.lanes().peer_purpose()
                        == Some(arcen_protocol::lanes::LanePurpose::Share) =>
                {
                    // The place covers the attach check only (ADR 0037).
                    arcen_pier_macos::relay::serve_share_admitted(deck, &paired, peer.ip(), held)
                        .await;
                }
                Ok(held) => {
                    relay_one(deck, peer, registry, paired, refine_allowed, checks_sign_in).await;
                    drop(held);
                }
                Err(refusal) => {
                    eprintln!("refused {peer}: {refusal}");
                    let _ = arcen_pier_macos::net::refuse_lanes(
                        &mut deck,
                        "too many connections to this Mac right now; try again shortly",
                    )
                    .await;
                }
            }
        });
    }
}

/// Relays at once: one per agent sign-in slot. The service holds a Deck's
/// place for its whole relay, at most
/// [`arcen_session::session_admission::PREAUTH_PER_SOURCE`] from one source,
/// because the sign-in and the session both run in the console user's agent.
const RELAY_LIMIT: usize = AGENT_SIGN_IN_SLOTS;

/// The console records' disagreement after fast user switching, read off the executor.
async fn console_contradiction() -> Option<u32> {
    tokio::task::spawn_blocking(arcen_pier_macos::console::console_contradiction)
        .await
        .ok()
        .flatten()
}

fn contradiction_refusal(peer: std::net::SocketAddr, uid: u32) -> String {
    tracing::error!(
        target: arcen_telemetry::names::target::SESSION,
        %peer,
        uid,
        "console records disagree; refusing the Deck (fast user switching is not supported)"
    );
    arcen_pier_macos::console::contradiction_refusal(uid)
}

/// Hands one admitted Deck to the console session's agent and relays it.
///
/// A confirmed change of account (`handover`) signs the other account out
/// and hands the same Deck to the login window's agent next, with the
/// credentials it already gave.
async fn relay_one(
    mut deck: arcen_transport::quic::SessionLaneSocket,
    peer: std::net::SocketAddr,
    registry: std::sync::Arc<arcen_pier_macos::relay::AgentRegistry>,
    paired: std::sync::Arc<arcen_pier_macos::relay::PairedPeers>,
    refine_allowed: bool,
    checks_sign_in: bool,
) {
    // A peer that stated a purpose in its opening preface (a status question,
    // a pairing, a broker's proof) is served here, before any agent is
    // attached, started or woken (ADR 0033, ADR 0036). An ordinary Deck states
    // none: this returns at once, with no read and no timer.
    let purpose = deck.lanes().peer_purpose().unwrap_or_default();
    if arcen_pier_macos::relay::serve_peer_purpose(
        &mut deck,
        &(std::sync::Arc::clone(&paired), checks_sign_in),
        &registry,
        peer.ip(),
        purpose,
    )
    .await
    {
        return;
    }
    let mut connection = None;
    let mut replay = None;
    loop {
        // After a sign-out the login window's agent starts with the login
        // window's new session, which takes longer than a returning one.
        let wait = if replay.is_some() {
            LOGIN_WINDOW_AGENT_WAIT
        } else {
            AGENT_WAIT
        };
        let attached = if let Some(uid) = console_contradiction().await {
            Err(contradiction_refusal(peer, uid))
        } else {
            registry
                .attach_checking(
                    arcen_pier_macos::console::console_holder,
                    &peer.to_string(),
                    wait,
                    checks_sign_in,
                )
                .await
        };
        // A switch during the agent wait can hand the Deck to the login window's agent.
        let attached = match attached {
            Ok(attached)
                if attached.agent.kind
                    == arcen_session::agent_relay::DesktopSessionKind::LoginWindow =>
            {
                match console_contradiction().await {
                    Some(uid) => {
                        registry.end_session(attached.session);
                        Err(contradiction_refusal(peer, uid))
                    }
                    None => Ok(attached),
                }
            }
            other => other,
        };
        let attached = match attached {
            Ok(attached) => attached,
            Err(reason) => {
                if let Some(connection) = connection {
                    let _ = registry.handover().login_finished(connection, false);
                }
                eprintln!("refused {peer}: {reason}");
                let _ = arcen_pier_macos::net::refuse_lanes(&mut deck, &reason).await;
                return;
            }
        };
        let arcen_pier_macos::relay::AttachedAgent {
            stream: agent,
            agent: parked,
            session,
            audio_channel,
            checks_sign_in: agent_checks,
        } = attached;
        tracing::info!(
            target: "arcen::relay",
            %peer,
            session,
            uid = parked.uid,
            kind = ?parked.kind,
            "relaying a Deck to its desktop agent"
        );
        let agent_uid = (parked.kind == arcen_session::agent_relay::DesktopSessionKind::User)
            .then_some(parked.uid);
        // The Deck's first sign-in passes the service's throttle; the
        // credentials it gave again at the login window were counted then.
        // A person's agent is given only that person's credentials (#712
        // R5-03). The gate stays on every pass: on a replayed sign-in the
        // Deck has answered once, so an `auth_response` it sends now ends
        // the relay unforwarded, and an agent told the service checks the
        // sign-in counts as signed in only with the service's grant.
        let gate = Some(
            arcen_pier_macos::relay::SignInGate::new(
                &arcen_pier_macos::relay::SERVICE_AUTH_THROTTLE,
                Some(peer.ip()),
            )
            .serving(agent_uid.map(arcen_pier_macos::relay::ServedBy::resolve))
            // The agent was told the service checks this sign-in: the gate
            // must, and a proved other account goes to the hand-over here.
            .checking(agent_checks, true)
            .paired(std::sync::Arc::clone(&paired), checks_sign_in)
            .replayed(replay.is_some()),
        );
        let sign_in = gate
            .as_ref()
            .map(arcen_pier_macos::relay::SignInGate::progress);
        let quic = deck.lanes().connection().clone();
        // One lane per role; the lane setup already keeps the send
        // window interactive, so the agent's writes feel the path.
        let relayed = arcen_pier_macos::relay::relay_lanes_handover(
            deck,
            agent,
            session,
            Some(audio_channel),
            true,
            refine_allowed,
            gate,
            Some(arcen_pier_macos::relay::HandoverRelay {
                registry: std::sync::Arc::clone(&registry),
                agent_uid,
                connection: *connection.get_or_insert(session),
                peer: peer.to_string(),
                replay: replay.take(),
            }),
        )
        .await;
        registry.end_session(session);
        if let Some(sign_in) = &sign_in {
            registry.record_before_sign_in(sign_in, &quic, &peer.to_string());
        }
        // A Deck that may have signed an account in at the login window:
        // the service follows the sign-in to that account's agent (#595).
        registry.login_window_detached(session);
        let relayed = match relayed {
            arcen_pier_macos::relay::RelayOutcome::SignIn {
                deck: continuing,
                auth_response,
            } => {
                tracing::info!(
                    target: "arcen::relay",
                    %peer,
                    "the other account signed out; the Deck signs in at the login window"
                );
                deck = continuing;
                replay = Some(auth_response);
                continue;
            }
            arcen_pier_macos::relay::RelayOutcome::Ended(relayed) => relayed,
        };
        match relayed {
            Ok(stats) => tracing::info!(
                target: "arcen::relay",
                %peer,
                to_agent = stats.to_agent,
                to_deck = stats.to_deck,
                side_channel_audio = stats.side_channel_audio,
                video_dropped = stats.lanes.video_dropped,
                audio_dropped = stats.lanes.audio_dropped,
                keyframe_requests = stats.lanes.keyframe_requests,
                bulk_dropped = stats.lanes.bulk_dropped,
                clipboard_failed = stats.lanes.clipboard_failed,
                usb_records = stats.lanes.usb_records,
                usb_dropped = stats.lanes.usb_dropped,
                "relay ended"
            ),
            Err(error) => tracing::info!(
                target: "arcen::relay",
                %peer,
                %error,
                "relay ended by the transport"
            ),
        }
        return;
    }
}

/// Runs a desktop agent: capture, input, pasteboard and audio for the session
/// it was started in, reached through the network service.
///
/// launchd starts one in every graphical session. It holds no key and binds
/// no port, so a second user logging in no longer fights the first for them,
/// and it serves only its own account.
fn run_agent(arguments: &[String], config_path: &std::path::Path) -> ExitCode {
    // launchd starts a LoginWindow agent as root, and a user's agent as that
    // user; which session this is follows from that, and a flag can only
    // confirm it.
    let mut kind = if arcen_pier_macos::service::current_uid() == 0 {
        arcen_session::agent_relay::DesktopSessionKind::LoginWindow
    } else {
        arcen_session::agent_relay::DesktopSessionKind::User
    };
    for argument in arguments {
        match argument.as_str() {
            "--login-window" => kind = arcen_session::agent_relay::DesktopSessionKind::LoginWindow,
            other => {
                eprintln!("unknown agent argument: {other}");
                return ExitCode::FAILURE;
            }
        }
    }
    arcen_pier_macos::service::redirect_stderr_to_user_log();
    let host_setup = match load_session_host(config_path) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let local_playback = host_setup.file_config.audio.local_playback;
    let mut session_policy = match host_setup.session_policy() {
        Ok(policy) => policy,
        Err(code) => return code,
    };
    // Off this thread: the first encoder and the first Core Audio call can
    // wait on `coreaudiod` for as long as it is wedged, and this thread
    // registers the agent and serves its Decks (#597).
    arcen_pier_macos::warmup::start();
    // The login window takes virtual HID only, whatever the configuration
    // says: there the first CGEvent a root agent created blocked forever
    // inside SkyLight and froze the session with it.
    let program = arcen_pier_macos::service::PIER_PROGRAM;
    let backend = if kind == arcen_session::agent_relay::DesktopSessionKind::LoginWindow {
        arcen_pier_macos::input::InputBackend::VirtualHidOnly(program)
    } else {
        match host_setup.file_config.platform.input_backend {
            arcen_pier_macos::InputBackendChoice::VirtualHid => {
                arcen_pier_macos::input::InputBackend::VirtualKeyboard(program)
            }
            arcen_pier_macos::InputBackendChoice::Coregraphics
            | arcen_pier_macos::InputBackendChoice::Auto => {
                arcen_pier_macos::input::InputBackend::CoreGraphics
            }
        }
    };
    arcen_pier_macos::input::set_input_backend(backend);
    // Native tablet's devices belong to the installed Pier's entitled child.
    arcen_pier_macos::bridged_tablet::set_injector_program(program.into());
    // A user's agent serves that user alone. The login window belongs to
    // nobody yet: any account that authenticates may see it and sign in.
    session_policy.serving_uid = (kind == arcen_session::agent_relay::DesktopSessionKind::User)
        .then(arcen_pier_macos::service::current_uid);
    session_policy.login_window =
        kind == arcen_session::agent_relay::DesktopSessionKind::LoginWindow;
    session_policy.account_switch_relay =
        kind == arcen_session::agent_relay::DesktopSessionKind::User;

    // At the login window launchd starts this agent as soon as the session
    // exists, which can be before its window server does. Measured on the lab:
    // an agent started in the same second as loginwindow found no window
    // server and no display, stayed that way, and refused every Deck with
    // "inventory is empty" until it was restarted. So wait for a display
    // before offering this desktop to anyone.
    // Without a window server there is nothing to serve. Measured at the login
    // window: a process whose first connection failed never connected, even a
    // minute later, while a fresh process started then connected at once. So
    // exit and let launchd start a fresh one rather than offer a desktop that
    // does not exist.
    //
    // A user session has had its window server since before its agent ran,
    // and one that cannot read the cursor still streams without cursor
    // shapes, so it is not held to this. The connection is still made: it is
    // what creates the NSApplication cursor shapes need.
    if kind == arcen_session::agent_relay::DesktopSessionKind::LoginWindow {
        if !wait_for_the_window_server(kind) {
            eprintln!("agent: no window server yet; exiting so launchd starts a fresh agent");
            return ExitCode::from(75);
        }
    } else if !arcen_pier_macos::cursor_probe::connect_to_window_server() {
        tracing::warn!(
            target: arcen_telemetry::names::target::HID,
            "no window-server connection; cursor shapes will not be reported"
        );
    }
    // A Deck the agent before this one was serving when it died: the
    // session is locked before this agent serves anything (GAP-048).
    if let Some(uid) = session_policy
        .serving_uid
        .filter(|_| !session_policy.login_window)
    {
        // `privacy.desk = "required"` holds the desk dark until the
        // session locks, as the agent that died would have. A record that
        // says its desk was required is held so whatever this reads now
        // (R4-02); this configured desk decides only for a record without
        // that line.
        let policy = session_policy.desk_privacy;
        let desk = arcen_session::console_session::lock_wait::WaitingDesk::new(
            policy.enabled(),
            policy
                .required()
                .then_some(arcen_session::console_session::desk_privacy::DeskPrivacyPlan::Required),
        );
        let _ = arcen_pier_macos::lock_guard::recover_at_start(uid, desk);
    }
    if arcen_pier_macos::timezone::supported_in_this_process(session_policy.login_window) {
        restore_stale_agent_timezone("startup");
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("agent: start runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    // Only a host that will ever tap needs the System Audio Recording answer.
    let ask_audio_consent = host_setup.file_config.audio.enabled || local_playback.requires_mute();
    runtime.block_on(agent_loop(
        kind,
        local_playback,
        ask_audio_consent,
        session_policy,
        host_setup.telemetry,
        arcen_pier_macos::timezone_redirection_enabled(&host_setup.file_config),
    ))
}

/// `probe-cursor`'s options: `--passive`, `--pump`, `--seconds N`.
fn cursor_probe_options(
    args: &[String],
) -> Result<arcen_pier_macos::cursor_probe::ProbeOptions, String> {
    let mut options = arcen_pier_macos::cursor_probe::ProbeOptions::default();
    let mut args = args.iter();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--passive" => options.sweep = false,
            "--pump" => options.pump_run_loop = true,
            "--seconds" => {
                let seconds = args
                    .next()
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|seconds| (1..=60).contains(seconds))
                    .ok_or_else(|| "--seconds needs a whole number from 1 to 60".to_owned())?;
                options.sample_for = std::time::Duration::from_secs(seconds);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(options)
}

/// How long an agent that just connected is given to find its owner at the
/// console. The service only offers it a Deck while its session is on screen,
/// so this covers the moment of a switch rather than a first login.
const AGENT_CONSOLE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Connects to the window server and waits until it reports a display, for a
/// few seconds. Returns whether both are available.
///
/// A process cannot list displays before it has a window-server connection,
/// so the connection is retried first; the display check follows it.
fn wait_for_the_window_server(kind: arcen_session::agent_relay::DesktopSessionKind) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    let mut connected = false;
    loop {
        connected = connected || arcen_pier_macos::cursor_probe::connect_to_window_server();
        let has_display =
            arcen_pier_macos::displays::probe().is_ok_and(|displays| !displays.is_empty());
        if connected && has_display {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            eprintln!(
                "agent: window server connected={connected}, display={has_display} ({kind:?})"
            );
            return connected && has_display;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

/// What an agent needs to open a session's audio side channel.
#[derive(Debug, Clone, Copy)]
struct AudioChannelRequest {
    kind: arcen_session::agent_relay::DesktopSessionKind,
    service_uid: Option<u32>,
    session: u64,
    /// The service checks this Deck's password and grants the sign-in
    /// (`ServiceMessage::Attach::checks_sign_in`).
    checks_sign_in: bool,
}

/// Starts the service's Mach receiver: the microphone hub, and the agents'
/// identity proofs, which a release-signed service requires.
fn start_mach_service(release_signed: bool) {
    match arcen_pier_macos::microphone_input::MicrophoneHub::start() {
        Ok(hub) => {
            let _hub = Box::leak(Box::new(hub));
            eprintln!("daemon: microphone and agent identity Mach service ready");
        }
        Err(error) => {
            eprintln!("daemon: microphone and agent identity Mach service unavailable: {error:?}");
            if release_signed {
                eprintln!("daemon: no agent can prove its identity, so none will register");
            }
        }
    }
}

/// Set by a developer to run the service from a build tree, where there is
/// no installed Agent Helper to pin agents to.
const UNPINNED_AGENTS_ENV: &str = "ARCEN_DAEMON_ALLOW_UNPINNED_AGENTS";

/// A service that cannot pin its agents and was not asked to run unpinned.
#[derive(Debug, PartialEq, Eq)]
struct UnpinnedAgents;

/// The program agents are pinned to: the installed Agent Helper
/// (`expected`), or none only when a developer asked for it
/// (`unpinned_asked`). An unknown helper is never read as "any agent".
fn agent_pin(
    expected: Option<std::path::PathBuf>,
    unpinned_asked: bool,
) -> Result<Option<std::path::PathBuf>, UnpinnedAgents> {
    match (expected, unpinned_asked) {
        (Some(program), _) => Ok(Some(program)),
        (None, true) => Ok(None),
        (None, false) => Err(UnpinnedAgents),
    }
}

/// A service whose own signing check failed: neither release nor a
/// development build (`hid_grant::SelfSignature::Unverified`).
#[derive(Debug, PartialEq, Eq)]
struct UnverifiedService;

/// Whether agents must prove they are the release-signed Agent Helper: when
/// this service is release-signed and pinned to the installed helper. A
/// development service (its signature read, and not a Developer ID
/// signature of Arcen's release team) pins agents by path only; a service whose signing check failed does not
/// start, rather than be read as a development build.
fn agents_must_be_release_signed(
    pinned: bool,
    signature: arcen_pier_macos::hid_grant::SelfSignature,
) -> Result<bool, UnverifiedService> {
    use arcen_pier_macos::hid_grant::SelfSignature;
    match signature {
        SelfSignature::Release => Ok(pinned),
        SelfSignature::Development => Ok(false),
        SelfSignature::Unverified => Err(UnverifiedService),
    }
}

/// [`agents_must_be_release_signed`] for this service's own signature;
/// `None`, said in the log, when the service must not start.
fn agent_signing_policy(pinned: bool) -> Option<bool> {
    let signature = arcen_pier_macos::microphone_input::self_signature();
    agents_must_be_release_signed(pinned, signature)
        .inspect_err(|UnverifiedService| {
            eprintln!(
                "daemon: this service could not verify its own code signature, so it cannot \
                 tell which agents to accept; refusing to start"
            );
        })
        .ok()
}

/// How many Decks an agent will hold in sign-in at once
/// ([`arcen_pier_macos::relay::AGENT_SIGN_IN_SLOTS`]).
const AGENT_SIGN_IN_SLOTS: usize = arcen_pier_macos::relay::AGENT_SIGN_IN_SLOTS;

fn restore_stale_agent_timezone(reason: &str) {
    match arcen_pier_macos::timezone::restore_stale_session_timezone() {
        Ok(Some(restored)) => tracing::warn!(
            target: arcen_telemetry::names::target::SESSION,
            target_timezone = %restored.target,
            unset_tz = restored.unset_tz,
            %reason,
            "restored stale session timezone from Agent Helper launchd sentinel"
        ),
        Ok(None) => {}
        Err(error) => tracing::warn!(
            target: arcen_telemetry::names::target::SESSION,
            %error,
            %reason,
            "could not restore stale session timezone"
        ),
    }
}

/// The end of a streaming attachment when its agent is told to stop.
///
/// launchd sends the agent `SIGTERM` for a stop, an uninstall, a log-out and
/// a shutdown alike. The documented AppKit notice for the last two,
/// `NSWorkspaceWillPowerOffNotification`, carries no `userInfo` and is posted
/// for a log-out and for a power-off, and the Apple event that names the
/// reason (`kAEQuitReason`: shut down, restart, log out) goes to a process
/// that handles Apple events, which this background agent does not. So no
/// public route tells a Pier whether the session ended by sign-out or by
/// shutdown, and this Pier never records `signed_out` or `host_shutdown`
/// (the shared `SessionEndedBy` classes, used where an operating-system
/// notice names one, as on Windows).
///
/// What it can say is that the attachment was streaming when its agent was
/// told to stop, which ends it. That is recorded once, as the class the
/// shared vocabulary already has for a stream the host ended
/// (`STOP_REASON`), before anything else is waited for and within the shared
/// stop budget (`DrainDeadline`). The session itself is neither ended nor
/// unlocked here: the lock guard locks it after the agent, as it does when an
/// agent dies.
mod agent_stop {
    use arcen_session::console_session::stream_end::StreamEnd;
    use arcen_session::host_shutdown::StreamingAttachments;

    /// The `SESSION_END` class of an attachment its agent was told to stop.
    /// Not `completed`, and never a sign-out or a shutdown the Pier did not
    /// observe.
    pub(super) const STOP_REASON: &str = StreamEnd::Failed.reason_class();

    /// What a stop needs to write one streaming attachment's `SESSION_END`.
    pub(super) struct EndRecord {
        pub(super) telemetry: arcen_pier_macos::observability::HostTelemetry,
        pub(super) scope: arcen_pier_macos::observability::SessionScope,
        pub(super) started: std::time::Instant,
        pub(super) frames: arcen_telemetry::SentFrames,
        pub(super) summary: arcen_telemetry::SessionSummary,
    }

    /// The attachments this agent is streaming; the once-only rule and the
    /// closed door after a stop are the shared registry's.
    pub(super) static STREAMING: StreamingAttachments<EndRecord> = StreamingAttachments::new();
}

/// The agent's `SIGTERM`: records the end of every attachment that is
/// streaming (`agent_stop`), before anything else is waited for and within
/// the shared stop budget; then restores the session time zone when this is
/// the launchd Agent Helper; then exits. The session is neither ended nor
/// unlocked here: the lock guard locks it after the agent, as it does for an
/// agent that dies.
fn arm_agent_stop_handler(
    telemetry: arcen_pier_macos::observability::HostTelemetry,
    restore_timezone: bool,
) {
    tokio::spawn(async move {
        let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        else {
            return;
        };
        let _ = signal.recv().await;
        let stopping_since = std::time::Instant::now();
        // The door closes and every streaming attachment is taken in one
        // step; the records are queued here (an emit never waits), and only
        // the flush, bounded by what is left of the shared reserve, runs on
        // a thread of its own with its own wait.
        let ended = agent_stop::STREAMING.begin_stop();
        let count = ended.len();
        for record in ended {
            emit_session_end(
                &record.telemetry,
                &record.scope,
                agent_stop::STOP_REASON,
                record.started,
                record.frames.count(),
                &record.summary,
            );
        }
        // Always flushed, bounded: a stream that claimed its own end just
        // before the stop queued it in that step (`claim_end_with`), and only
        // a flush after the door closed makes it durable before the exit.
        {
            let bound = arcen_session::host_shutdown::stop_record_bound(
                stopping_since,
                std::time::Instant::now(),
            );
            let (flushed, wait_flushed) = tokio::sync::oneshot::channel();
            let _ = std::thread::Builder::new()
                .name("arcen-agent-stop-flush".to_owned())
                .spawn(move || {
                    let _ = flushed.send(telemetry.flush(bound));
                });
            match tokio::time::timeout(bound + std::time::Duration::from_millis(250), wait_flushed)
                .await
            {
                Ok(Ok(Ok(()))) if count > 0 => tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    ended = count,
                    reason_class = agent_stop::STOP_REASON,
                    "the agent was told to stop with streaming attachments: their end is \
                     recorded; the lock guard locks the session"
                ),
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    %error,
                    ended = count,
                    "the end of the streaming attachments was queued but not made durable"
                ),
                Ok(Err(_)) | Err(_) => tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    ended = count,
                    "the end of the streaming attachments was queued; making it durable did \
                     not finish before the agent exited"
                ),
            }
        }
        if restore_timezone {
            let (done, wait_done) = tokio::sync::oneshot::channel();
            let _ = std::thread::Builder::new()
                .name("arcen-tz-sigterm-restore".to_owned())
                .spawn(move || {
                    let _ = done.send(
                        arcen_pier_macos::timezone::restore_active_session_timezone_for_shutdown(),
                    );
                });
            match tokio::time::timeout(std::time::Duration::from_secs(2), wait_done).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    %error,
                    "could not restore active session timezone before SIGTERM exit"
                ),
                Ok(Err(error)) => tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    %error,
                    "timezone restore task failed before SIGTERM exit"
                ),
                Err(_) => tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    "timed out restoring active session timezone before SIGTERM exit"
                ),
            }
        }
        std::process::exit(0);
    });
}

async fn agent_loop(
    kind: arcen_session::agent_relay::DesktopSessionKind,
    local_playback: arcen_session::pier_config::LocalPlayback,
    ask_audio_consent: bool,
    session_policy: arcen_pier_macos::session::SessionPolicy,
    telemetry: arcen_pier_macos::observability::HostTelemetry,
    timezone_redirection: bool,
) -> ExitCode {
    advertise_host_audio();
    // A signed-in person can answer the prompts, so ask them all now, one at a
    // time. The login window has nobody to ask.
    if kind == arcen_session::agent_relay::DesktopSessionKind::User {
        tokio::spawn(ask_for_permissions_in_turn(ask_audio_consent));
        arm_agent_stop_handler(
            telemetry.clone(),
            arcen_pier_macos::timezone::supported_in_this_process(false),
        );
    } else {
        announce_permissions();
    }
    let service_uid =
        arcen_pier_macos::auth::resolve_account(arcen_pier_macos::service::SERVICE_ACCOUNT)
            .map(|account| account.uid);
    let admission = arcen_session::session_admission::SessionAdmissionRuntime::new();
    let waiting_reported = std::rc::Rc::new(std::cell::Cell::new(false));
    // A session holds AppKit and capture state that is not `Send`, so the
    // slots share this thread's executor rather than the runtime's workers.
    let slots = tokio::task::LocalSet::new();
    // The executor's heartbeat, on the thread the slots share: the watchdog
    // replaces an agent whose warm-up or executor is stuck (#597).
    slots.spawn_local(async {
        loop {
            arcen_pier_macos::warmup::beat();
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
    // Without the watchdog a stuck hand-back step would wait forever instead
    // of being replaced (R4-07), so launchd starts a fresh agent before any
    // Deck is admitted.
    if let Err(error) = arcen_pier_macos::warmup::spawn_watchdog() {
        arcen_pier_macos::warmup::replace_without_watchdog(&error);
    }
    for _ in 0..AGENT_SIGN_IN_SLOTS {
        slots.spawn_local(agent_slot(
            kind,
            service_uid,
            local_playback,
            session_policy.clone(),
            telemetry.clone(),
            timezone_redirection,
            std::sync::Arc::clone(&admission),
            std::rc::Rc::clone(&waiting_reported),
        ));
    }
    slots.await;
    ExitCode::FAILURE
}

/// Sessions this agent is serving now, across its sign-in slots.
static ACTIVE_SESSIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Counts one served session for as long as it lives.
struct ActiveSession;

impl ActiveSession {
    fn begin() -> Self {
        ACTIVE_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
        ACTIVE_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Attachments that committed: set up and streaming, their every ending
/// going through `end_attachment`, which locks.
static STREAMING_SESSIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Counts one committed attachment ([`HandoverTakeover::commit`]) until its
/// hand-back is done.
#[must_use = "the attachment counts as streaming only while this is held"]
struct StreamingSession;

impl StreamingSession {
    fn begin() -> Self {
        STREAMING_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

impl Drop for StreamingSession {
    fn drop(&mut self) {
        STREAMING_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Exits with 75, so launchd starts a fresh agent, once no session is being
/// served: this process's Core Audio connection is stale, and only a new
/// process gets a working one. A session in another slot runs to its end.
async fn restart_when_idle() -> ! {
    exit_when_idle(
        "agent: this process's Core Audio connection is stale; exiting so launchd starts a fresh \
         agent once no session is being served",
    )
    .await
}

/// Exits once no session is being served, so launchd starts a fresh agent
/// from the installed program; `why` is logged first.
async fn exit_when_idle(why: &str) -> ! {
    eprintln!("{why}");
    while ACTIVE_SESSIONS.load(std::sync::atomic::Ordering::Acquire) > 0 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    std::process::exit(75);
}

#[allow(clippy::too_many_arguments)]
async fn agent_slot(
    kind: arcen_session::agent_relay::DesktopSessionKind,
    service_uid: Option<u32>,
    local_playback: arcen_session::pier_config::LocalPlayback,
    session_policy: arcen_pier_macos::session::SessionPolicy,
    telemetry: arcen_pier_macos::observability::HostTelemetry,
    timezone_redirection: bool,
    admission: std::sync::Arc<arcen_session::session_admission::SessionAdmissionRuntime>,
    waiting_reported: std::rc::Rc<std::cell::Cell<bool>>,
) {
    let socket_path = std::path::Path::new(arcen_pier_macos::relay::AGENT_SOCKET);
    let mut backoff = std::time::Duration::from_secs(1);
    loop {
        if arcen_pier_macos::audio::core_audio_connection_stale() {
            restart_when_idle().await;
        }
        match arcen_pier_macos::relay::park(socket_path, kind, service_uid).await {
            Ok(attached) => {
                let arcen_pier_macos::relay::AttachedDeck {
                    stream,
                    peer,
                    session,
                    checks_sign_in,
                } = attached;
                waiting_reported.set(false);
                backoff = std::time::Duration::from_secs(1);
                let peer = peer
                    .parse()
                    .unwrap_or_else(|_| std::net::SocketAddr::from(([0, 0, 0, 0], 0)));
                let mut socket = arcen_pier_macos::net::framed(
                    arcen_pier_macos::net::PierStream::Relayed(stream),
                )
                .await;
                // Awaited to its end, never dropped mid-await (no timeout,
                // no select that drops it): a dropped `serve_one` would end
                // a lock-screen hand-over's take-over without its abandon,
                // leaving only the blocking lock of `HandoverTakeover::drop`.
                // Inside this attachment, so the device owners it starts
                // are given grants for it (#777).
                let _ = Box::pin(arcen_pier_macos::hid_grant::serving(
                    session,
                    serve_one(
                        &mut socket,
                        peer,
                        None,
                        local_playback,
                        AGENT_CONSOLE_GRACE,
                        &session_policy,
                        &telemetry,
                        timezone_redirection,
                        Some(&admission),
                        Some(AudioChannelRequest {
                            kind,
                            service_uid,
                            session,
                            checks_sign_in,
                        }),
                    ),
                ))
                .await;
            }
            // A confirmed change of account asked for this session's logout
            // through this parked slot: park again at once.
            Err(arcen_pier_macos::relay::RelayError::SignOutRequested(_)) => {}
            // A Deck signed this account in through the streamed login
            // window: hold its hand-over (#595), answer, and park again.
            Err(arcen_pier_macos::relay::RelayError::SignInHold(request)) => {
                let held = hold_streamed_sign_in(&session_policy, request.time_left).await;
                if let Err(error) = request.answer(held).await {
                    tracing::warn!(
                        target: arcen_telemetry::names::target::SESSION,
                        %error,
                        held,
                        "the service was not told about the streamed sign-in's hand-over"
                    );
                }
            }
            // A paired peer asked whether the Pier is in use: read it from
            // this agent's own admission, answer, and park again.
            Err(arcen_pier_macos::relay::RelayError::UseQuery(request)) => {
                let in_use =
                    admission.observe_use() == arcen_session::session_admission::PierUse::InUse;
                let _ = request.answer(in_use).await;
            }
            // The service is another install's (an upgrade in progress):
            // retrying this program can never register, so the agent exits
            // and launchd starts the installed one.
            Err(arcen_pier_macos::relay::RelayError::Refused(reason))
                if arcen_session::agent_relay::refused_for_version(&reason) =>
            {
                exit_when_idle(&format!(
                    "agent: the Pier service refused this agent ({reason}); exiting so launchd \
                     starts the installed agent once no session is being served"
                ))
                .await;
            }
            Err(error) => {
                // Said once per outage, not once per retry or per slot: the
                // service being down for a restart is ordinary, and a line
                // every second would bury the one that explains it.
                if !waiting_reported.replace(true) {
                    eprintln!("agent: waiting for the Pier service: {error}");
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(std::time::Duration::from_secs(10));
            }
        }
    }
}

#[cfg(test)]
pub(crate) async fn resolve_bind_addr_for_test(
    host: &str,
    port: u16,
) -> Result<std::net::SocketAddr, String> {
    resolve_bind_addr(host, port).await
}

async fn resolve_bind_addr(host: &str, port: u16) -> Result<std::net::SocketAddr, String> {
    let mut addresses = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| format!("resolve QUIC bind host '{host}:{port}': {error}"))?;
    addresses
        .next()
        .ok_or_else(|| format!("resolve QUIC bind host '{host}:{port}': no addresses returned"))
}

/// Returns a telemetry scope naming the peer, and the user when one is known.
fn scope_with_user(
    sid: &arcen_telemetry::CorrelationId,
    user: Option<String>,
    peer: std::net::SocketAddr,
) -> arcen_pier_macos::observability::SessionScope {
    arcen_pier_macos::observability::SessionScope {
        sid: sid.clone(),
        user,
        peer: Some(peer.to_string()),
    }
}

struct SessionAudio {
    lease: Option<SessionAudioLease>,
    delivers: bool,
    /// An abandoned startup whose tap mutes the Mac for this session.
    _startup_mute: Option<StartupMuteCell>,
    /// Names the System Audio Recording prompt on the Deck while this
    /// session goes without sound for it.
    _prompt_notice: Option<arcen_pier_macos::audio::PermissionPromptNotice>,
}

impl SessionAudio {
    /// No lease and no sound.
    const fn silent() -> Self {
        Self {
            lease: None,
            delivers: false,
            _startup_mute: None,
            _prompt_notice: None,
        }
    }

    /// No sound of its own, muted by a startup that is waiting on the System
    /// Audio Recording prompt; the prompt is named on the Deck when it is on
    /// the desktop the session shows.
    fn muted_by_waiting_startup(startup: StartupMuteCell, prompt_on_screen: bool) -> Self {
        Self {
            lease: None,
            delivers: false,
            _startup_mute: Some(startup),
            _prompt_notice: prompt_on_screen
                .then(arcen_pier_macos::audio::PermissionPromptNotice::begin),
        }
    }
}

/// A lease whose release may block for a minute or more, released on a
/// thread of its own.
///
/// Core Audio holds a capture's teardown (`AudioDeviceStop`,
/// `AudioDeviceDestroyIOProcID`) for as long as the System Audio Recording
/// prompt its start raised is unanswered: measured on a lab Mac, 35 s and
/// 55 s. Released on the thread that dropped it, that froze every session of
/// the agent (the service then reported no agent running), or held the
/// audio startup slot and refused the next session as busy (#534).
struct ReleasedOffThread<L: AudioRelease = SessionAudioLease>(Option<L>);

/// A lease that gives the Mac's sound back when released.
trait AudioRelease: Send + 'static {
    fn release(self);
}

impl AudioRelease for SessionAudioLease {
    fn release(self) {
        release_audio(Some(self));
    }
}

/// The thread [`ReleasedOffThread`] releases on.
const AUDIO_RELEASE_THREAD: &str = "arcen-macos-audio-release";

impl<L: AudioRelease> Drop for ReleasedOffThread<L> {
    fn drop(&mut self) {
        let Some(lease) = self.0.take() else {
            return;
        };
        let released = std::thread::Builder::new()
            .name(AUDIO_RELEASE_THREAD.to_owned())
            .spawn(move || lease.release());
        if let Err(error) = released {
            // The closure, and the lease with it, is dropped here: released
            // on this thread after all, which is slow, not unsafe.
            eprintln!("audio release thread could not start, releasing in place: {error}");
        }
    }
}

static CONSOLE_OWNER_SLOT: arcen_pier_macos::blocking::BlockingSlot =
    arcen_pier_macos::blocking::BlockingSlot::new();

enum SessionAudioLease {
    Capture(arcen_pier_macos::audio::AudioCaptureSession),
    Mute(arcen_pier_macos::audio::SystemAudioTap),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioStartupKind {
    None,
    MuteOnly,
    Capture,
}

static AUDIO_STARTUP_SLOT: arcen_pier_macos::blocking::BlockingSlot =
    arcen_pier_macos::blocking::BlockingSlot::new();

fn audio_startup_kind(
    audio: arcen_media::audio::ResolvedAudioStream,
    local_playback: arcen_session::pier_config::LocalPlayback,
) -> AudioStartupKind {
    match (
        audio.is_enabled()
            && matches!(
                audio.codec,
                Some(
                    arcen_protocol::wire::AudioCodec::Pcm | arcen_protocol::wire::AudioCodec::Opus
                )
            ),
        local_playback.requires_mute(),
    ) {
        (true, _) => AudioStartupKind::Capture,
        (false, true) => AudioStartupKind::MuteOnly,
        (false, false) => AudioStartupKind::None,
    }
}

fn start_capture_with_mute_lease(
    local_playback: arcen_session::pier_config::LocalPlayback,
    startup: &StartupMuteCell,
) -> Result<Option<SessionAudioLease>, arcen_pier_macos::audio::AudioError> {
    let tap = arcen_pier_macos::audio::SystemAudioTap::create(local_playback)?;
    note_tap_held(startup, tap.mute_evidence());
    match arcen_pier_macos::audio::AudioCaptureSession::start_with_tap(tap) {
        Ok(session) => Ok(Some(SessionAudioLease::Capture(session))),
        Err(error) => {
            eprintln!("host audio recording unavailable, keeping mute lease: {error}");
            Ok(Some(SessionAudioLease::Mute(error.tap)))
        }
    }
}

/// Where an audio startup's mute stands, shared between its worker and the
/// sessions waiting for it or admitted on it.
enum StartupMute<L: AudioRelease = SessionAudioLease> {
    /// No tap yet.
    Pending,
    /// The worker holds a tap; this is what it proved.
    Held(arcen_pier_macos::audio::MuteEvidence),
    /// A session stopped waiting while the worker held this tap.
    Abandoned(arcen_pier_macos::audio::MuteEvidence),
    /// A session stopped waiting before the worker held a tap: nobody is
    /// admitted on it, and whatever it returns is released.
    Unwaited,
    /// The worker of an abandoned startup returned: its lease stays here,
    /// muting the Mac, until the last session admitted on it ends and drops
    /// the cell, and is then released off the agent's threads.
    Kept {
        evidence: arcen_pier_macos::audio::MuteEvidence,
        _lease: ReleasedOffThread<L>,
    },
    /// The worker returned to the session that waited for it.
    Finished,
}

type StartupMuteCell = std::sync::Arc<std::sync::Mutex<StartupMute>>;

/// The startup a session stopped waiting for, while it still mutes the Mac:
/// the System Audio Recording prompt blocks inside the capture start, after
/// the tap (and its mute) exist. Weak: the sessions admitted on it own it,
/// and its tap is released when the last of them ends.
static ABANDONED_AUDIO_STARTUP: std::sync::Mutex<
    Option<std::sync::Weak<std::sync::Mutex<StartupMute>>>,
> = std::sync::Mutex::new(None);

fn lock_startup_mute<L: AudioRelease>(
    cell: &std::sync::Arc<std::sync::Mutex<StartupMute<L>>>,
) -> std::sync::MutexGuard<'_, StartupMute<L>> {
    cell.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What the worker returns: an abandoned startup's lease is kept in the cell
/// instead of being dropped with the channel nobody reads any more, which
/// would unmute the Mac under the sessions admitted on it, and one nobody
/// waited for is released. Neither is released on the worker: it holds the
/// audio startup slot until it returns (see [`ReleasedOffThread`]).
fn hand_over_startup<L: AudioRelease, E>(
    startup: &std::sync::Arc<std::sync::Mutex<StartupMute<L>>>,
    result: Result<Option<L>, E>,
) -> Result<Option<L>, E> {
    let mut state = lock_startup_mute(startup);
    match (&*state, result) {
        (StartupMute::Abandoned(evidence), Ok(Some(lease))) => {
            *state = StartupMute::Kept {
                evidence: *evidence,
                _lease: ReleasedOffThread(Some(lease)),
            };
            Ok(None)
        }
        (StartupMute::Unwaited, Ok(Some(lease))) => {
            *state = StartupMute::Finished;
            drop(ReleasedOffThread(Some(lease)));
            Ok(None)
        }
        (StartupMute::Abandoned(_) | StartupMute::Unwaited, result) => {
            *state = StartupMute::Finished;
            result.map(|_| None)
        }
        (_, result) => {
            *state = StartupMute::Finished;
            result
        }
    }
}

/// Ends a startup whose worker did not return normally (a panic dropped its
/// tap on the way out), so nothing is admitted on a mute that is gone.
struct StartupUnwound(StartupMuteCell);

impl Drop for StartupUnwound {
    fn drop(&mut self) {
        let mut state = lock_startup_mute(&self.0);
        if matches!(
            *state,
            StartupMute::Pending
                | StartupMute::Held(_)
                | StartupMute::Abandoned(_)
                | StartupMute::Unwaited
        ) {
            *state = StartupMute::Finished;
        }
    }
}

/// Stops waiting for `startup`, returning the mute its worker still holds.
fn abandon_audio_startup(
    startup: &StartupMuteCell,
) -> Option<arcen_pier_macos::audio::MuteEvidence> {
    let evidence = stop_waiting_for_startup(startup)?;
    publish_abandoned_startup(startup);
    Some(evidence)
}

/// Makes `startup` the one later sessions are admitted on while it mutes the
/// Mac ([`mute_held_by_abandoned_startup`]).
fn publish_abandoned_startup(startup: &StartupMuteCell) {
    *ABANDONED_AUDIO_STARTUP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(std::sync::Arc::downgrade(startup));
}

/// Records that the worker of `startup` now holds a tap muting the Mac as
/// `evidence` says, whatever its session did meanwhile.
///
/// A session still waiting finds it `Held`. A session whose budget ran out
/// before the tap existed (a slow tap create, such as a `coreaudiod` that
/// is still starting after an install) left the startup `Unwaited`; marking
/// it `Held` then handed the worker's late lease back to nobody, so the
/// worker tore it down inside the startup slot, and later sessions found
/// nothing to be admitted on and were refused as busy. It is abandoned with
/// this mute and published instead: later sessions are admitted on it while
/// the prompt waits, and its lease is released off the agent's threads.
fn note_tap_held(startup: &StartupMuteCell, evidence: arcen_pier_macos::audio::MuteEvidence) {
    if hold_startup_tap(startup, evidence) {
        publish_abandoned_startup(startup);
    }
}

/// The state change of [`note_tap_held`]: whether the startup was abandoned
/// with this mute (and must be published).
fn hold_startup_tap<L: AudioRelease>(
    startup: &std::sync::Arc<std::sync::Mutex<StartupMute<L>>>,
    evidence: arcen_pier_macos::audio::MuteEvidence,
) -> bool {
    let mut state = lock_startup_mute(startup);
    match *state {
        StartupMute::Pending => {
            *state = StartupMute::Held(evidence);
            false
        }
        StartupMute::Unwaited => {
            *state = StartupMute::Abandoned(evidence);
            true
        }
        StartupMute::Held(_)
        | StartupMute::Abandoned(_)
        | StartupMute::Kept { .. }
        | StartupMute::Finished => false,
    }
}

/// Marks `startup` as no longer waited for, returning the mute its worker
/// holds if it holds one; a worker without one yet is told nobody waits.
fn stop_waiting_for_startup<L: AudioRelease>(
    startup: &std::sync::Arc<std::sync::Mutex<StartupMute<L>>>,
) -> Option<arcen_pier_macos::audio::MuteEvidence> {
    let mut state = lock_startup_mute(startup);
    match *state {
        StartupMute::Held(evidence) => {
            *state = StartupMute::Abandoned(evidence);
            Some(evidence)
        }
        StartupMute::Pending => {
            *state = StartupMute::Unwaited;
            None
        }
        _ => None,
    }
}

/// The mute an abandoned startup still holds, and the cell a session admitted
/// on it keeps alive.
fn mute_held_by_abandoned_startup()
-> Option<(arcen_pier_macos::audio::MuteEvidence, StartupMuteCell)> {
    let abandoned = ABANDONED_AUDIO_STARTUP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()?
        .upgrade()?;
    let evidence = match &*lock_startup_mute(&abandoned) {
        StartupMute::Abandoned(evidence) | StartupMute::Kept { evidence, .. } => *evidence,
        StartupMute::Pending
        | StartupMute::Held(_)
        | StartupMute::Unwaited
        | StartupMute::Finished => return None,
    };
    Some((evidence, abandoned))
}

/// Starts the local-playback privacy lease and, when negotiated, host audio.
///
/// The tap is acquired before the recorder is asked to attach to it. Mute is
/// admission policy; recording is a stream capability. Keeping those leases
/// separate prevents a recorder fault from tearing down the already-proven
/// privacy lease and refusing an otherwise usable desktop.
///
/// Audio failing is not the session failing. The Linux host says "continuing
/// without audio" and serves the desktop; so does this one. That includes a
/// capture start blocked on the System Audio Recording prompt once its tap
/// has proved the mute: the session is served without sound (so whoever
/// signed in can see and answer the prompt, named on the Deck when
/// `prompt_on_screen`), and the waiting worker keeps the Mac muted until it
/// returns. Every session that arrives while the prompt waits is served the
/// same way: one finding the startup slot taken waits for the startup that
/// holds it, never refuses for it (#534).
async fn start_session_audio(
    handshake: &arcen_pier_macos::session::Handshake,
    local_playback: arcen_session::pier_config::LocalPlayback,
    prompt_on_screen: bool,
) -> Result<SessionAudio, String> {
    let kind = audio_startup_kind(handshake.audio, local_playback);
    if handshake.audio.is_enabled()
        && !matches!(
            handshake.audio.codec,
            Some(arcen_protocol::wire::AudioCodec::Pcm | arcen_protocol::wire::AudioCodec::Opus)
        )
    {
        eprintln!(
            "host audio negotiated a codec this Pier cannot encode, continuing without audio"
        );
    }
    if kind == AudioStartupKind::None {
        return Ok(SessionAudio::silent());
    }
    through_busy_slot(
        || {
            let (evidence, startup_mute) = mute_held_by_abandoned_startup()?;
            Some(
                mute_policy_allows_session(local_playback, Some(evidence)).map(|()| {
                    eprintln!(
                        "host audio is still waiting on the System Audio Recording prompt from \
                         an earlier session; serving without sound, and that startup keeps \
                         local playback muted"
                    );
                    SessionAudio::muted_by_waiting_startup(startup_mute, prompt_on_screen)
                }),
            )
        },
        || start_audio_once(kind, local_playback, prompt_on_screen),
        AUDIO_STARTUP_BUSY_WAIT,
    )
    .await
}

/// Admits a session on a startup already waiting on the prompt (`waiting`)
/// or on its own `attempt`; an attempt that finds the slot taken by another
/// session's startup looks again for up to `wait`, since that startup is
/// decided within its own budget, and is refused only past it.
async fn through_busy_slot<T, A, F>(
    mut waiting: impl FnMut() -> Option<Result<T, String>>,
    mut attempt: A,
    wait: std::time::Duration,
) -> Result<T, String>
where
    A: FnMut() -> F,
    F: std::future::Future<Output = Result<T, StartAttempt>>,
{
    let until = tokio::time::Instant::now() + wait;
    loop {
        if let Some(admitted) = waiting() {
            return admitted;
        }
        match attempt().await {
            Err(StartAttempt::Busy) if tokio::time::Instant::now() < until => {
                tokio::time::sleep(AUDIO_STARTUP_BUSY_POLL).await;
            }
            Err(StartAttempt::Busy) => {
                return Err(audio_startup_failure(
                    arcen_pier_macos::blocking::ExclusiveFailure::Busy,
                ));
            }
            Err(StartAttempt::Refused(reason)) => return Err(reason),
            Ok(admitted) => return Ok(admitted),
        }
    }
}

/// Why one attempt at [`start_audio_once`] did not produce a session's audio.
enum StartAttempt {
    /// Another startup holds the slot.
    Busy,
    /// The session is refused for this reason.
    Refused(String),
}

/// One attempt to start a session's audio in the exclusive startup slot.
async fn start_audio_once(
    kind: AudioStartupKind,
    local_playback: arcen_session::pier_config::LocalPlayback,
    prompt_on_screen: bool,
) -> Result<SessionAudio, StartAttempt> {
    let startup: StartupMuteCell = std::sync::Arc::new(std::sync::Mutex::new(StartupMute::Pending));
    let worker_startup = std::sync::Arc::clone(&startup);
    let result = tokio::time::timeout(
        AUDIO_START_BUDGET,
        arcen_pier_macos::blocking::run_exclusive(
            "arcen-macos-audio-startup",
            &AUDIO_STARTUP_SLOT,
            |failure| failure,
            move || {
                let _unwound = StartupUnwound(std::sync::Arc::clone(&worker_startup));
                let result = match kind {
                    AudioStartupKind::None => Ok(None),
                    AudioStartupKind::MuteOnly => {
                        arcen_pier_macos::audio::SystemAudioTap::create(local_playback)
                            .map(SessionAudioLease::Mute)
                            .map(Some)
                    }
                    AudioStartupKind::Capture => {
                        start_capture_with_mute_lease(local_playback, &worker_startup)
                    }
                };
                hand_over_startup(&worker_startup, result)
            },
        ),
    )
    .await;

    let result = match result {
        Ok(Ok(result)) => Some(result),
        Ok(Err(arcen_pier_macos::blocking::ExclusiveFailure::Busy)) => {
            return Err(StartAttempt::Busy);
        }
        Ok(Err(failure)) => return Err(StartAttempt::Refused(audio_startup_failure(failure))),
        Err(_) => None,
    };
    let refused = StartAttempt::Refused;
    match result {
        Some(Ok(Some(SessionAudioLease::Capture(session)))) => {
            mute_policy_allows_session(local_playback, Some(session.mute_evidence()))
                .map_err(refused)?;
            let delivers = confirm_audio_delivers(&session).await;
            Ok(SessionAudio {
                lease: Some(SessionAudioLease::Capture(session)),
                delivers,
                _startup_mute: None,
                _prompt_notice: None,
            })
        }
        Some(Ok(Some(SessionAudioLease::Mute(tap)))) => {
            mute_policy_allows_session(local_playback, Some(tap.mute_evidence()))
                .map_err(refused)?;
            Ok(SessionAudio {
                lease: Some(SessionAudioLease::Mute(tap)),
                delivers: false,
                _startup_mute: None,
                _prompt_notice: None,
            })
        }
        Some(Ok(None)) => Ok(SessionAudio::silent()),
        Some(Err(error)) => {
            if local_playback.requires_mute() {
                Err(refused(format!(
                    "local playback mute could not be established: {error}"
                )))
            } else {
                eprintln!("host audio unavailable, continuing without it: {error}");
                Ok(SessionAudio::silent())
            }
        }
        None => audio_start_timed_out(local_playback, startup, prompt_on_screen).map_err(refused),
    }
}

/// A startup that missed [`AUDIO_START_BUDGET`]: served without sound when
/// its tap already proved the mute (the worker, blocked on the prompt, keeps
/// it), refused when a mute is required and nothing proved it.
fn audio_start_timed_out(
    local_playback: arcen_session::pier_config::LocalPlayback,
    startup: StartupMuteCell,
    prompt_on_screen: bool,
) -> Result<SessionAudio, String> {
    let message = format!(
        "host audio did not start within {} ms. If this host has never been granted system \
         audio recording, approve \"Arcen Agent Helper\" under System Settings > Privacy & \
         Security > System Audio Recording; the prompt blocks capture until it is answered.",
        AUDIO_START_BUDGET.as_millis(),
    );
    if let Some(evidence) = abandon_audio_startup(&startup)
        && mute_policy_allows_session(local_playback, Some(evidence)).is_ok()
    {
        eprintln!(
            "{message} Serving without sound meanwhile; the waiting startup keeps local playback \
             muted for as long as a session admitted on it runs."
        );
        return Ok(SessionAudio::muted_by_waiting_startup(
            startup,
            prompt_on_screen,
        ));
    }
    if local_playback.requires_mute() {
        Err(format!(
            "local playback mute could not be established: {message}"
        ))
    } else {
        eprintln!("{message} continuing without audio.");
        Ok(SessionAudio::silent())
    }
}

/// How long each prompt is given before the next one is raised anyway.
const PERMISSION_PROMPT_TURN: std::time::Duration = std::time::Duration::from_secs(120);

/// Asks for every permission the helper needs, one at a time, when it starts.
///
/// Each one used to be raised by whatever first needed it. System audio
/// waited for the first Deck, so its prompt appeared on a Mac nobody was
/// watching while the session was refused. And Screen Recording and
/// Accessibility were asked in the same instant, so the second dialog opened
/// underneath the first and was found later, as a surprise.
///
/// So they are asked in turn, right after install while the person who
/// installed is still at the Mac, each waiting for the previous answer.
/// The order follows what can be observed. The system audio prompt holds the
/// tap until it is answered, and Accessibility reports a grant as soon as it is
/// given. Screen Recording is last because a new grant may only take effect
/// once the helper restarts, so waiting on it proves nothing.
///
/// A prompt nobody answers holds up the next one for at most
/// [`PERMISSION_PROMPT_TURN`].
async fn ask_for_permissions_in_turn(ask_audio: bool) {
    use arcen_pier_macos::permissions;

    if ask_audio {
        // Shares the exclusive slot with a session's audio startup, so it
        // never holds the output device alongside a session's tap. The tap it
        // creates leaves playback audible and is dropped at once.
        let consent = tokio::time::timeout(
            PERMISSION_PROMPT_TURN,
            arcen_pier_macos::blocking::run_exclusive(
                "arcen-macos-audio-consent",
                &AUDIO_STARTUP_SLOT,
                audio_startup_failure,
                arcen_pier_macos::audio::register_capture_consent,
            ),
        )
        .await;
        match consent {
            Ok(Ok(arcen_pier_macos::audio::CaptureConsent::Registered)) => {}
            Ok(Ok(arcen_pier_macos::audio::CaptureConsent::Unavailable)) => eprintln!(
                "No audio tap could be created. Host audio and muting local playback are \
                 unavailable; with audio.local_playback \"muted\" every session will be refused."
            ),
            Ok(Err(error)) => eprintln!("asking for system audio consent: {error}"),
            Err(_) => eprintln!(
                "The System Audio Recording prompt has not been answered; asking for the next \
                 permission meanwhile."
            ),
        }
        if arcen_pier_macos::audio::core_audio_connection_stale() {
            restart_when_idle().await;
        }
    }

    if !permissions::probe().accessibility {
        // Returns at once: the dialog belongs to another process.
        let _ = permissions::request_accessibility_access();
        let deadline = tokio::time::Instant::now() + PERMISSION_PROMPT_TURN;
        while !permissions::probe().accessibility && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        if !permissions::probe().accessibility {
            eprintln!(
                "Accessibility is not granted. Approve \"Arcen Agent Helper\" under \
                 System Settings > Privacy & Security > Accessibility; until then \
                 keyboard injection will not reach applications."
            );
        }
    }

    // Returns at once; the system shows its own dialog.
    if !permissions::probe().screen_recording && !permissions::request_screen_recording() {
        eprintln!(
            "Screen Recording is not granted. Approve \"Arcen Agent Helper\" under \
             System Settings > Privacy & Security > Screen & System Audio Recording; \
             until then this host serves a session with no picture."
        );
    }
}

/// What the Deck is told when audio refuses a session.
///
/// A close frame holds about 120 bytes, so the full explanation stays in the
/// agent log and the Deck gets the part its user can act on. A System Audio
/// Recording prompt waiting for an answer never refuses a session (it is
/// served without sound, and the prompt is named on the Deck, which shows
/// it), so no reason here sends anyone to the host to answer it (#534).
fn deck_reason_for_audio_refusal(reason: &str) -> &'static str {
    if arcen_pier_macos::audio::core_audio_connection_stale() {
        "The host's sound system restarted; reconnect in a few seconds."
    } else if reason.starts_with(AUDIO_STARTUP_BUSY) {
        "The host's sound is still starting; reconnect in a few seconds."
    } else {
        arcen_session::local_playback::DECK_REASON_NOT_MUTED
    }
}

/// How [`audio_startup_failure`] begins for a startup slot that stayed busy.
const AUDIO_STARTUP_BUSY: &str = "host audio is still starting";

fn audio_startup_failure(failure: arcen_pier_macos::blocking::ExclusiveFailure) -> String {
    match failure {
        arcen_pier_macos::blocking::ExclusiveFailure::Busy => format!(
            "{AUDIO_STARTUP_BUSY}: another audio startup held the slot for {} ms without proving \
             the mute, so the host cannot mute its own speakers for this session and refuses it",
            AUDIO_STARTUP_BUSY_WAIT.as_millis()
        ),
        arcen_pier_macos::blocking::ExclusiveFailure::Spawn(error) => {
            format!("start audio startup worker: {error}")
        }
        arcen_pier_macos::blocking::ExclusiveFailure::Disconnected => {
            "audio startup worker ended without a result".to_owned()
        }
    }
}

fn mute_policy_allows_session(
    local_playback: arcen_session::pier_config::LocalPlayback,
    evidence: Option<arcen_pier_macos::audio::MuteEvidence>,
) -> Result<(), String> {
    arcen_session::local_playback::admit(local_playback, evidence)
        .map_err(|error| error.to_string())
}

/// Describes the stream this session is about to serve, for the record.
///
/// Read from the resolved plan rather than written out as literals. `chroma`
/// was hardcoded to "420", so a colour-fidelity session — the whole point of
/// which is 4:4:4 — recorded itself as 4:2:0, and the colour identity was
/// absent entirely. The shared schema says both Piers populate those fields
/// and explains why: `chroma` and `codec` alone describe a stream that could
/// be eight-bit or ten, BT.709 or PQ, and a host record that cannot state
/// what it encoded cannot be used to check any claim about it.
fn stream_start_fields(
    handshake: &arcen_pier_macos::session::Handshake,
) -> arcen_telemetry::lifecycle_fields::StreamStart<'_> {
    use arcen_media::session_plan::{PlanBitDepth, PlanChroma};
    let plan = &handshake.plan;
    arcen_telemetry::lifecycle_fields::StreamStart {
        encoder: "videotoolbox",
        codec: match handshake.codec {
            arcen_pier_macos::encode::EncoderCodec::H264 => "h264",
            arcen_pier_macos::encode::EncoderCodec::Hevc => "h265",
        },
        chroma: match plan.chroma {
            PlanChroma::Yuv420 => "420",
            PlanChroma::Yuv444 => "444",
        },
        // The size actually being served, which is not the host's own display
        // when one was arranged for this session. A record that says otherwise
        // is a record that disagrees with the picture.
        width: handshake.capture_width,
        height: handshake.capture_height,
        fps: Some(handshake.fps),
        display_refresh_hz: handshake.frame_rate.display_refresh_hz,
        fps_basis: Some(handshake.frame_rate.basis.token()),
        display_backend: None,
        pipeline: handshake
            .active_pipeline
            .as_ref()
            .map(|pipeline| pipeline.token()),
        color: Some(arcen_telemetry::lifecycle_fields::ColorIdentity {
            bit_depth: match plan.bit_depth {
                PlanBitDepth::Eight => "8",
                PlanBitDepth::Ten => "10",
            },
            // This host encodes video-range only; `stream.rs` names it.
            color_range: "limited",
            color_matrix: plan.matrix,
            color_primaries: plan.primaries,
            transfer: plan.transfer,
        }),
    }
}
/// Tells the client what audio this session will actually carry.
///
/// Only the v1 protocol defines this message, so `result()` returning `None`
/// means there is nothing to say and that is not a failure.
///
/// # Errors
///
/// Returns the reason the message could not be serialised or sent.
async fn send_audio_result<S>(
    socket: &mut S,
    stream: arcen_media::audio::ResolvedAudioStream,
) -> Result<(), String>
where
    S: futures_util::Sink<tokio_tungstenite::tungstenite::Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_audio_result_with_timeout(socket, stream, arcen_pier_macos::stream::write_timeout()).await
}

async fn send_audio_result_with_timeout<S>(
    socket: &mut S,
    stream: arcen_media::audio::ResolvedAudioStream,
    timeout: Duration,
) -> Result<(), String>
where
    S: futures_util::Sink<tokio_tungstenite::tungstenite::Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let Some(result) = stream.result() else {
        return Ok(());
    };
    let json = serde_json::to_string(&result)
        .map_err(|error| format!("serialize audio result: {error}"))?;
    send_result_json(socket, json, timeout)
        .await
        .map_err(|error| format!("send audio result: {error}"))
}

async fn send_result_json<S>(socket: &mut S, json: String, timeout: Duration) -> Result<(), String>
where
    S: futures_util::Sink<tokio_tungstenite::tungstenite::Message> + Unpin,
    S::Error: std::fmt::Display,
{
    arcen_pier_macos::stream::send_message_with_timeout(
        socket,
        tokio_tungstenite::tungstenite::Message::Text(json),
        timeout,
    )
    .await
    .map_err(|error| error.to_string())
}

/// Tells the client what microphone this session will carry.
///
/// Sent whether or not one was asked for, because the message is how a Deck
/// learns the answer is no. This host has no importer, so the answer is always
/// no — and a Deck that is told nothing waits for the microphone it requested
/// until its own media timeout expires.
///
/// # Errors
///
/// Returns the reason the message could not be serialised or sent.
async fn send_microphone_result<S>(
    socket: &mut S,
    stream: arcen_media::audio::ResolvedMicrophoneStream,
) -> Result<(), String>
where
    S: futures_util::Sink<tokio_tungstenite::tungstenite::Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_microphone_result_with_timeout(socket, stream, arcen_pier_macos::stream::write_timeout())
        .await
}

async fn send_microphone_result_with_timeout<S>(
    socket: &mut S,
    stream: arcen_media::audio::ResolvedMicrophoneStream,
    timeout: Duration,
) -> Result<(), String>
where
    S: futures_util::Sink<tokio_tungstenite::tungstenite::Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let json = serde_json::to_string(&stream.result())
        .map_err(|error| format!("serialize microphone result: {error}"))?;
    send_result_json(socket, json, timeout)
        .await
        .map_err(|error| format!("send microphone result: {error}"))
}

/// Keeps a capture session only once Core Audio has actually called back.
///
/// Starting is not delivering. Measured on a machine with the grant in place
/// and sound playing: the tap created, reported its format, honoured mute and
/// started the device — all five stages — and the callback never ran. A host
/// that treats "started" as "working" tells the Deck audio is enabled and then
/// sends nothing, and the Deck waits out its media timeout for packets that
/// are never coming. Sixty seconds of silence is worse than an honest
/// `CaptureUnavailable` in one.
async fn confirm_audio_delivers(session: &arcen_pier_macos::audio::AudioCaptureSession) -> bool {
    let deadline = tokio::time::Instant::now() + AUDIO_DELIVERY_BUDGET;
    while tokio::time::Instant::now() < deadline {
        if session.has_delivered() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    // Silence is not failure. A tap on a device nobody is playing to delivers
    // nothing because there is nothing to deliver, and treating that as a
    // broken tap meant sound only ever worked when something happened to be
    // playing at the moment of connection — connect to a quiet desktop, start
    // a video afterwards, and the session had already given up.
    if !arcen_pier_macos::audio::output_is_running() {
        tracing::info!(
            target: arcen_telemetry::names::target::MEDIA,
            "nothing is playing yet, so the tap has delivered nothing; keeping audio"
        );
        return true;
    }
    eprintln!(
        "host audio started but delivered nothing within {} ms, continuing without it. The tap \
         is running and Core Audio is not calling back: check that \"Arcen Agent Helper\" is \
         enabled under System Settings > Privacy & Security > System Audio Recording, which is \
         a different list from Screen & System Audio Recording.",
        AUDIO_DELIVERY_BUDGET.as_millis()
    );
    false
}

/// The agent log's line on this session's sound, whatever the logging
/// profile: a session that streams and sends no audio packet is otherwise
/// indistinguishable, in the log, from one whose capture never started.
/// A process tap delivers nothing while nothing plays
/// ([`arcen_pier_macos::audio::output_is_running`]), so a quiet Mac sends
/// no audio until something plays; this says which it is.
fn session_audio_line(negotiated: bool, delivers: bool, playing: bool) -> &'static str {
    match (negotiated, delivers, playing) {
        (false, _, _) => "host audio: off for this session (the Deck did not ask for it)",
        (true, false, _) => {
            "host audio: unavailable for this session; the Deck is told CaptureUnavailable"
        }
        (true, true, true) => "host audio: on",
        (true, true, false) => {
            "host audio: on; nothing is playing on this Mac, so no audio is sent until something \
             plays"
        }
    }
}

/// How long a session waits for the first audio callback before giving up.
///
/// A working tap on a busy device calls back within one packet interval. This
/// is generous by comparison and still short enough that a desktop is not held
/// waiting for sound that is not coming.
const AUDIO_DELIVERY_BUDGET: std::time::Duration = std::time::Duration::from_millis(400);

/// How long a session waits for host audio before serving the desktop without
/// it.
///
/// A tap on a machine that has already been granted consent creates in well
/// under this. The budget exists for the machine that has not: the prompt
/// blocks inside Apple's call, and a picture now is worth more than sound that
/// may never be permitted.
const AUDIO_START_BUDGET: std::time::Duration = std::time::Duration::from_millis(1_500);

/// How long a session waits for another session's audio startup that holds
/// the slot: that startup is decided within its own [`AUDIO_START_BUDGET`]
/// (started, or abandoned to the prompt with the Mac muted), so twice the
/// budget and a margin covers one that began just before this one.
const AUDIO_STARTUP_BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

/// How often a session waiting for the startup slot looks again.
const AUDIO_STARTUP_BUSY_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Records a handshake or authentication failure.
///
/// The reason is classified, never quoted: an authentication log that repeats
/// what was typed becomes a credential store the first time someone puts a
/// password in the username box.
fn report_handshake_failure(
    telemetry: &arcen_pier_macos::observability::HostTelemetry,
    error: &arcen_pier_macos::session::HandshakeError,
    session_id: &arcen_telemetry::CorrelationId,
    peer: std::net::SocketAddr,
) {
    eprintln!("handshake failed: {error}");
    let (stage, reason_class) = handshake_failure_class(error);
    emit_session_event(
        telemetry,
        arcen_telemetry::LifecycleEventKind::SessionAuthFail,
        &scope_with_user(session_id, None, peer),
        arcen_telemetry::lifecycle_fields::session_auth_fail(
            arcen_telemetry::session_failure::AuthMethod::Pam.token(),
            stage,
            reason_class,
        ),
        arcen_telemetry::names::target::AUTH,
        "session auth fail",
    );
}

/// The `stage` and `reason_class` of a failed handshake's `SESSION_AUTH_FAIL`.
///
/// Exhaustive, so a new error is classified on purpose. A fact every Pier
/// observes takes the shared name (`arcen_telemetry::session_failure`); a
/// failure only this Pier observes keeps a reviewed static class, never a
/// user name, an OS error or what the client sent.
fn handshake_failure_class(
    error: &arcen_pier_macos::session::HandshakeError,
) -> (&'static str, &'static str) {
    use arcen_pier_macos::session::HandshakeError;
    use arcen_telemetry::session_failure::{CommonFailure, classify};
    let common = |failure: CommonFailure| {
        let record = classify(failure);
        (record.stage(), record.reason_class())
    };
    match error {
        HandshakeError::SetupRefused(refusal) => common(refusal.common_failure()),
        HandshakeError::Rejected(failure) => failure.failure_class(),
        HandshakeError::AuthTimeout => common(CommonFailure::AuthResponseTimeout),
        HandshakeError::ApplicationHandshakeTimeout => common(CommonFailure::ApplicationDeadline),
        HandshakeError::WrongAuthFrame => common(CommonFailure::WrongAuthFrame),
        HandshakeError::MalformedAuthResponse => common(CommonFailure::MalformedAuthResponse),
        HandshakeError::VideoRequest(_) => ("validate_video_request", "invalid_request"),
        HandshakeError::NoDisplays(_) => ("offer", "no_displays"),
        HandshakeError::EncoderUnavailable(_) => ("offer", "encoder_unavailable"),
        HandshakeError::DisplayMirrored(_) => ("arrange_display", "display_mirrored"),
        HandshakeError::InputProtocol { .. } => ("await_client_hello", "input_protocol_mismatch"),
        HandshakeError::TransportOffer { .. } => ("await_client_hello", "transport_offer_refused"),
        HandshakeError::HelloUnavailable { .. } => ("send_server_hello", "hello_unavailable"),
        HandshakeError::DeskPrivacyRefused { .. } => ("desk_privacy", "desk_privacy_unproved"),
        HandshakeError::PeerClosed => ("handshake", "peer_closed"),
        HandshakeError::Transport(_) => ("handshake", "transport_error"),
        HandshakeError::UnexpectedMessage(_) => ("await_client_hello", "protocol_error"),
        HandshakeError::LeftBeforeHello { .. } => ("await_client_hello", "left_before_hello"),
    }
}

/// Returns the machine's sound, reporting whether it came back.
///
/// A Mac left silent after a session, with nobody told why, is the worst
/// outcome here, so a failed release is surfaced rather than swallowed.
fn release_audio(lease: Option<SessionAudioLease>) -> bool {
    let Some(mut lease) = lease else {
        return true;
    };
    let result = match &mut lease {
        SessionAudioLease::Capture(session) => session.stop(),
        SessionAudioLease::Mute(tap) => tap.release(),
    };
    if let Err(error) = result {
        eprintln!("local audio was not restored: {error}");
        return false;
    }
    true
}

/// Writes an attachment's `SESSION_END`: the class it ended with, how long
/// it lasted and what it sent. Frames sent is the field that separates "a
/// client connected" from "a desktop arrived".
fn emit_session_end(
    telemetry: &arcen_pier_macos::observability::HostTelemetry,
    scope: &arcen_pier_macos::observability::SessionScope,
    reason_class: &str,
    started: std::time::Instant,
    frames_sent: u64,
    summary: &arcen_telemetry::SessionSummary,
) {
    emit_session_event(
        telemetry,
        arcen_telemetry::LifecycleEventKind::SessionEnd,
        scope,
        arcen_telemetry::lifecycle_fields::session_end(
            reason_class,
            started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            frames_sent,
        )
        .map(|mut fields| {
            summary.insert_into(&mut fields);
            fields
        }),
        arcen_telemetry::names::target::SESSION,
        "session end",
    );
}

/// Emits a session record, doing nothing when its fields could not be built.
///
/// Field construction returns `Option` because the shared schema rejects a
/// value it does not declare. Folding that into the emit call keeps the
/// decision in one place instead of repeating an `if let` at every site, and
/// keeps a telemetry failure from reading like a session failure.
fn emit_session_event(
    telemetry: &arcen_pier_macos::observability::HostTelemetry,
    kind: arcen_telemetry::LifecycleEventKind,
    scope: &arcen_pier_macos::observability::SessionScope,
    fields: Option<arcen_telemetry::StructuredFields>,
    target: &str,
    message: &str,
) {
    if let Some(fields) = fields {
        telemetry.emit(kind, scope, fields, target, message);
    }
}

/// Serves one accepted connection, returning whether it failed.
///
/// Extracted from the accept loop so that the loop reads as accept, serve,
/// decide-whether-to-continue, and so the telemetry around a session sits
/// beside the session rather than between the accept and the next accept.
#[allow(clippy::too_many_lines)]
/// Every live session's shared Pier lifecycle in this agent. Steps are
/// reported where the agent already emits its session lifecycle telemetry;
/// ordering and the readiness-evidence rule are the shared crate's.
static LIFECYCLES: arcen_session::host_lifecycle::SessionLifecycles =
    arcen_session::host_lifecycle::SessionLifecycles::new();

fn log_lifecycle(
    key: &str,
    step: &'static str,
    report: arcen_session::host_lifecycle::LifecycleReport,
) {
    match report.to {
        Ok(state) => tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            session = key,
            step,
            from = report.from.map(|state| state.token()),
            state = state.token(),
            "Pier lifecycle"
        ),
        Err(error) => tracing::warn!(
            target: arcen_telemetry::names::target::SESSION,
            session = key,
            step,
            from = report.from.map(|state| state.token()),
            %error,
            "Pier lifecycle step refused"
        ),
    }
}

/// Ends a session's lifecycle however `serve_one` leaves: refused after
/// authentication, failed, or served.
struct LifecycleEnd(String);

impl Drop for LifecycleEnd {
    fn drop(&mut self) {
        log_lifecycle(&self.0, "ended", LIFECYCLES.ended(&self.0));
    }
}

fn apply_session_timezone(
    running_in_agent: bool,
    login_window: bool,
    enabled: bool,
    timezone: Option<&str>,
    session_id: &arcen_telemetry::CorrelationId,
) -> Option<arcen_pier_macos::timezone::SessionTimezoneLease> {
    if !enabled {
        return None;
    }
    if !running_in_agent {
        tracing::warn!(
            target: arcen_telemetry::names::target::SESSION,
            sid = %session_id,
            "macOS timezone redirection is available only in the per-session Agent Helper"
        );
        return None;
    }
    match arcen_pier_macos::timezone::begin_session_timezone(enabled, timezone, login_window) {
        arcen_pier_macos::timezone::SessionTimezoneOutcome::Applied(lease) => {
            let target = lease.target().to_owned();
            tracing::info!(
                target: arcen_telemetry::names::target::SESSION,
                sid = %session_id,
                to_timezone = %target,
                scope = "launchd_gui_session",
                "session timezone redirected for newly launched macOS apps"
            );
            Some(lease)
        }
        arcen_pier_macos::timezone::SessionTimezoneOutcome::UnsupportedAtLoginWindow => {
            tracing::warn!(
                target: arcen_telemetry::names::target::SESSION,
                sid = %session_id,
                "timezone redirection is unsupported at the macOS login window"
            );
            None
        }
        arcen_pier_macos::timezone::SessionTimezoneOutcome::UserDefinedTimezone => {
            tracing::info!(
                target: arcen_telemetry::names::target::SESSION,
                sid = %session_id,
                "timezone redirection skipped because the user already defines TZ"
            );
            None
        }
        arcen_pier_macos::timezone::SessionTimezoneOutcome::UnsupportedNotSessionAgent => {
            tracing::warn!(
                target: arcen_telemetry::names::target::SESSION,
                sid = %session_id,
                "timezone redirection is unsupported outside the launchd-managed Agent Helper"
            );
            None
        }
        arcen_pier_macos::timezone::SessionTimezoneOutcome::ShuttingDown => {
            tracing::warn!(
                target: arcen_telemetry::names::target::SESSION,
                sid = %session_id,
                "timezone redirection refused because the Agent Helper is shutting down"
            );
            None
        }
        arcen_pier_macos::timezone::SessionTimezoneOutcome::Absent => {
            tracing::warn!(
                target: arcen_telemetry::names::target::SESSION,
                sid = %session_id,
                "timezone redirection enabled but client timezone is absent; continuing without redirection"
            );
            None
        }
        arcen_pier_macos::timezone::SessionTimezoneOutcome::Invalid(message) => {
            tracing::warn!(
                target: arcen_telemetry::names::target::SESSION,
                sid = %session_id,
                timezone = %message,
                "authenticated client timezone is invalid; redirection skipped"
            );
            None
        }
        arcen_pier_macos::timezone::SessionTimezoneOutcome::Unsupported(timezone) => {
            tracing::warn!(
                target: arcen_telemetry::names::target::SESSION,
                sid = %session_id,
                %timezone,
                "authenticated client timezone is unavailable on this Mac; redirection skipped"
            );
            None
        }
        arcen_pier_macos::timezone::SessionTimezoneOutcome::Warning(message) => {
            tracing::warn!(
                target: arcen_telemetry::names::target::SESSION,
                sid = %session_id,
                error = %message,
                "timezone redirection failed; authenticated streaming continues"
            );
            None
        }
        arcen_pier_macos::timezone::SessionTimezoneOutcome::Disabled => None,
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn serve_one(
    socket: &mut arcen_pier_macos::net::PierSocket,
    peer: std::net::SocketAddr,
    stream_frames: Option<u64>,
    local_playback: arcen_session::pier_config::LocalPlayback,
    first_login_timeout: std::time::Duration,
    session_policy: &arcen_pier_macos::session::SessionPolicy,
    telemetry: &arcen_pier_macos::observability::HostTelemetry,
    timezone_redirection: bool,
    admission: Option<&std::sync::Arc<arcen_session::session_admission::SessionAdmissionRuntime>>,
    audio_channel_request: Option<AudioChannelRequest>,
) -> SessionOutcome {
    let mut stream_failed = false;
    println!("client connected from {peer}");
    let mut session_policy = session_policy.clone();
    // Before anything of the session touches Core Audio or VideoToolbox:
    // the first such call in this process is the warm-up's, on its own
    // thread, and a wedged Core Audio holds it (#597). The Deck waits a
    // bounded time and is told why it is refused.
    session_policy.encoder = match arcen_pier_macos::warmup::ready_for_deck().await {
        Ok(encoder) => encoder,
        Err(stalled) => {
            eprintln!("refusing the session: {stalled}");
            let _ = arcen_pier_macos::net::refuse_with_reason(socket, stalled.deck_reason()).await;
            return SessionOutcome::Refused;
        }
    };
    session_policy.microphone_backend_available =
        arcen_pier_macos::microphone_input::backend_available_if_enabled(
            session_policy.microphone_enabled,
        )
        .await
        .unwrap_or(false);
    session_policy.relay_carrier = audio_channel_request
        .as_ref()
        .map(|request| request.session);
    session_policy.service_checks_sign_in = audio_channel_request
        .as_ref()
        .is_some_and(|request| request.checks_sign_in);
    // One correlation id per accepted connection, so the auth result, the
    // stream start and the session end can be gathered from a log that
    // holds many sessions at once.
    let session_id = arcen_telemetry::CorrelationId::from_uuid_v4_bytes(
        arcen_pier_macos::observability::random_correlation_bytes(),
    );
    let session_started = std::time::Instant::now();
    match arcen_pier_macos::session::perform_for_peer(socket, peer.ip(), &session_policy, admission)
        .await
    {
        Ok(mut handshake) => {
            println!(
                "handshake complete: offered {}x{}",
                handshake.capture_width, handshake.capture_height
            );
            emit_session_event(
                telemetry,
                arcen_telemetry::LifecycleEventKind::SessionAuthOk,
                &scope_with_user(&session_id, Some(handshake.user.clone()), peer),
                arcen_telemetry::lifecycle_fields::session_auth_ok("pam", "console_user", None),
                arcen_telemetry::names::target::AUTH,
                "session auth ok",
            );
            let _active = ActiveSession::begin();
            // Never asleep under a Deck that is only watching.
            let awake = arcen_pier_macos::power::SleepAssertion::hold("Arcen Deck session");
            if !awake.is_held() {
                tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    "the power manager refused to keep this Mac awake for the session"
                );
            }
            let _timezone_lease = apply_session_timezone(
                audio_channel_request.is_some(),
                session_policy.login_window,
                timezone_redirection,
                handshake.authenticated_timezone.as_deref(),
                &session_id,
            );
            let lifecycle = LifecycleEnd(session_id.to_string());
            log_lifecycle(
                &lifecycle.0,
                "authenticated",
                LIFECYCLES.authenticated(&lifecycle.0),
            );
            // The login window is served to whoever authenticated, so that
            // they can sign in; only a user's desktop must belong to them.
            if !session_policy.login_window {
                if let Err(reason) = admit_session(&handshake.user, first_login_timeout).await {
                    eprintln!("refusing the session: {reason}");
                    let _ = arcen_pier_macos::net::refuse_with_reason(socket, &reason).await;
                    return SessionOutcome::Refused;
                }
            }
            // A Deck of this account came back after a lock-screen
            // hand-over: it takes the hand-over, whose guard and desk stay
            // armed until this attachment is set up (`commit` below); every
            // return before that locks the session (`abandon`, or the
            // hand-back when the Deck is gone, `end_unstreamed_attachment`).
            let takeover = take_over_handover().await;
            // Before anything of the session is shown: if this agent dies
            // while the Deck is attached, the session is still locked
            // (GAP-048). Armed while a taken hand-over's guard still is.
            // Nothing may be served that nothing would lock (#712 R5-10).
            let lock_guard = match arm_lock_guard(&session_policy, handshake.desk_privacy).await {
                Ok(guard) => guard,
                Err(refusal) => {
                    use arcen_session::console_session::owner_death;
                    tracing::error!(
                        target: arcen_telemetry::names::target::SESSION,
                        %refusal,
                        reason_class = owner_death::UNCOVERED_REASON_CLASS,
                        "refusing the session: nothing would lock it if this agent died"
                    );
                    let _ = arcen_pier_macos::net::refuse_with_reason(
                        socket,
                        owner_death::DECK_REASON_UNCOVERED,
                    )
                    .await;
                    takeover.abandon().await;
                    return SessionOutcome::Refused;
                }
            };
            // The desk goes private before anything of the session is shown
            // (ADR 0025 §5), as far as this Mac can make it; only a required
            // desk that cannot be made private refuses the session.
            let mut desk_privacy = match arm_desk_privacy(&session_policy, handshake.desk_privacy)
                .await
            {
                Ok(privacy) => privacy,
                Err(refusal) => {
                    tracing::error!(
                        target: arcen_telemetry::names::target::SESSION,
                        reason = refusal.token(),
                        "refusing the session: the administrator requires desk privacy and the desk could not be made private"
                    );
                    let _ =
                        arcen_pier_macos::net::refuse_with_reason(socket, &refusal.deck_reason())
                            .await;
                    takeover.abandon().await;
                    return SessionOutcome::Refused;
                }
            };
            let desk_updates = desk_privacy
                .as_mut()
                .and_then(arcen_pier_macos::desk_privacy::DeskPrivacy::take_updates);

            // A user's agent shows its own desktop, prompts included; the
            // login window's has no prompt to show.
            let prompt_on_screen =
                !session_policy.login_window && session_policy.serving_uid.is_some();
            let mut session_audio =
                match start_session_audio(&handshake, local_playback, prompt_on_screen).await {
                    Ok(audio) => audio,
                    Err(reason) => {
                        eprintln!("refusing the session: {reason}");
                        // Without this the Deck sees only a reset connection.
                        let _ = arcen_pier_macos::net::refuse_with_reason(
                            socket,
                            deck_reason_for_audio_refusal(&reason),
                        )
                        .await;
                        takeover.abandon().await;
                        return SessionOutcome::Refused;
                    }
                };

            // The Deck is told what it is actually getting, not what was
            // negotiated. A client that negotiated audio and is never told
            // otherwise waits for it: measured here as a session that decoded
            // its first video frame and then sat for sixty seconds before
            // giving up with "timed out waiting for media". The Linux Pier has
            // always sent this result when capture cannot start, and macOS
            // sent nothing at all.
            println!(
                "{}",
                session_audio_line(
                    handshake.audio.is_enabled(),
                    session_audio.delivers,
                    session_audio.delivers && arcen_pier_macos::audio::output_is_running(),
                )
            );
            let delivered = if session_audio.delivers {
                handshake.audio
            } else {
                arcen_media::audio::ResolvedAudioStream::disabled(
                    handshake.audio.mode,
                    arcen_protocol::messages::AudioStreamReason::CaptureUnavailable,
                )
            };
            if let Err(error) = send_audio_result(socket, delivered).await {
                end_unstreamed_attachment(
                    takeover,
                    MacAttachmentEnd {
                        socket,
                        serving_uid: session_policy.serving_uid,
                        desk_privacy: &mut desk_privacy,
                        handshake: &mut handshake,
                        audio: session_audio.lease.take(),
                        lock_guard,
                        mirror_watch: None,
                        audio_failed: false,
                        handover: false,
                    },
                )
                .await;
                // After the hand-back, never before it: the lock comes first
                // (ADR 0025), and a diagnostic must not hold it up (R3-01).
                tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    %error,
                    "ended the session because the audio result was not delivered"
                );
                return SessionOutcome::Failed;
            }
            // Audio never shares the session socket with video on the way
            // to the service, which puts it on the Deck's audio lane.
            let audio_channel = match audio_channel_request {
                Some(request)
                    if std::env::var("ARCEN_AUDIO_SIDE_CHANNEL").as_deref() != Ok("0") =>
                {
                    match arcen_pier_macos::relay::open_audio_channel(
                        std::path::Path::new(arcen_pier_macos::relay::AGENT_SOCKET),
                        request.kind,
                        request.service_uid,
                        request.session,
                    )
                    .await
                    {
                        Ok(channel) => Some(channel),
                        Err(error) => {
                            eprintln!(
                                "audio side channel unavailable; audio shares the session socket to the service: {error}"
                            );
                            None
                        }
                    }
                }
                _ => None,
            };
            // The shared receiver is started before the device is opened, so
            // a stream it refuses never admits a session to the hub.
            let mut session_microphone = if handshake.microphone.is_enabled() {
                match arcen_pier_macos::microphone_input::MicrophoneSessionBinding::new(
                    handshake.microphone.generation,
                )
                .map_err(arcen_pier_macos::microphone_input::MicrophoneIngressError::Device)
                .and_then(|binding| {
                    arcen_pier_macos::microphone_input::PreparedMicrophone::new(
                        binding,
                        handshake.microphone,
                    )
                }) {
                    Ok(prepared) => {
                        match arcen_pier_macos::microphone_input::NativeMicrophoneDevice::open(
                            prepared.binding(),
                        ) {
                            Ok(device) => Some(prepared.attach(device, session_id.clone())),
                            Err(error) => {
                                eprintln!(
                                    "microphone device unavailable after negotiation: {error:?}"
                                );
                                None
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("microphone disabled after negotiation: {error:?}");
                        None
                    }
                }
            } else {
                None
            };
            let delivered_microphone =
                if handshake.microphone.is_enabled() && session_microphone.is_none() {
                    arcen_media::audio::ResolvedMicrophoneStream::disabled(
                        handshake.microphone.generation,
                        arcen_protocol::messages::MicrophoneStreamReason::BackendUnavailable,
                    )
                } else {
                    handshake.microphone
                };
            if let Err(error) = send_microphone_result(socket, delivered_microphone).await {
                end_unstreamed_attachment(
                    takeover,
                    MacAttachmentEnd {
                        socket,
                        serving_uid: session_policy.serving_uid,
                        desk_privacy: &mut desk_privacy,
                        handshake: &mut handshake,
                        audio: session_audio.lease.take(),
                        lock_guard,
                        mirror_watch: None,
                        audio_failed: false,
                        handover: false,
                    },
                )
                .await;
                // After the hand-back, never before it: the lock comes first
                // (ADR 0025), and a diagnostic must not hold it up (R3-01).
                tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    %error,
                    "ended the session because the microphone result was not delivered"
                );
                return SessionOutcome::Failed;
            }

            // The last refusal before the stream: this agent's stop is a
            // refusal too. The attachment starts and registers in one step
            // (`SESSION_STREAM_START` is queued only when it registers), so
            // a stream never starts after the stop began, a stop's end always
            // follows the start, and a refused attach emits no start. The
            // end is then written once, by the stream below or by the stop,
            // whichever claims it first. The hand-back is the one an
            // unstreamed attachment takes: lock first, then the rest.
            let sent_frames = arcen_telemetry::SentFrames::default();
            let Some(streaming) = agent_stop::STREAMING.register_with(
                agent_stop::EndRecord {
                    telemetry: telemetry.clone(),
                    scope: scope_with_user(&session_id, Some(handshake.user.clone()), peer),
                    started: session_started,
                    frames: sent_frames.clone(),
                    summary: session_summary(&handshake, None),
                },
                || {
                    emit_session_event(
                        telemetry,
                        arcen_telemetry::LifecycleEventKind::SessionStreamStart,
                        &scope_with_user(&session_id, Some(handshake.user.clone()), peer),
                        arcen_telemetry::lifecycle_fields::session_stream_start(
                            stream_start_fields(&handshake),
                        ),
                        arcen_telemetry::names::target::MEDIA,
                        "session stream start",
                    );
                },
            ) else {
                end_unstreamed_attachment(
                    takeover,
                    MacAttachmentEnd {
                        socket,
                        serving_uid: session_policy.serving_uid,
                        desk_privacy: &mut desk_privacy,
                        handshake: &mut handshake,
                        audio: session_audio.lease.take(),
                        lock_guard,
                        mirror_watch: None,
                        audio_failed: false,
                        handover: false,
                    },
                )
                .await;
                tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    "the agent is stopping: this attachment was not started"
                );
                return SessionOutcome::Failed;
            };

            // A shown desk is arranged only now, after the last return
            // before the stream: every ending from here is the hand-back,
            // which gives the desk back before the guard and its record go
            // (A3-05). The record exists, so the recovery after an agent that
            // dies gives a person's own mirror sets back from beside it
            // (shared `ATTACH_STEPS`, A1-03). A shown desk has no desk
            // privacy to come before (F-01 is a private desk's).
            let mut places_unread = false;
            if let (Some(cover), Some(desk)) = (
                lock_guard
                    .as_ref()
                    .map(arcen_pier_macos::lock_guard::LockGuard::cover),
                handshake.desk_arrangement.take().or_else(|| {
                    handshake
                        .multi_monitor_displays
                        .as_mut()
                        .and_then(|m| m.desk.take())
                }),
            ) {
                // A copy, so a step that panics loses none of it.
                let mut plan = handshake.multi_monitor.clone();
                let arranged = off_executor("desk-arrange", move || {
                    // Match My Layout's input takes every display's new place
                    // or none.
                    let (desk, unread) = desk.arrange_and_place(cover, || {
                        plan.as_mut().is_none_or(|plan| {
                            plan.take_arranged_origins(arcen_pier_macos::displays::point_bounds)
                        })
                    });
                    (desk, unread, plan)
                });
                if let Some((desk, unread, plan)) = arranged.await {
                    // Still owed after a failure too: the hand-back gives it
                    // to the guard's recovery.
                    places_unread = unread;
                    handshake.desk_arrangement = desk;
                    handshake.multi_monitor = plan;
                }
            }
            // The Deck is told when the host kept its own main display: a
            // private desk, or an arrangement that failed.
            arcen_pier_macos::attached_desk::note_main_display(
                handshake
                    .arranged_display
                    .as_ref()
                    .map(arcen_pier_macos::virtual_display::VirtualDisplay::display_id)
                    .or_else(|| {
                        handshake.multi_monitor.as_ref().and_then(|plan| {
                            plan.monitors
                                .iter()
                                .find(|monitor| monitor.is_primary)
                                .map(|monitor| monitor.display.display_id)
                        })
                    }),
            );

            // A Mirror chosen, or reapplied by macOS, while the Deck is
            // attached is undone; it never ends the session (#842). Started
            // after the last return before the stream, so every attachment
            // that has one ends through the hand-back below, which stops it
            // and joins it on its teardown worker before the desk is
            // restored and the displays go.
            let mirror_watch = arcen_pier_macos::display_mirror::MirrorWatch::start(
                handshake
                    .arranged_display
                    .as_ref()
                    .map(arcen_pier_macos::virtual_display::VirtualDisplay::display_id)
                    .into_iter()
                    .chain(
                        handshake
                            .multi_monitor_displays
                            .as_ref()
                            .and(handshake.multi_monitor.as_ref())
                            .into_iter()
                            .flat_map(|plan| {
                                plan.monitors
                                    .iter()
                                    .map(|monitor| monitor.display.display_id)
                            }),
                    )
                    .collect(),
            );

            log_lifecycle(
                &lifecycle.0,
                "stream_started",
                LIFECYCLES.stream_started(
                    &lifecycle.0,
                    arcen_session::host_lifecycle::NativeReadinessEvidence {
                        // PAM authenticated this user for this console.
                        session_identity: !handshake.user.is_empty(),
                        // The capture display resolved a real geometry.
                        outputs_verified: handshake.capture_width > 0
                            && handshake.capture_height > 0,
                        // The handshake resolved an encoder contract.
                        media_verified: handshake.fps > 0,
                        // The input session was negotiated in the handshake.
                        input_verified: true,
                    },
                ),
            );

            // Set up, its own guard and desk armed: the stream owns the
            // session now, and every ending from here goes through
            // `end_attachment`, which locks. A streamed sign-in's hand-over
            // held while this attachment was set up is taken over too.
            let _streaming = takeover.commit(desk_privacy.is_some());
            let privacy_lost = desk_privacy
                .as_ref()
                .map(arcen_pier_macos::desk_privacy::DeskPrivacy::lost);
            // A desk that can no longer be kept private ends the session
            // (`DeskPrivacy::lost`); the hand-back below locks it first.
            let outcome = serve_watched(
                |sent_frames| {
                    // Unread places start no stream, and so no input: the
                    // hand-back below locks and gives the desk to recovery.
                    let serving = (!places_unread).then(|| {
                        serve_desktop(
                            socket,
                            &handshake,
                            stream_frames,
                            telemetry.clone(),
                            session_id.clone(),
                            session_microphone.as_mut(),
                            // The capture this session negotiated, not `None`. The lease
                            // was started, announced to the Deck as enabled, and released
                            // at the end — and never handed to the streamer, so nothing
                            // ever drained it. The host promised audio and then held the
                            // only thing that could produce it.
                            if session_audio.delivers {
                                match session_audio.lease.as_mut() {
                                    Some(SessionAudioLease::Capture(session)) => Some(session),
                                    _ => None,
                                }
                            } else {
                                None
                            },
                            audio_channel,
                            desk_updates,
                            sent_frames,
                        )
                    });
                    async move {
                        match serving {
                            Some(serving) => serving.await,
                            None => Err(unread_places()),
                        }
                    }
                },
                privacy_lost.as_deref(),
                handshake.lock_screen.then(session_unlocked),
                sent_frames,
            )
            .await;
            // The Deck has left, however the stream ended: a newcomer waits
            // for this teardown instead of being told the Mac is busy.
            if let Some(admission) = handshake.admission.as_ref() {
                admission.departed();
            }
            if matches!(outcome, Watched::WatchEnded { .. }) {
                // Why the desk's privacy ended the session, as the shared
                // verdict says: a console another account (or the login
                // window) took over is not a privacy failure.
                let reason = deck_reason_for_privacy_end(
                    desk_privacy
                        .as_ref()
                        .and_then(arcen_pier_macos::desk_privacy::DeskPrivacy::end_verdict),
                    session_policy.serving_uid,
                );
                let _ = arcen_pier_macos::net::refuse_with_reason(socket, &reason).await;
            }
            if let Some(microphone) = session_microphone.as_mut() {
                let _ = microphone.shutdown_wait("session_end").await;
            }
            // How the stream ended, decided once (shared `StreamEnd`): what
            // the Deck is told, the `SESSION_END` class and the departure
            // the hand-back locks for. `None`: the desk watch ended it and
            // has told the Deck already.
            let (stream_end, reason_class, frames_sent) = match &outcome {
                Watched::WatchEnded { frames_sent } => {
                    stream_failed = true;
                    let end = arcen_session::console_session::desk_privacy::WatchSessionEnd::new(
                        desk_privacy
                            .as_ref()
                            .and_then(arcen_pier_macos::desk_privacy::DeskPrivacy::end_verdict),
                        *frames_sent,
                    );
                    (None, end.reason_class, end.frames_sent)
                }
                Watched::SignedIn { frames_sent } => {
                    tracing::info!(
                        target: arcen_telemetry::names::target::SESSION,
                        frames_sent,
                        "the session was unlocked at its lock screen: the attachment ends \
                         without a lock and the Deck follows it into the desktop"
                    );
                    (
                        Some(StreamEnd::SignedIn),
                        StreamEnd::SignedIn.reason_class(),
                        *frames_sent,
                    )
                }
                Watched::Stream(Ok(stats)) => {
                    (Some(StreamEnd::Completed), "completed", stats.frames_sent)
                }
                Watched::Stream(Err(ended)) => {
                    eprintln!("stream ended: {ended}");
                    // The real count, not zero. A client that vanishes after
                    // an hour is the ordinary way a remote session ends, and
                    // reporting nothing sent made it indistinguishable from a
                    // session that never produced a picture at all.
                    let end = StreamEnd::classify(ended.error.end_cause(), ended.stats.frames_sent);
                    if end == StreamEnd::CaptureStopped {
                        tracing::warn!(
                            target: arcen_telemetry::names::target::SESSION,
                            reason_class = end.reason_class(),
                            frames_sent = ended.stats.frames_sent,
                            detail = %ended.error,
                            "a person stopped screen capture with the system's Stop Sharing; the \
                             Deck is told and the session is locked"
                        );
                    }
                    (Some(end), end.reason_class(), ended.stats.frames_sent)
                }
            };
            if stream_end.is_some_and(StreamEnd::is_failure) {
                stream_failed = true;
            }
            // Frames sent is the field that separates "a client connected"
            // from "a desktop arrived"; without it a session that produced
            // nothing reads exactly like one that worked.
            let stream_stats = match &outcome {
                Watched::Stream(Ok(stats)) => Some(stats),
                Watched::Stream(Err(ended)) => Some(&ended.stats),
                Watched::WatchEnded { .. } | Watched::SignedIn { .. } => None,
            };
            let summary = session_summary(&handshake, stream_stats);
            // Queued in the claim's own step: a stop that took the record
            // writes it instead, and none can slip between this claim and the
            // queueing to flush before it.
            let end_scope = scope_with_user(&session_id, Some(handshake.user.clone()), peer);
            streaming.claim_end_with(|| {
                emit_session_end(
                    telemetry,
                    &end_scope,
                    reason_class,
                    session_started,
                    frames_sent,
                    &summary,
                );
            });
            let handover = stream_end == Some(StreamEnd::SignedIn);
            // No repair races the hand-back's lock or teardown (#842).
            if let Some(watch) = &mirror_watch {
                watch.signal_stop();
            }
            let (audio_failed, lock_guard) = {
                let mut hand_back = MacAttachmentEnd {
                    socket,
                    serving_uid: session_policy.serving_uid,
                    desk_privacy: &mut desk_privacy,
                    handshake: &mut handshake,
                    audio: session_audio.lease.take(),
                    lock_guard,
                    mirror_watch,
                    audio_failed: false,
                    handover,
                };
                end_attachment(&mut hand_back, stream_end).await;
                (hand_back.audio_failed, hand_back.lock_guard.take())
            };
            if audio_failed {
                stream_failed = true;
            }
            // Only a signed-in user's agent serves a lock screen.
            if handover && let Some(uid) = session_policy.serving_uid {
                hold_handover(uid, desk_privacy.take(), handshake.desk_privacy, lock_guard);
            }
            if stream_failed {
                SessionOutcome::Failed
            } else {
                SessionOutcome::Served
            }
        }
        Err(arcen_pier_macos::session::HandshakeError::LeftBeforeHello {
            admission,
            passed_over,
        }) => {
            // The lock comes first: a blocked stdout must not hold it up
            // (D-01).
            let locked = end_before_hello(session_policy.serving_uid, admission, &session_id).await;
            // The lock is claimed only when the hand-back confirmed it
            // (R5-08): a refused lock past its grace, a console that left
            // the account and an abandoned hand-over are not.
            if locked {
                println!(
                    "the Deck left before its hello ({passed_over} relay record(s) passed \
                     over); its departure locked the session"
                );
            } else {
                println!(
                    "the Deck left before its hello ({passed_over} relay record(s) passed \
                     over); its departure ended the attachment, the session lock was not \
                     confirmed (see the log)"
                );
            }
            SessionOutcome::Left
        }
        // The Deck left before answering its sign-in: not a failed sign-in.
        // The service owns the connection and records how it ended
        // (`SESSION_PREAUTH_END`, `AgentRegistry::record_before_sign_in`).
        Err(arcen_pier_macos::session::HandshakeError::PeerClosed) => {
            println!("the Deck left before signing in");
            SessionOutcome::Refused
        }
        // The display made for the Deck stayed a mirror (#842): the Deck is
        // told what to change, never the generic capture failure. Nothing
        // of the session was armed or shown.
        Err(error @ arcen_pier_macos::session::HandshakeError::DisplayMirrored(_)) => {
            let _ = arcen_pier_macos::net::refuse_with_reason(
                socket,
                arcen_session::session_setup::DECK_REASON_DISPLAY_MIRRORED,
            )
            .await;
            report_handshake_failure(telemetry, &error, &session_id, peer);
            SessionOutcome::Refused
        }
        // A Deck whose hello is refused after sign-in (another input
        // revision, no offer of this connection's transport, or a host hello
        // that cannot be built) is told why,
        // and its authenticated attachment ends through the one before-hello
        // hand-back (lock first, restore, hand-over). Neither waits for the
        // other: a blocked write to the Deck must not hold the lock up
        // (D-01), and the refusal write has its own timeout.
        Err(error) => match error.into_hello_refusal() {
            Ok((reason, admission, error)) => {
                let (locked, sent) = tokio::join!(
                    end_before_hello(session_policy.serving_uid, admission, &session_id),
                    arcen_pier_macos::net::refuse_with_reason(socket, &reason),
                );
                report_handshake_failure(telemetry, &error, &session_id, peer);
                println!(
                    "{reason}; its attachment ended, the session {} and the Deck {} told",
                    if locked {
                        "was locked"
                    } else {
                        "lock was not confirmed (see the log)"
                    },
                    if sent.is_ok() { "was" } else { "could not be" },
                );
                SessionOutcome::Refused
            }
            Err(error) => {
                report_handshake_failure(telemetry, &error, &session_id, peer);
                SessionOutcome::Refused
            }
        },
    }
}

/// The Deck proved its account and left before its `client_hello` reached
/// this agent: it was closed, or lost its connection, while the session was
/// set up (#589). Not a failed handshake, and the session is never ended.
/// This Pier has no resume hold, so the departure is final and the session
/// is locked first, as when a Deck leaves its stream (ADR 0025 §4, shared
/// `Departure::DeckLeft`), in the shared order [`end_attachment`] takes. A
/// Deck of the account back after a lock-screen hand-over took it; it ended
/// before it streamed, so the hand-over is abandoned, which locks first.
/// Nothing of the session was armed or shown yet. The agent then parks for
/// the next Deck. Returns whether the session was confirmed locked.
async fn end_before_hello(
    serving_uid: Option<u32>,
    admission: Option<arcen_pier_macos::session::AdmissionGuard>,
    session_id: &arcen_telemetry::CorrelationId,
) -> bool {
    tracing::info!(
        target: arcen_telemetry::names::target::SESSION,
        sid = %session_id,
        "the Deck left before its hello reached the session; the attachment ends as the Deck's \
         departure, the session locked first"
    );
    // A newcomer waits for this hand-back instead of being told the Mac is
    // busy.
    if let Some(admission) = admission.as_ref() {
        admission.departed();
    }
    let mut host = PreHelloEnd {
        serving_uid,
        admission,
        locked: false,
    };
    finish_before_hello(
        take_over_handover().await,
        &mut host,
        HandoverTakeover::abandon,
    )
    .await;
    // An abandoned hand-over never asks `host` to lock, so stays `false`.
    host.locked
}

/// [`end_before_hello`]'s hand-back: a taken hand-over is `abandon`ed (it
/// locks first), any other attachment is ended by `host` as a lost
/// transport, which locks first too.
async fn finish_before_hello<A, F>(
    takeover: HandoverTakeover,
    host: &mut impl AttachmentEnd,
    abandon: A,
) -> LockOutcome
where
    A: FnOnce(HandoverTakeover) -> F,
    F: std::future::Future<Output = ()>,
{
    if takeover.pending.is_some() {
        abandon(takeover).await;
        return LockOutcome::NotOurs;
    }
    end_attachment(host, Some(StreamEnd::TransportLost)).await
}

/// An attachment set up, but not streaming yet, whose Deck could not be
/// sent its sound or microphone result: the transport is gone, so it ends
/// as a lost transport through the one hand-back (ADR 0025 §4), which
/// locks and waits for the lock before its desk privacy and lock guard are
/// given up. A taken hand-over is abandoned instead, which locks first too,
/// and this attachment's own desk and guard follow it
/// ([`finish_before_hello`]).
async fn end_unstreamed_attachment(
    takeover: HandoverTakeover,
    mut hand_back: MacAttachmentEnd<'_>,
) {
    // A newcomer waits for this hand-back instead of being told the Mac is
    // busy.
    if let Some(admission) = hand_back.handshake.admission.as_ref() {
        admission.departed();
    }
    finish_before_hello(takeover, &mut hand_back, HandoverTakeover::abandon).await;
}

/// The hand-back of an attachment whose Deck left before its hello
/// ([`end_before_hello`]): only the lock, and its wait, have anything to do.
/// The Deck is gone, and no desk privacy, sound, display or lock guard was
/// armed yet; the handshake's displays went with it.
struct PreHelloEnd {
    serving_uid: Option<u32>,
    admission: Option<arcen_pier_macos::session::AdmissionGuard>,
    /// Whether the session was confirmed locked: by the first lock, or by
    /// the wait for the lock screen that followed a refusal.
    locked: bool,
}

impl AttachmentEnd for PreHelloEnd {
    async fn tell_deck(&mut self, _reason: &str) {}

    async fn lock(&mut self, departure: arcen_session::console_session::Departure) -> LockOutcome {
        let outcome = lock_on_departure(self.serving_uid, departure, false).await;
        self.locked = outcome == LockOutcome::Locked;
        outcome
    }

    async fn await_lock_screen(
        &mut self,
        locked: LockOutcome,
        departure: arcen_session::console_session::Departure,
    ) {
        if let Some(end) = await_departure_lock(
            locked,
            departure,
            self.serving_uid,
            false,
            None,
            self.admission.as_ref(),
        )
        .await
        {
            self.locked = end == arcen_session::console_session::lock_wait::LockWaitEnd::Locked;
        }
    }

    async fn restore_outputs(&mut self) {}

    fn restore_audio(&mut self) {}

    async fn release_input(&mut self) {}

    fn release_guard(&mut self) {}
}

static LOCK_GUARD_SLOT: arcen_pier_macos::blocking::BlockingSlot =
    arcen_pier_macos::blocking::BlockingSlot::new();

/// Records a signed-in user's attachment and starts its lock guard
/// (`lock_guard`): never at the login window (nobody is signed in) nor in
/// `serve`, which are `Ok(None)`.
///
/// # Errors
///
/// [`UncoveredAttachment`](arcen_session::console_session::owner_death::UncoveredAttachment)
/// when neither the guard nor the record could be armed: nothing would lock
/// the session if this agent died, so it must not be served (#712 R5-10).
async fn arm_lock_guard(
    policy: &arcen_pier_macos::session::SessionPolicy,
    plan: Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan>,
) -> Result<
    Option<arcen_pier_macos::lock_guard::LockGuard>,
    arcen_session::console_session::owner_death::UncoveredAttachment,
> {
    let Some(uid) = policy.serving_uid.filter(|_| !policy.login_window) else {
        return Ok(None);
    };
    // The desk the agent keeps private is kept dark by the guard too, and a
    // required one is never given back unlocked by it.
    let private =
        plan.is_some_and(arcen_session::console_session::desk_privacy::DeskPrivacyPlan::protects);
    let desk = arcen_session::console_session::lock_wait::WaitingDesk::new(private, plan);
    // Another attachment of this agent may be arming at the same moment (a
    // streamed sign-in's hold beside a reconnecting Deck, #595): its arming
    // is waited for, not taken for a failure of this one.
    let armed = run_when_free(
        "arcen-macos-lock-guard",
        &LOCK_GUARD_SLOT,
        LOCK_GUARD_SLOT_WAIT,
        move || arcen_pier_macos::lock_guard::LockGuard::arm(uid, desk),
    )
    .await;
    covered_lock_guard(armed).map(Some)
}

/// How long an arming waits for another arming of this agent to finish:
/// that one waits at most two seconds for its guard to report itself
/// armed, then writes its record.
const LOCK_GUARD_SLOT_WAIT: Duration = Duration::from_secs(5);

/// How often a job waiting for its slot looks again.
const SLOT_POLL: Duration = Duration::from_millis(25);

/// Runs `job` on `slot` once the slot is free, waiting up to `wait` for a
/// job already running there. Only the job's own failure, or a slot still
/// busy after the wait, is an error.
async fn run_when_free<T, F>(
    name: &str,
    slot: &'static arcen_pier_macos::blocking::BlockingSlot,
    wait: Duration,
    job: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: Fn() -> T + Clone + Send + 'static,
{
    use arcen_pier_macos::blocking::ExclusiveFailure;
    enum Attempt {
        Busy,
        Failed(String),
    }
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match arcen_pier_macos::blocking::run_exclusive(
            name,
            slot,
            |failure| match failure {
                ExclusiveFailure::Busy => Attempt::Busy,
                other => Attempt::Failed(format!("{other:?}")),
            },
            job.clone(),
        )
        .await
        {
            Ok(done) => return Ok(done),
            Err(Attempt::Failed(error)) => return Err(error),
            Err(Attempt::Busy) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(SLOT_POLL).await;
            }
            Err(Attempt::Busy) => {
                return Err(format!("{name} was still busy after {}s", wait.as_secs()));
            }
        }
    }
}

/// The armed guard, when it covers the attachment (shared
/// `OwnerDeathCover`): a guard, a record or both.
fn covered_lock_guard(
    armed: Result<arcen_pier_macos::lock_guard::LockGuard, String>,
) -> Result<
    arcen_pier_macos::lock_guard::LockGuard,
    arcen_session::console_session::owner_death::UncoveredAttachment,
> {
    let guard = armed.map_err(|error| {
        tracing::error!(
            target: arcen_telemetry::names::target::SESSION,
            %error,
            "the lock guard could not be armed"
        );
        arcen_session::console_session::owner_death::UncoveredAttachment
    })?;
    guard.admit()
}

static DESK_PRIVACY_SLOT: arcen_pier_macos::blocking::BlockingSlot =
    arcen_pier_macos::blocking::BlockingSlot::new();

/// Makes the desk private for a signed-in user's session when this
/// session's plan protects it (`privacy.desk` and the Deck's choice, ADR
/// 0025 §5): never at the login window (nothing private is shown, and its
/// only input is virtual HID, which an event filter cannot tell from the
/// desk's) nor in `serve`. A best-effort plan keeps what it can and tells
/// the Deck the rest; only a required plan refuses.
async fn arm_desk_privacy(
    policy: &arcen_pier_macos::session::SessionPolicy,
    plan: Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan>,
) -> Result<
    Option<arcen_pier_macos::desk_privacy::DeskPrivacy>,
    arcen_session::console_session::desk_privacy::DeskPrivacyRefusal,
> {
    use arcen_session::console_session::desk_privacy::{
        DeckInputRoute, DeskPrivacyRefusal, DeskPrivacyState,
    };
    let Some((uid, plan)) = policy
        .serving_uid
        .zip(plan)
        .filter(|(_, plan)| plan.protects() && !policy.login_window)
    else {
        if let Some(plan) = plan {
            tracing::info!(
                target: arcen_telemetry::names::target::SESSION,
                plan = ?plan,
                "the desk stays live while the Deck is attached"
            );
        }
        return Ok(None);
    };
    let route = match arcen_pier_macos::input::input_backend() {
        arcen_pier_macos::input::InputBackend::CoreGraphics => DeckInputRoute::PostedEvents,
        arcen_pier_macos::input::InputBackend::VirtualKeyboard(_)
        | arcen_pier_macos::input::InputBackend::VirtualHidOnly(_) => {
            DeckInputRoute::VirtualHidDevices
        }
    };
    let mut state = DeskPrivacyState::new(plan);
    // The hello told `not_private` until arming reads the desk back
    // (`desk_privacy::hello_status`), so what arming finds is told as an update.
    state.mark_told(arcen_pier_macos::desk_privacy::PENDING_STATUS);
    let privacy = arcen_pier_macos::blocking::run_exclusive(
        "arcen-macos-desk-privacy",
        &DESK_PRIVACY_SLOT,
        |_| DeskPrivacyRefusal::InputFilterUnavailable,
        move || arcen_pier_macos::desk_privacy::DeskPrivacy::arm(uid, state, route),
    )
    .await??;
    tracing::info!(
        target: arcen_telemetry::names::target::SESSION,
        plan = ?plan,
        "the desk is private while the Deck is attached, as far as this Mac can make it"
    );
    Ok(Some(privacy))
}

/// What the Deck is told when the desk's privacy ends its session: the
/// shared [`WatchVerdict::deck_refusal`] for who holds the console now,
/// naming another account the way a refused connection does
/// (`console::other_user_refusal`).
///
/// [`WatchVerdict::deck_refusal`]: arcen_session::console_session::desk_privacy::WatchVerdict::deck_refusal
fn deck_reason_for_privacy_end(
    verdict: Option<arcen_session::console_session::desk_privacy::WatchVerdict>,
    serving_uid: Option<u32>,
) -> String {
    use arcen_session::console_session::ConsoleRefusal;
    use arcen_session::console_session::desk_privacy::WatchVerdict;
    let holder = arcen_pier_macos::console::console_holder();
    let refusal = match (verdict, serving_uid) {
        (Some(verdict), Some(uid)) => verdict.deck_refusal(uid, holder),
        _ => None,
    }
    .unwrap_or(ConsoleRefusal::PrivacyUnavailable);
    tracing::warn!(
        target: arcen_telemetry::names::target::SESSION,
        reason = refusal.token(),
        console_left = verdict == Some(WatchVerdict::ConsoleLeft),
        "the desk watch ends the Deck's session"
    );
    if refusal == ConsoleRefusal::OtherUser {
        arcen_pier_macos::console::other_user_refusal(
            arcen_pier_macos::console::console_owner().as_deref(),
        )
    } else {
        refusal.deck_reason().to_owned()
    }
}

/// How a stream under the desk watch ended.
#[derive(Debug)]
enum Watched<T> {
    /// The stream ended by itself.
    Stream(T),
    /// The desk watch ended the session and dropped the stream, and its
    /// statistics with it; `frames_sent` is the tally the stream kept.
    WatchEnded { frames_sent: u64 },
    /// The session served at its lock screen was unlocked
    /// (`lock_screen_sign_in`); the stream was dropped.
    SignedIn { frames_sent: u64 },
}

/// Runs the stream `serve` builds around this session's frame tally until
/// it ends, until `privacy_lost` is set, or until `unlocked` resolves (a
/// session served at its lock screen). The tally is the caller's, so a stop
/// can read it too, and is read here after the stream is dropped, so a
/// watch-ended session reports what its own stream sent.
async fn serve_watched<T, F, U>(
    serve: impl FnOnce(arcen_telemetry::SentFrames) -> F,
    privacy_lost: Option<&std::sync::atomic::AtomicBool>,
    unlocked: Option<U>,
    sent_frames: arcen_telemetry::SentFrames,
) -> Watched<T>
where
    F: std::future::Future<Output = T>,
    U: std::future::Future<Output = ()>,
{
    let served = serve(sent_frames.clone());
    let lost = async {
        match privacy_lost {
            Some(lost) => privacy_lost_wait(lost).await,
            None => std::future::pending().await,
        }
    };
    let unlocked = async {
        match unlocked {
            Some(unlocked) => unlocked.await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        outcome = served => Watched::Stream(outcome),
        () = lost => Watched::WatchEnded {
            frames_sent: sent_frames.count(),
        },
        () = unlocked => Watched::SignedIn {
            frames_sent: sent_frames.count(),
        },
    }
}

/// Resolves once the session served at its lock screen reads unlocked on
/// the console (shared `lock_screen_sign_in::UnlockWatch`): a reading that
/// fails, or a session that is not on the console, is not an unlock.
async fn session_unlocked() {
    use arcen_session::console_session::lock_screen_sign_in::{UNLOCK_POLL, UnlockWatch};
    let mut watch = UnlockWatch::new();
    loop {
        tokio::time::sleep(UNLOCK_POLL).await;
        let reading = match (
            arcen_pier_macos::screen_lock::screen_is_locked(),
            arcen_pier_macos::screen_lock::session_on_console(),
        ) {
            (Some(false), Some(true)) => Some(false),
            (Some(true), _) => Some(true),
            _ => None,
        };
        if watch.reading(reading) {
            return;
        }
    }
}

/// A lock-screen hand-over this agent holds (shared
/// `lock_screen_sign_in::HandoverHold`): the session was unlocked at its
/// lock screen and the attachment ended without a lock. The desk stays as
/// private as the attachment had it and the lock guard stays armed until a
/// Deck of the account attaches ([`take_over_handover`]) or the hold runs
/// out ([`expire_handover`]), which locks the session.
struct PendingHandover {
    generation: u64,
    hold: arcen_session::console_session::lock_screen_sign_in::HandoverHold,
    uid: u32,
    desk_privacy: Option<arcen_pier_macos::desk_privacy::DeskPrivacy>,
    desk_plan: Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan>,
    lock_guard: Option<arcen_pier_macos::lock_guard::LockGuard>,
    /// The hold ran out and [`expire_handover`] is locking the session; it
    /// stays here until the desk is given back, so a Deck that attaches
    /// meanwhile waits for that instead of arming over it.
    expiring: bool,
    /// A Deck stopped waiting for this expiry ([`HANDOVER_EXPIRY_WAIT`]) and
    /// took its guard and desk ([`take_over_handover`]); the expiry keeps
    /// only its lock, and later Decks do not wait for it.
    superseded: bool,
    /// The expiry is giving the desk and guard back ([`finish_expiry`]):
    /// short, and a Deck waits for it whatever its own wait says.
    giving_back: bool,
}

static PENDING_HANDOVER: std::sync::Mutex<Option<PendingHandover>> = std::sync::Mutex::new(None);
static HANDOVER_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long a re-attaching Deck waits for a hand-over's expiry to lock the
/// session and give the desk back: the lock and its proof, with room.
const HANDOVER_EXPIRY_WAIT: Duration = Duration::from_secs(30);

fn pending_handover() -> std::sync::MutexGuard<'static, Option<PendingHandover>> {
    PENDING_HANDOVER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The hand-over's monotonic clock.
fn handover_now() -> Duration {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed()
}

/// Holds the hand-over of a session unlocked at its lock screen and starts
/// its timer.
fn hold_handover(
    uid: u32,
    desk_privacy: Option<arcen_pier_macos::desk_privacy::DeskPrivacy>,
    desk_plan: Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan>,
    lock_guard: Option<arcen_pier_macos::lock_guard::LockGuard>,
) {
    hold_handover_for(
        uid,
        desk_privacy,
        desk_plan,
        lock_guard,
        arcen_session::console_session::lock_screen_sign_in::HANDOVER_GUARD,
    );
}

/// Holds a hand-over that locks the session after `time_left` unless a Deck
/// of the account takes it, and starts its timer.
fn hold_handover_for(
    uid: u32,
    desk_privacy: Option<arcen_pier_macos::desk_privacy::DeskPrivacy>,
    desk_plan: Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan>,
    lock_guard: Option<arcen_pier_macos::lock_guard::LockGuard>,
    time_left: Duration,
) -> u64 {
    use arcen_session::console_session::lock_screen_sign_in::HandoverHold;
    let generation = HANDOVER_GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
    let private = desk_privacy.is_some();
    let previous = pending_handover().replace(PendingHandover {
        generation,
        hold: HandoverHold::with_time_left(handover_now(), time_left),
        uid,
        desk_privacy,
        desk_plan,
        lock_guard,
        expiring: false,
        superseded: false,
        giving_back: false,
    });
    // Not expected: an attachment that streamed committed any earlier
    // hand-over. The new hold is its successor.
    if let Some(previous) = previous {
        stand_down_for_successor(previous, private);
    }
    tracing::info!(
        target: arcen_telemetry::names::target::SESSION,
        desk_private = private,
        time_left_ms = u64::try_from(time_left.as_millis()).unwrap_or(u64::MAX),
        "holding the hand-over: the session is locked if no Deck of this account attaches in \
         time"
    );
    tokio::spawn(expire_handover(generation));
    generation
}

/// The service handed this agent the hand-over of a sign-in a Deck typed
/// through the streamed login window (#595, shared
/// `console_session::streamed_sign_in`): it is held as a lock-screen
/// hand-over is, its lock guard armed, with what is left of its guard, so a
/// Deck of the account that attaches takes it over and the session is
/// locked if none does. Only an attachment that is already streaming keeps
/// the session without it (every ending of a committed attachment locks).
/// One still being set up does not: it may yet end without streaming and
/// without a lock, so the hand-over is held, and that attachment takes it
/// over when it commits ([`HandoverTakeover::commit`]) or leaves it to lock
/// the session. Returns whether the hand-over is held.
async fn hold_streamed_sign_in(
    policy: &arcen_pier_macos::session::SessionPolicy,
    time_left: Duration,
) -> bool {
    // The hand-over is held either way: without a guard, its own deadline
    // still locks the session while this agent lives.
    hold_streamed_sign_in_with(policy, time_left, || async {
        arm_lock_guard(policy, None).await.ok().flatten()
    })
    .await
}

/// [`hold_streamed_sign_in`], arming the lock guard with `arm`.
async fn hold_streamed_sign_in_with<A, F>(
    policy: &arcen_pier_macos::session::SessionPolicy,
    time_left: Duration,
    arm: A,
) -> bool
where
    A: FnOnce() -> F,
    F: std::future::Future<Output = Option<arcen_pier_macos::lock_guard::LockGuard>>,
{
    let Some(uid) = policy.serving_uid.filter(|_| !policy.login_window) else {
        return false;
    };
    let lock_guard = if streaming_a_deck() {
        None
    } else {
        arm().await
    };
    // Read after the guard is armed, with no await before the hold: an
    // attachment that committed has its own lock on every ending; one that
    // commits after this takes the hold over in its commit.
    if streaming_a_deck() {
        if let Some(guard) = lock_guard {
            guard.stand_down();
        }
        tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            "a streamed sign-in's hand-over is not held: a Deck this agent streams to owns the \
             session, and its end locks it"
        );
        return false;
    }
    hold_handover_for(uid, None, None, lock_guard, time_left);
    true
}

/// Whether an attachment of this agent has committed and is streaming.
fn streaming_a_deck() -> bool {
    STREAMING_SESSIONS.load(std::sync::atomic::Ordering::Acquire) > 0
}

/// A pending hand-over a re-attaching Deck took ([`take_over_handover`]),
/// held until that attachment is set up. Committed
/// ([`Self::commit`]) once its own guard and desk are armed and the stream
/// owns the session, it hands over without lighting the desk. Any other end
/// locks the session first: [`Self::abandon`] on an early return, and the
/// drop (a panic, or a path that forgot) with a blocking lock.
struct HandoverTakeover {
    pending: Option<PendingHandover>,
    lock_now: fn(u32),
}

impl HandoverTakeover {
    const fn none() -> Self {
        Self {
            pending: None,
            lock_now: lock_now_blocking,
        }
    }

    /// Whether a hand-over was taken.
    #[cfg(test)]
    fn holds(&self) -> bool {
        self.pending.is_some()
    }

    /// The new attachment owns the session (`successor_private`: it keeps
    /// the desk private): the hand-over's guard stands down leaving the
    /// record the new guard wrote, and its desk stands down without
    /// lighting the displays when the new one keeps them dark. A hand-over
    /// held after this attachment looked for one (a streamed sign-in's,
    /// #595) is taken over the same way, unless its expiry is already
    /// locking the session. From here the attachment counts as streaming
    /// for as long as the returned guard is held.
    fn commit(mut self, successor_private: bool) -> StreamingSession {
        if let Some(pending) = self.pending.take() {
            stand_down_for_successor(pending, successor_private);
        }
        let late = {
            let mut slot = pending_handover();
            match slot.as_ref() {
                Some(pending) if !pending.expiring && !pending.superseded => slot.take(),
                _ => None,
            }
        };
        if let Some(mut late) = late {
            late.hold.reattached();
            tracing::info!(
                target: arcen_telemetry::names::target::SESSION,
                "the attachment that now streams takes over the hand-over held while it was \
                 set up"
            );
            stand_down_for_successor(late, successor_private);
        }
        StreamingSession::begin()
    }

    /// The new attachment ended before it streamed: the session is locked,
    /// then the hand-over's desk and guard are given back.
    async fn abandon(self) {
        self.abandon_with(|uid, private, plan| async move {
            lock_after_handover(
                uid,
                private,
                plan,
                arcen_session::console_session::Departure::DeckLeft,
            )
            .await;
        })
        .await;
    }

    async fn abandon_with<F, Fut>(mut self, lock: F)
    where
        F: FnOnce(
            u32,
            bool,
            Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan>,
        ) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let Some(pending) = self.pending.take() else {
            return;
        };
        tracing::warn!(
            target: arcen_telemetry::names::target::SESSION,
            "the Deck that came back after the lock-screen hand-over ended before it streamed; \
             locking the session"
        );
        lock(
            pending.uid,
            pending.desk_privacy.is_some(),
            pending.desk_plan,
        )
        .await;
        give_back_handover(pending);
    }
}

impl Drop for HandoverTakeover {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            tracing::error!(
                target: arcen_telemetry::names::target::SESSION,
                "a hand-over was neither committed nor abandoned; locking the session"
            );
            (self.lock_now)(pending.uid);
            give_back_handover(pending);
        }
    }
}

/// Locks the session of `uid` from a drop, blocking: only when the console
/// is still the account's, as every lock here.
fn lock_now_blocking(uid: u32) {
    if arcen_pier_macos::console::console_is_ours(uid)
        && let Err(error) = arcen_pier_macos::screen_lock::lock_and_confirm(
            arcen_pier_macos::screen_lock::LOCK_CONFIRM_TIMEOUT,
        )
    {
        tracing::error!(
            target: arcen_telemetry::names::target::SESSION,
            %error,
            "the session could not be locked after the hand-over ended"
        );
    }
}

/// A Deck of the account attached and proved its password: it takes a
/// pending hand-over, if there is one, until it is set up
/// ([`HandoverTakeover`]). A hand-over whose expiry is locking the session
/// is waited for (at most [`HANDOVER_EXPIRY_WAIT`]) and not taken: the
/// expiry gives its desk back before this attachment arms its own.
async fn take_over_handover() -> HandoverTakeover {
    take_over_handover_within(HANDOVER_EXPIRY_WAIT).await
}

async fn take_over_handover_within(expiry_wait: Duration) -> HandoverTakeover {
    let waited = std::time::Instant::now();
    loop {
        {
            let mut slot = pending_handover();
            match slot.as_ref() {
                None => return HandoverTakeover::none(),
                Some(pending) if pending.superseded => return HandoverTakeover::none(),
                Some(pending) if pending.expiring => {
                    if waited.elapsed() >= expiry_wait && !pending.giving_back {
                        tracing::error!(
                            target: arcen_telemetry::names::target::SESSION,
                            "the lock-screen hand-over's expiry did not finish in time; this \
                             attachment takes its guard and desk, and the expiry keeps only its \
                             lock"
                        );
                        // The guard and desk go with this attachment, as in
                        // any take-over: committed with its own privacy
                        // state once it streams, or locked and given back
                        // if it ends first. The expiry gives nothing back.
                        return HandoverTakeover {
                            pending: slot.as_mut().map(|pending| {
                                pending.superseded = true;
                                PendingHandover {
                                    generation: pending.generation,
                                    hold: pending.hold,
                                    uid: pending.uid,
                                    desk_privacy: pending.desk_privacy.take(),
                                    desk_plan: pending.desk_plan.take(),
                                    lock_guard: pending.lock_guard.take(),
                                    expiring: false,
                                    superseded: false,
                                    giving_back: false,
                                }
                            }),
                            lock_now: lock_now_blocking,
                        };
                    }
                }
                Some(_) => {
                    let mut pending = slot.take();
                    if let Some(pending) = pending.as_mut()
                        && pending.hold.reattached()
                    {
                        tracing::info!(
                            target: arcen_telemetry::names::target::SESSION,
                            "a Deck attached after the lock-screen hand-over; it takes the desk \
                             over once it is set up"
                        );
                    }
                    return HandoverTakeover {
                        pending,
                        lock_now: lock_now_blocking,
                    };
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Hands a pending hand-over's desk and guard to a successor that armed its
/// own.
fn stand_down_for_successor(pending: PendingHandover, successor_private: bool) {
    if let Some(privacy) = pending.desk_privacy {
        if successor_private {
            privacy.stand_down();
        } else {
            let _ = privacy.release_input();
        }
    }
    if let Some(guard) = pending.lock_guard {
        guard.stand_down();
    }
}

/// Gives a hand-over's desk and guard back, once the session is locked.
fn give_back_handover(pending: PendingHandover) {
    if let Some(privacy) = pending.desk_privacy {
        let _ = privacy.release_input();
    }
    if let Some(guard) = pending.lock_guard {
        guard.release();
    }
}

/// What an expiring hand-over locks.
type ExpiryLock = (
    u32,
    bool,
    Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan>,
);

/// Polls hand-over `generation` at `now`: `Err` with the time left while it
/// waits, `Ok(Some)` when it ran out (it is marked expiring and stays in
/// the slot), `Ok(None)` once it is over (a Deck took it, or a later
/// hand-over replaced it).
fn poll_handover_at(generation: u64, now: Duration) -> Result<Option<ExpiryLock>, Duration> {
    use arcen_session::console_session::lock_screen_sign_in::HandoverVerdict;
    let mut slot = pending_handover();
    let Some(pending) = slot
        .as_mut()
        .filter(|pending| pending.generation == generation)
    else {
        return Ok(None);
    };
    match pending.hold.poll(now) {
        HandoverVerdict::Lock => {
            pending.expiring = true;
            Ok(Some((
                pending.uid,
                pending.desk_privacy.is_some(),
                pending.desk_plan,
            )))
        }
        HandoverVerdict::Wait(left) => Err(left),
        HandoverVerdict::Done => Ok(None),
    }
}

fn poll_handover(generation: u64) -> Result<Option<ExpiryLock>, Duration> {
    poll_handover_at(generation, handover_now())
}

/// The expiry of hand-over `generation` locked the session: its desk and
/// guard, unless a Deck that stopped waiting took them (`superseded`), are
/// given back. The entry stays in the slot, still expiring, until that is
/// done, so a Deck that attaches meanwhile keeps waiting and never arms
/// into the give-back (which relights the desk and removes the record).
fn finish_expiry(generation: u64) {
    finish_expiry_with(generation, give_back_handover);
}

fn finish_expiry_with(generation: u64, give_back: fn(PendingHandover)) {
    let held = {
        let mut slot = pending_handover();
        slot.as_mut()
            .filter(|pending| pending.generation == generation && pending.expiring)
            .map(|pending| {
                pending.giving_back = true;
                PendingHandover {
                    generation,
                    hold: pending.hold,
                    uid: pending.uid,
                    desk_privacy: pending.desk_privacy.take(),
                    desk_plan: pending.desk_plan,
                    lock_guard: pending.lock_guard.take(),
                    expiring: true,
                    superseded: pending.superseded,
                    giving_back: true,
                }
            })
    };
    let Some(held) = held else {
        return;
    };
    give_back(held);
    let mut slot = pending_handover();
    if slot
        .as_ref()
        .is_some_and(|pending| pending.generation == generation && pending.expiring)
    {
        *slot = None;
    }
}

/// Locks `uid`'s session for `departure` after a hand-over, with the usual
/// wait for the lock screen.
async fn lock_after_handover(
    uid: u32,
    private: bool,
    plan: Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan>,
    departure: arcen_session::console_session::Departure,
) {
    let locked = lock_on_departure(Some(uid), departure, false).await;
    if arcen_session::console_session::lock_wait::waits_for_lock(private, locked) {
        let desk = arcen_session::console_session::lock_wait::WaitingDesk::new(private, plan);
        let _ = await_lock_screen(
            locked,
            Some(uid),
            departure,
            desk,
            |held| lock_on_departure(Some(uid), departure, held),
            || false,
            |_| {},
        )
        .await;
    }
}

/// Locks the session of hand-over `generation` once its hold runs out with
/// no Deck back, then gives the desk back. The hold stays in the slot,
/// marked expiring, until then.
async fn expire_handover(generation: u64) {
    let expiry = loop {
        match poll_handover(generation) {
            Ok(expiry) => break expiry,
            Err(left) => tokio::time::sleep(left.min(Duration::from_millis(500))).await,
        }
    };
    let Some((uid, private, plan)) = expiry else {
        return;
    };
    let departure = arcen_session::console_session::Departure::ReconnectWindowEnded;
    tracing::warn!(
        target: arcen_telemetry::names::target::SESSION,
        departure = departure.token(),
        "no Deck attached after the lock-screen hand-over; locking the session"
    );
    lock_after_handover(uid, private, plan, departure).await;
    finish_expiry(generation);
}

/// Resolves once the desk's privacy is lost.
async fn privacy_lost_wait(lost: &std::sync::atomic::AtomicBool) {
    while !lost.load(std::sync::atomic::Ordering::Acquire) {
        tokio::time::sleep(arcen_session::console_session::desk_privacy::DISPLAY_CHECK).await;
    }
}

/// How often a wait for the lock screen looks for an authenticated Deck
/// that asked for the session slot.
const NEW_DECK_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// Waits for the lock screen after a refused lock (or, on a private desk,
/// a console reading that was not this account's), deciding each step with
/// the shared `lock_wait::LockWait`: asked again every `LOCK_RETRY` for at
/// most `UNLOCKED_GRACE`; a console another account holds is left after
/// consecutive readings; a desk that was not private stops waiting when
/// `new_deck` says an authenticated Deck wants the slot. A desk private
/// under `privacy.desk = "required"` is never given back unlocked: past the
/// grace it stays private, `held(true)` marks the slot so a Deck is told
/// why, the refusal is logged as an error once, and the lock is asked for
/// every `HELD_LOCK_RETRY` until the session locks or the console leaves
/// the account (`held(false)` then). Every ending that leaves the desk
/// unlocked is logged as an error. `relock` asks for the lock again
/// ([`lock_on_departure`]), told whether the desk is held (each refusal of
/// a held desk is not an error of its own). `None` for a hand run with no
/// account (`serve`).
async fn await_lock_screen<F>(
    mut locked: LockOutcome,
    serving_uid: Option<u32>,
    departure: arcen_session::console_session::Departure,
    desk: arcen_session::console_session::lock_wait::WaitingDesk,
    mut relock: impl FnMut(bool) -> F,
    new_deck: impl Fn() -> bool,
    held: impl Fn(bool),
) -> Option<arcen_session::console_session::lock_wait::LockWaitEnd>
where
    F: std::future::Future<Output = LockOutcome>,
{
    use arcen_session::console_session::lock_wait::{LockWait, LockWaitEnd, LockWaitVerdict};
    serving_uid?;
    let started = tokio::time::Instant::now();
    let mut wait = LockWait::for_desk(desk);
    let end = 'wait: loop {
        let pause = match wait.next(locked, started.elapsed()) {
            LockWaitVerdict::Done(end) => break end,
            LockWaitVerdict::RetryAfter(pause) => pause,
            LockWaitVerdict::HoldPrivate { retry_after, first } => {
                if first {
                    held(true);
                    tracing::error!(
                        target: arcen_telemetry::names::target::SESSION,
                        departure = departure.token(),
                        unlocked_secs = started.elapsed().as_secs(),
                        "the session would not lock after its Deck left; privacy.desk is \
                         \"required\", so this Mac's desk stays dark with its input blocked and \
                         no Deck is admitted until it locks. The lock is asked for again every \
                         {} s. Check that its lock screen is not turned off by policy",
                        arcen_session::console_session::lock_wait::HELD_LOCK_RETRY.as_secs()
                    );
                }
                retry_after
            }
        };
        let until = tokio::time::Instant::now() + pause;
        loop {
            if new_deck()
                && let Some(end) = wait.on_new_deck()
            {
                break 'wait end;
            }
            let now = tokio::time::Instant::now();
            if now >= until {
                break;
            }
            tokio::time::sleep(NEW_DECK_POLL.min(until - now)).await;
        }
        locked = relock(wait.held()).await;
    };
    if wait.held() {
        held(false);
        tracing::warn!(
            target: arcen_telemetry::names::target::SESSION,
            departure = departure.token(),
            end = ?end,
            held_secs = started.elapsed().as_secs(),
            "the desk held private for a session that would not lock is given back: the \
             session locked, or the console left its account"
        );
    }
    match end {
        LockWaitEnd::GraceExpired => tracing::error!(
            target: arcen_telemetry::names::target::SESSION,
            departure = departure.token(),
            "the session would not lock after its Deck left: this Mac's desk is unlocked and \
             signed in. Lock it at the desk (Control-Command-Q) and check that its lock \
             screen is not turned off by policy"
        ),
        LockWaitEnd::YieldedToNewDeck => tracing::error!(
            target: arcen_telemetry::names::target::SESSION,
            departure = departure.token(),
            "the session had not locked when a new Deck signed in; the wait ends so that Deck \
             is served, and this Mac's desk is unlocked and signed in. Lock it at the desk \
             (Control-Command-Q) and check that its lock screen is not turned off by policy"
        ),
        LockWaitEnd::Locked | LockWaitEnd::ConsoleLeft => {}
    }
    Some(end)
}

/// What ending a Deck's attachment does to this Mac, one step at a time.
/// The order is [`end_attachment`]'s; the steps are [`MacAttachmentEnd`]'s,
/// and a test's.
trait AttachmentEnd {
    /// Sends the Deck a close reason.
    async fn tell_deck(&mut self, reason: &str);
    /// Locks the session for `departure` and proves it.
    async fn lock(&mut self, departure: arcen_session::console_session::Departure) -> LockOutcome;
    /// Keeps asking a session that refused to lock.
    async fn await_lock_screen(
        &mut self,
        locked: LockOutcome,
        departure: arcen_session::console_session::Departure,
    );
    /// Gives the desk its displays back and drops the session's own.
    async fn restore_outputs(&mut self);
    /// Releases the session's sound.
    fn restore_audio(&mut self);
    /// Gives the desk its input back.
    async fn release_input(&mut self);
    /// The agent handed the session back itself: the lock guard stands down.
    fn release_guard(&mut self);
}

/// Ends a Deck's attachment the one way every ending takes (ADR 0025:
/// disconnect locks, never ends), in the shared order
/// (`stream_end::leave_steps`): the Deck told why when it does not know,
/// the hand-back with the lock first, the guard released last. `end` is
/// `None` when the desk watch ended the stream (it told the Deck already).
async fn end_attachment(
    host: &mut impl AttachmentEnd,
    end: Option<arcen_session::console_session::stream_end::StreamEnd>,
) -> LockOutcome {
    use arcen_session::console_session::DetachStep;
    use arcen_session::console_session::stream_end::{LeaveStep, leave_departure, leave_steps};
    let departure = leave_departure(end);
    let mut locked = LockOutcome::NotOurs;
    for step in leave_steps(end, &arcen_session::console_session::DETACH_STEPS) {
        match step {
            LeaveStep::TellDeck(reason) => host.tell_deck(reason).await,
            LeaveStep::Detach(DetachStep::LockSession) => locked = host.lock(departure).await,
            LeaveStep::Detach(DetachStep::AwaitLockScreen) => {
                host.await_lock_screen(locked, departure).await;
            }
            LeaveStep::Detach(DetachStep::RestoreOutputs) => host.restore_outputs().await,
            LeaveStep::Detach(DetachStep::RestoreAudio) => host.restore_audio(),
            LeaveStep::Detach(DetachStep::ReleaseInput) => host.release_input().await,
            LeaveStep::ReleaseGuard => host.release_guard(),
        }
    }
    locked
}

use arcen_session::console_session::stream_end::StreamEnd;

/// How long a hand-back step on its own thread ([`off_executor`]) may run
/// before the agent is replaced: joining the privacy watch or the desk's
/// input filter takes milliseconds, and the display tear-down that waits on
/// the window server settles in seconds.
const HAND_BACK_STEP_WAIT: Duration = Duration::from_secs(30);

#[cfg(not(test))]
use arcen_pier_macos::warmup::replace_for_stuck_hand_back;
#[cfg(test)]
use tests::replace_for_stuck_hand_back;

/// Runs a hand-back step that joins native threads or waits on the window
/// server on its own thread, and waits for it without holding the executor
/// the sign-in slots share (`agent_loop`'s `LocalSet`). It is never abandoned
/// while it runs: the hand-back's order holds, and what the step owns (the
/// desk's input filter) and the session's admission are never given up
/// before it. A step still running after [`HAND_BACK_STEP_WAIT`] replaces
/// the agent (R3-02), with its lock guard still armed: the guard locks the
/// session and gives the desk back once the agent is gone (ADR 0025). A
/// process nothing restarts (`serve`, which arms no guard) keeps waiting.
/// A step whose thread cannot start runs on the executor instead: what it
/// owes is never dropped. `None` only when the step panicked.
async fn off_executor<T, F>(name: &str, job: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    // Shared, so a thread that cannot start does not take the job with it.
    let job = std::sync::Arc::new(std::sync::Mutex::new(Some(job)));
    let threaded = std::sync::Arc::clone(&job);
    let worker = match spawn_step(name, move || take_step(&threaded).map(|job| job())) {
        Ok(worker) => worker,
        Err(error) => {
            tracing::error!(
                target: arcen_telemetry::names::target::SESSION,
                %error,
                step = name,
                "a hand-back step could not start its own thread; it ran on the agent's executor"
            );
            let job = take_step(&job)?;
            return std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).ok();
        }
    };
    let started = tokio::time::Instant::now();
    let mut overdue_reported = false;
    while !worker.is_finished() {
        let waited = started.elapsed();
        if waited >= HAND_BACK_STEP_WAIT && !overdue_reported {
            overdue_reported = true;
            // Replaces the agent and does not return, unless nothing would
            // restart it.
            if !replace_for_stuck_hand_back(name, waited) {
                tracing::error!(
                    target: arcen_telemetry::names::target::SESSION,
                    step = name,
                    waited_s = waited.as_secs(),
                    "a hand-back step is stuck and nothing replaces this process; still waiting for it"
                );
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    worker.join().ok().flatten()
}

fn take_step<F>(job: &std::sync::Mutex<Option<F>>) -> Option<F> {
    job.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

#[cfg(not(test))]
fn spawn_step<T: Send + 'static>(
    name: &str,
    job: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<T>> {
    std::thread::Builder::new().name(name.to_owned()).spawn(job)
}
#[cfg(test)]
use tests::spawn_step;

/// Removes the session's displays on their own thread ([`off_executor`]),
/// and gives back the session's admission only once they are gone, so no
/// next Deck's displays are arranged before this one's are given back
/// (F-02). A removal that never ends replaces the agent with its lock guard
/// armed.
async fn tear_down_displays<A: Send + 'static>(
    tear_down: impl FnOnce() + Send + 'static,
    admission: Option<A>,
) -> Option<A> {
    off_executor("display-tear-down", move || {
        tear_down();
        admission
    })
    .await
    .flatten()
}

/// This Mac's hand-back of one attachment.
struct MacAttachmentEnd<'a> {
    socket: &'a mut arcen_pier_macos::net::PierSocket,
    serving_uid: Option<u32>,
    desk_privacy: &'a mut Option<arcen_pier_macos::desk_privacy::DeskPrivacy>,
    handshake: &'a mut arcen_pier_macos::session::Handshake,
    audio: Option<SessionAudioLease>,
    lock_guard: Option<arcen_pier_macos::lock_guard::LockGuard>,
    /// The session's mirror watch (#842), stopped already; joined on the
    /// teardown worker before the desk and displays are touched.
    mirror_watch: Option<arcen_pier_macos::display_mirror::MirrorWatch>,
    /// The sound could not be given back.
    audio_failed: bool,
    /// The session was unlocked at its lock screen
    /// ([`StreamEnd::SignedIn`]): the desk stays private and the guard
    /// armed for the hand-over ([`hold_handover`]).
    handover: bool,
}

impl AttachmentEnd for MacAttachmentEnd<'_> {
    async fn tell_deck(&mut self, reason: &str) {
        if let Err(error) = arcen_pier_macos::net::refuse_with_reason(self.socket, reason).await {
            eprintln!("the Deck was not told why its session ended: {error}");
        }
    }

    async fn lock(&mut self, departure: arcen_session::console_session::Departure) -> LockOutcome {
        lock_on_departure(self.serving_uid, departure, false).await
    }

    async fn await_lock_screen(
        &mut self,
        locked: LockOutcome,
        departure: arcen_session::console_session::Departure,
    ) {
        if self.handover {
            return;
        }
        await_departure_lock(
            locked,
            departure,
            self.serving_uid,
            self.desk_privacy.is_some(),
            self.handshake.desk_privacy,
            self.handshake.admission.as_ref(),
        )
        .await;
    }

    async fn restore_outputs(&mut self) {
        // Joining the privacy watch and restoring the displays block in the
        // window server: off the executor the sign-in slots share, and
        // awaited, so the hand-back's order holds and the desk's input stays
        // filtered until its own step.
        if !self.handover
            && let Some(mut privacy) = self.desk_privacy.take()
        {
            *self.desk_privacy = off_executor("desk-privacy-restore", move || {
                privacy.restore_outputs();
                privacy
            })
            .await;
        }
        // The mirror watch is joined first (#842), then the desk gets its
        // own mirror sets back (#843), then the displays go: a tuple drops
        // in field order.
        let mirror_watch = self.mirror_watch.take();
        let mut displays = (
            self.handshake.desk_arrangement.take(),
            self.handshake.arranged_display.take(),
            self.handshake.multi_monitor_displays.take(),
        );
        if displays.0.is_none() && displays.1.is_none() && displays.2.is_none() {
            return;
        }
        // Removing a display and proving the desk is back settles for
        // seconds: on its own thread, so the sign-in slots sharing this
        // executor keep running, and awaited so the hand-back's order holds.
        // Joining the watch waits out a display transaction it is in, so it
        // is that thread's too.
        let admission = self.handshake.admission.take();
        // Owed until a give-back returns `Ok`, a step that panics included.
        let owed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            displays
                .0
                .as_ref()
                .is_some_and(arcen_pier_macos::attached_desk::DeskArrangement::owes_desk),
        ));
        let owing = std::sync::Arc::clone(&owed);
        self.handshake.admission = tear_down_displays(
            move || {
                if let Some(watch) = mirror_watch {
                    watch.stop_and_join();
                }
                let given_back = displays
                    .0
                    .as_mut()
                    .map(arcen_pier_macos::attached_desk::DeskArrangement::give_back);
                owing.store(
                    matches!(given_back, Some(Err(_))),
                    std::sync::atomic::Ordering::Release,
                );
                drop(displays);
            },
            admission,
        )
        .await;
        // Not given back: the guard gives it back before the admission goes
        // (A3-07); a hand-over keeps its guard, and the mirror sets with it.
        if owed.load(std::sync::atomic::Ordering::Acquire)
            && !self.handover
            && let Some(guard) = self.lock_guard.take()
        {
            off_executor("desk-recovery", move || guard.hand_to_recovery()).await;
        }
    }

    fn restore_audio(&mut self) {
        if !release_audio(self.audio.take()) {
            self.audio_failed = true;
        }
    }

    async fn release_input(&mut self) {
        if self.handover {
            return;
        }
        // Stopping the filter joins its run-loop thread: off the executor,
        // as `restore_outputs`.
        if let Some(privacy) = self.desk_privacy.take()
            && let Some(counts) =
                off_executor("desk-privacy-release", move || privacy.release_input()).await
        {
            tracing::info!(
                target: arcen_telemetry::names::target::SESSION,
                displays = counts.displays,
                events_dropped = counts.events_dropped,
                filter_reenabled = counts.filter_reenabled,
                "the desk has its displays and input back"
            );
        }
    }

    fn release_guard(&mut self) {
        if self.handover {
            return;
        }
        if let Some(guard) = self.lock_guard.take() {
            guard.release();
        }
    }
}

/// Keeps asking a session that refused to lock as its Deck left, while the
/// shared wait says to (`lock_wait`): a desk that was made `private` holds
/// the session slot until it locks; one that was not shows the session
/// anyway, so it offers the slot to an authenticated Deck rather than holding
/// it for the grace. Returns how the wait ended, `None` when there was none
/// (the first lock stands) or no account to wait for (`serve`).
async fn await_departure_lock(
    locked: LockOutcome,
    departure: arcen_session::console_session::Departure,
    serving_uid: Option<u32>,
    private: bool,
    plan: Option<arcen_session::console_session::desk_privacy::DeskPrivacyPlan>,
    admission: Option<&arcen_pier_macos::session::AdmissionGuard>,
) -> Option<arcen_session::console_session::lock_wait::LockWaitEnd> {
    use arcen_session::console_session::lock_wait::{WaitingDesk, waits_for_lock};
    if !waits_for_lock(private, locked) {
        return None;
    }
    let desk = WaitingDesk::new(private, plan);
    let offered = !private && admission.is_some_and(|admission| admission.offer_yield(true));
    let end = await_lock_screen(
        locked,
        serving_uid,
        departure,
        desk,
        |held| lock_on_departure(serving_uid, departure, held),
        || {
            offered
                && admission.is_some_and(arcen_pier_macos::session::AdmissionGuard::yield_requested)
        },
        |held| {
            if let Some(admission) = admission {
                admission.set_lock_refused(held);
            }
        },
    )
    .await;
    if offered && let Some(admission) = admission {
        let _ = admission.offer_yield(false);
    }
    end
}

/// What [`lock_on_departure`] did (shared `lock_wait::LockAttempt`):
/// `NotOurs` is the login window, `serve`, or a console another account
/// took over.
type LockOutcome = arcen_session::console_session::lock_wait::LockAttempt;

/// Locks a signed-in user's session as its Deck leaves (ADR 0025 §4,
/// shared [`arcen_session::console_session::Departure`]): the desk finds
/// the lock screen, never an unlocked desktop someone else was using. Not the
/// login window (nobody is signed in) and not `serve`, which is a hand run
/// with no agent of its own. A console another account took over meanwhile
/// is that account's, and is left alone (read fail-closed:
/// `console::console_is_ours`). `left` is why the Deck left
/// (`deck_left`, or `capture_stopped` when sharing was stopped on the host),
/// as the log names it. `held`: the desk is held private for a session that
/// keeps refusing (`await_lock_screen` reported it once), so a refusal is
/// only a debug line.
async fn lock_on_departure(
    serving_uid: Option<u32>,
    left: arcen_session::console_session::Departure,
    held: bool,
) -> LockOutcome {
    use arcen_session::console_session::Departure;
    let Some(uid) = serving_uid else {
        return LockOutcome::NotOurs;
    };
    if left == Departure::SignedInAtLockScreen {
        tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            departure = left.token(),
            "the session is not locked behind the Deck: it was unlocked at its lock screen"
        );
        return LockOutcome::NotOurs;
    }
    let departure = if arcen_pier_macos::console::console_is_ours(uid) {
        left
    } else {
        Departure::SessionChanged
    };
    if !departure.locks_session() {
        tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            departure = departure.token(),
            "the session is not locked: the console is no longer this account's"
        );
        return LockOutcome::NotOurs;
    }
    let locked = arcen_pier_macos::blocking::run_exclusive(
        "arcen-macos-session-lock",
        &SESSION_LOCK_SLOT,
        |failure| format!("{failure:?}"),
        || {
            arcen_pier_macos::screen_lock::lock_and_confirm(
                arcen_pier_macos::screen_lock::LOCK_CONFIRM_TIMEOUT,
            )
            .map_err(|error| error.to_string())
        },
    )
    .await
    .and_then(|locked| locked);
    match locked {
        Ok(()) => {
            tracing::info!(
                target: arcen_telemetry::names::target::SESSION,
                departure = departure.token(),
                "locked the session as its Deck left"
            );
            LockOutcome::Locked
        }
        Err(error) if held => {
            tracing::debug!(
                target: arcen_telemetry::names::target::SESSION,
                departure = departure.token(),
                %error,
                "the held session refused the lock again"
            );
            LockOutcome::NotLocked
        }
        Err(error) => {
            tracing::error!(
                target: arcen_telemetry::names::target::SESSION,
                departure = departure.token(),
                %error,
                "the session could not be locked as its Deck left"
            );
            LockOutcome::NotLocked
        }
    }
}

static SESSION_LOCK_SLOT: arcen_pier_macos::blocking::BlockingSlot =
    arcen_pier_macos::blocking::BlockingSlot::new();

/// What one served connection did.
enum SessionOutcome {
    /// Ran without a failure worth reporting.
    Served,
    /// Something failed; the process exit code should say so.
    Failed,
    /// The connection was refused before streaming and the loop should retry.
    Refused,
    /// The Deck left before its hello: nothing failed here, and nothing
    /// was served.
    Left,
}

/// Asks for capture, input and audio consent, and says which are missing.
///
/// Requested from inside the agent because TCC attributes a request to the
/// process that makes it: asking from a terminal or an installer script
/// registers that terminal's responsible process, not this bundle, and leaves
/// the operator an empty Privacy list with nothing to switch on.
///
/// None of the answers is acted on. A refusal is a legitimate state — the host
/// still authenticates, serves input and clipboard, and reports what it cannot
/// do through its capability claims — so this names the missing toggle and
/// carries on.
fn announce_permissions() {
    let consent = arcen_pier_macos::permissions::request();
    if !consent.screen_recording {
        eprintln!(
            "Screen Recording is not granted. Approve \"Arcen Agent Helper\" under \
         System Settings > Privacy & Security > Screen & System Audio Recording; \
         until then this host serves a session with no picture."
        );
    }
    if !consent.accessibility {
        eprintln!(
            "Accessibility is not granted. Approve \"Arcen Agent Helper\" under \
         System Settings > Privacy & Security > Accessibility; until then \
         keyboard injection will not reach applications."
        );
    }
    advertise_host_audio();
}

/// Advertises host audio on every agent and serve path.
///
/// Called before any permission prompt so the hello does not depend on which
/// prompt path ran: when asking for permissions in turn replaced
/// `announce_permissions` for signed-in sessions, nothing set this any more,
/// every hello said `audio: false`, and the Deck never asked for sound.
fn advertise_host_audio() {
    // Audio is advertised, not proved, and deliberately not derived from the
    // screen-recording grant. Those are two different TCC services:
    // `kTCCServiceScreenCapture` backs "Screen & System Audio Recording" and
    // gates ScreenCaptureKit, while `kTCCServiceAudioCaptureOnly` backs the
    // separate "System Audio Recording" list and gates Core Audio process
    // taps. A host can hold the first and none of the second, which is
    // precisely the machine this was measured on: video streamed and every
    // tap delivered silence.
    //
    // An earlier version of this read the screen grant and called it the
    // answer, on the reasoning that Apple's pane names both. The pane names
    // both because ScreenCaptureKit can carry audio alongside video; a tap
    // taken on its own is a different permission with its own list, and no
    // public call reports its state. So the question is asked the only way
    // macOS allows — by attempting the tap inside a session that negotiated
    // audio, under a budget, and degrading to `CaptureUnavailable` when it
    // does not arrive.
    //
    // This used to be hardcoded false, which deadlocked: audio was advertised
    // only once capture had succeeded, and capture only ran once audio was
    // advertised, so it could never turn on. The Linux Pier advertises from
    // configuration and lets a session that cannot capture resolve to
    // disabled, which is the shape this now follows. Capture is attempted only
    // by a session that negotiated audio, so nothing is opened on a path that
    // did not ask for sound.
    // Advertised whenever this host has an output to tap at all. The session
    // resolves the truth: `register-audio-consent` is what puts the bundle in
    // the "System Audio Recording" list, and a session that cannot capture
    // tells the Deck `CaptureUnavailable` rather than leaving it waiting.
    arcen_pier_macos::session::set_audio_available(true);
}

/// Accepts Decks and serves them until told to stop.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn serve_loop(
    config: quinn::ServerConfig,
    tls: std::sync::Arc<arcen_pier_macos::tls_material::TlsLifecycle>,
    host: String,
    port: u16,
    once: bool,
    stream_frames: Option<u64>,
    local_playback: arcen_session::pier_config::LocalPlayback,
    first_login_timeout: std::time::Duration,
    session_policy: arcen_pier_macos::session::SessionPolicy,
    telemetry: arcen_pier_macos::observability::HostTelemetry,
    timezone_redirection: bool,
) -> ExitCode {
    let address = match resolve_bind_addr(&host, port).await {
        Ok(address) => address,
        Err(error) => {
            eprintln!("serve: {error}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match arcen_pier_macos::net::Listener::bind(address, config) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("serve: {error}");
            return ExitCode::FAILURE;
        }
    };
    // Ask for capture and input consent from inside the agent itself.
    //
    // TCC attributes a request to the process that makes it, and lists a
    // subject in Privacy & Security only once it has asked. Requesting from a
    // terminal — over SSH, or from an installer script — registers whatever
    // that terminal's responsible process is, not this bundle, which is why an
    // installed helper could hold the port and still be absent from the
    // Privacy list with no way for an operator to approve it.
    //
    // The answer is not acted on. A refusal is a legitimate state: the host
    // still authenticates, still serves input and clipboard, and reports the
    // missing grant through its capability claims rather than refusing to run.
    announce_permissions();

    // A host that never starts and a host that started and accepted nothing
    // look the same in a log with no start record.
    if let Some(fields) = arcen_telemetry::lifecycle_fields::service_start(
        "arcen-pier-macos",
        arcen_pier_macos::VERSION,
        std::process::id(),
    ) {
        telemetry.emit(
            arcen_telemetry::LifecycleEventKind::ServiceStart,
            &arcen_pier_macos::observability::SessionScope::service(
                arcen_telemetry::CorrelationId::from_uuid_v4_bytes(
                    arcen_pier_macos::observability::random_correlation_bytes(),
                ),
            ),
            fields,
            arcen_telemetry::names::target::HEALTH,
            "service start",
        );
    }
    watch_tls(tls, &telemetry);
    println!(
        "{}",
        arcen_pier_macos::startup_build_line(&arcen_pier_macos::build_identity())
    );
    match listener.local_addr() {
        Ok(bound) => println!("listening on {bound}/udp"),
        Err(error) => {
            eprintln!("serve: {error}");
            return ExitCode::FAILURE;
        }
    }

    let admission_runtime = arcen_session::session_admission::SessionAdmissionRuntime::new();

    // Host-authoritative, and muted unless the operator said otherwise.
    let mut stream_failed = false;
    loop {
        let mut session = match listener
            .accept_with_session_admission(&admission_runtime)
            .await
        {
            Ok(arcen_pier_macos::net::SessionAdmissionAccept::Admitted(session)) => session,
            Ok(arcen_pier_macos::net::SessionAdmissionAccept::Refused { peer, reason }) => {
                eprintln!("refused {peer}: {reason}");
                stream_failed = true;
                if once {
                    listener.close();
                    return ExitCode::FAILURE;
                }
                continue;
            }
            Err(error) => {
                eprintln!("serve: {error}");
                return ExitCode::FAILURE;
            }
        };
        let peer = session.peer();
        let outcome = {
            // Polled to its end, never dropped mid-await: the select below
            // only borrows it (see the agent's call site).
            let active = serve_one(
                session.socket_mut(),
                peer,
                stream_frames,
                local_playback,
                first_login_timeout,
                &session_policy,
                &telemetry,
                timezone_redirection,
                None,
                None,
            );
            tokio::pin!(active);
            let mut accepting = true;
            loop {
                tokio::select! {
                    outcome = &mut active => break outcome,
                    accepted = listener.accept_with_session_admission(&admission_runtime), if accepting => {
                        match accepted {
                            Ok(arcen_pier_macos::net::SessionAdmissionAccept::Admitted(_)) => {
                                eprintln!("serve: admitted a second session while one was active");
                                stream_failed = true;
                            }
                            Ok(arcen_pier_macos::net::SessionAdmissionAccept::Refused { peer, reason }) => {
                                eprintln!("refused {peer}: {reason}");
                            }
                            Err(error) => {
                                eprintln!("serve: {error}");
                                accepting = false;
                            }
                        }
                    }
                }
            }
        };
        drop(session);
        match outcome {
            SessionOutcome::Served => {}
            SessionOutcome::Failed => stream_failed = true,
            SessionOutcome::Refused | SessionOutcome::Left => {
                stream_failed = true;
                if once {
                    listener.close();
                    return ExitCode::FAILURE;
                }
                continue;
            }
        }
        if once {
            listener.close();
            // A bounded run that produced no usable session is not a
            // successful smoke test, and automation reading only the exit
            // code would otherwise record it as one.
            return if stream_failed {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }
    }
}

/// `arcen-pier-macos paired-peers [--directory DIR] list | revoke <id> |
/// revoke-all`, on the installed certificate's identity, without starting
/// the service.
fn run_paired_peers(arguments: &[String]) -> Result<String, String> {
    let (directory, rest) = match arguments {
        [flag, value, rest @ ..] if flag == "--directory" => {
            (std::path::PathBuf::from(value), rest)
        }
        rest => (
            std::path::PathBuf::from(arcen_pier_macos::service::TLS_DIRECTORY),
            rest,
        ),
    };
    let paths = arcen_pier_macos::host_cert::MaterialPaths::in_directory(&directory);
    let identity = arcen_pier_macos::tls_material::load(&paths.certificate, &paths.key)
        .and_then(|material| material.host_identity())
        .map_err(|error| format!("the Pier's certificate cannot be read: {error}"))?;
    arcen_session::paired_status::run_admin(
        &arcen_session::paired_status::PairedPeerBook::in_directory(&directory, identity.as_str()),
        rest,
        arcen_session::paired_status::epoch_secs(),
    )
}

/// Runs `new-host-cert`, matching the Linux host's flag vocabulary so the same
/// runbook works on either platform.
fn run_host_cert(arguments: &[String]) -> ExitCode {
    use arcen_transport::cert_provisioning::ProvisioningRequest;

    let mut directory = std::path::PathBuf::from(arcen_pier_macos::host_cert::DEFAULT_DIRECTORY);
    let mut request = ProvisioningRequest::Ensure;
    // Defaults to this Mac's own name when the operator names nothing, which
    // keeps the common case a single command.
    let mut subjects: Vec<String> = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--directory" => {
                index += 1;
                let Some(path) = arguments.get(index) else {
                    eprintln!("--directory requires a path");
                    return ExitCode::FAILURE;
                };
                directory = std::path::PathBuf::from(path);
            }
            // Both kinds are accepted and both are needed in practice: a Mac
            // reached by address needs an IP entry, and one reached by name
            // needs a DNS entry. `rcgen` classifies each string itself.
            flag @ ("--dns" | "--ip") => {
                let flag = flag.to_owned();
                index += 1;
                let Some(name) = arguments.get(index) else {
                    eprintln!("{flag} requires a value");
                    return ExitCode::FAILURE;
                };
                if name.is_empty() {
                    eprintln!("{flag} requires a non-empty value");
                    return ExitCode::FAILURE;
                }
                subjects.push(name.clone());
            }
            "--renew" => request = ProvisioningRequest::Renew,
            "--new-key" => request = ProvisioningRequest::Rekey,
            "--adopt-legacy" => request = ProvisioningRequest::AdoptLegacy,
            other => {
                eprintln!("unknown new-host-cert argument: {other}");
                return ExitCode::FAILURE;
            }
        }
        index += 1;
    }

    if subjects.is_empty() {
        subjects.push(hostname());
    }

    let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_secs(),
        Err(error) => {
            eprintln!("system clock is before the Unix epoch: {error}");
            return ExitCode::FAILURE;
        }
    };

    match arcen_pier_macos::host_cert::provision(&directory, request, &subjects, now) {
        Ok(outcome) => {
            println!("{:?} in {}", outcome.action, directory.display());
            println!("certificate sha256: {}", outcome.certificate_sha256);
            if outcome.invalidated_pins {
                // Operators need to hear this before a Deck refuses to connect,
                // not after.
                println!(
                    "This replaced the host key. Every Deck that pinned the previous \
                     certificate must re-pin before it will connect again."
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("new-host-cert: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Returns this host's name, falling back to a stable placeholder.
fn hostname() -> String {
    std::process::Command::new("/bin/hostname")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "arcen-pier".to_owned())
}

/// Converts a pixel count to the floating-point desktop rectangle input uses.
///
/// Display dimensions are far below the range where `f64` loses integer
/// precision, so this is exact for every real display.
#[allow(clippy::cast_precision_loss)]
fn pixels_to_f64(pixels: usize) -> f64 {
    pixels as f64
}

fn run_support_bundle(
    arguments: &[String],
    config: &arcen_pier_macos::PierFileConfig,
    startup: &arcen_pier_macos::StartupConfig,
) -> ExitCode {
    let options = match arcen_pier_macos::support_bundle::parse_options(arguments) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    match arcen_pier_macos::support_bundle::run(&options, config, startup) {
        Ok(path) => {
            println!("Support bundle written to {}", path.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("support bundle failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn probe_virtual_keyboard() -> ExitCode {
    use arcen_input::{KeyboardEvent, ModifierMask};
    arcen_pier_macos::input::set_input_backend(
        arcen_pier_macos::input::InputBackend::VirtualKeyboard(
            arcen_pier_macos::service::PIER_PROGRAM,
        ),
    );
    let bounds = arcen_pier_macos::input::DesktopBounds::new(0.0, 0.0, 1920.0, 1080.0);
    let mut controller = match arcen_pier_macos::input::InputController::new(bounds) {
        Ok(controller) => controller,
        Err(error) => {
            println!("virtual_keyboard=unavailable {error}");
            return ExitCode::FAILURE;
        }
    };
    if !controller.uses_virtual_keyboard() {
        println!("virtual_keyboard=refused (fell back to CGEvent)");
        return ExitCode::FAILURE;
    }
    let key = |controller: &mut arcen_pier_macos::input::InputController,
               key_id: u32,
               modifiers: u32,
               pressed: bool| {
        let _ = controller.key_event(&KeyboardEvent {
            key_id,
            pressed,
            modifiers: ModifierMask(modifiers),
            caps_lock_on: None,
            num_lock_on: None,
            scroll_lock_on: None,
            metadata: arcen_input::LowLatencyMetadata::default(),
        });
        std::thread::sleep(std::time::Duration::from_millis(15));
    };
    for character in "ARCEN HID OK".chars() {
        let code = u32::from(character);
        key(&mut controller, code, 0, true);
        key(&mut controller, code, 0, false);
    }
    let meta = arcen_pier_macos::input::keymap::MOD_META;
    key(&mut controller, 0x0100_0022, meta, true);
    key(&mut controller, 0x53, meta, true);
    key(&mut controller, 0x53, meta, false);
    key(&mut controller, 0x0100_0022, 0, false);
    let _ = controller.release_all();
    println!("virtual_keyboard=typed");
    ExitCode::SUCCESS
}

fn probe_desk_privacy(args: &[String]) -> ExitCode {
    let seconds = |flag: &str| -> Result<Option<std::time::Duration>, String> {
        match args.iter().position(|arg| arg == flag) {
            None => Ok(None),
            Some(index) => args
                .get(index + 1)
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| (1..=30).contains(value))
                .map(|value| Some(std::time::Duration::from_secs(value)))
                .ok_or_else(|| format!("{flag} takes 1 to 30 seconds")),
        }
    };
    let (listen, blank) = match (seconds("--listen"), seconds("--blank")) {
        (Ok(listen), Ok(blank)) => (listen.unwrap_or(std::time::Duration::from_secs(3)), blank),
        (Err(error), _) | (_, Err(error)) => {
            eprintln!("probe-desk-privacy: {error}");
            return ExitCode::FAILURE;
        }
    };
    let capture = args.iter().any(|arg| arg == "--capture");
    let report = arcen_pier_macos::desk_privacy::probe(listen, blank, capture);
    match serde_json::to_string_pretty(&report) {
        Ok(json) => println!("{json}"),
        Err(error) => eprintln!("probe-desk-privacy: {error}"),
    }
    let blank_ok = report.darkened_and_restored.unwrap_or(true);
    if report.filter_available && report.own_post_recognised && blank_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// `diagnose displays [--json]`: every online display as CoreGraphics reads
/// it (shared display truth). Read-only; run it in the signed-in user's
/// session, where the window server answers.
fn diagnose(args: &[String]) -> ExitCode {
    use arcen_outputs::display_truth::{DIAGNOSE_USAGE, DiagnoseRequest, parse_diagnose};
    let printed = parse_diagnose(args).and_then(|request| match request {
        DiagnoseRequest::Help => Ok(format!("Usage: {DIAGNOSE_USAGE}\n")),
        DiagnoseRequest::Displays { json } => arcen_pier_macos::display_truth::read()
            .map(|truth| truth.render(json))
            .map_err(|error| format!("diagnose displays: {error}")),
    });
    printed.map_or_else(
        |error| {
            eprintln!("{error}\nUsage: {DIAGNOSE_USAGE}");
            ExitCode::FAILURE
        },
        |text| {
            print!("{text}");
            ExitCode::SUCCESS
        },
    )
}

/// Whether `--help` asks for the general usage. A command with its own help
/// (`probe-microphone`) answers it itself, with its options.
fn wants_general_help(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--help" || arg == "-h")
        && !args.iter().any(|arg| arg == "probe-microphone")
}

fn parse_args(args: &[String]) -> Result<(&str, PathBuf, Vec<String>), String> {
    let mut command = "run";
    let mut config = PathBuf::from(arcen_pier_macos::DEFAULT_CONFIG_PATH);
    let mut support_args = Vec::new();
    let mut index = 0;
    while index < args.len() {
        if matches!(
            command,
            "support-bundle"
                | "activate"
                | "probe-media"
                | "new-host-cert"
                | "serve"
                | "daemon"
                | "agent"
                | "launchd-plist"
                | "virtual-display-child"
                | "probe-audio"
                | "register-audio-consent"
                | "hid-injector"
        ) || command == "probe-desk-privacy"
            || command == "paired-peers"
            || command == "probe-microphone"
            || command == "diagnose"
            || command == "probe-cursor"
            || command == "lock-guard"
            || (cfg!(feature = "lab-pen-probe") && command == "probe-pen")
            || (cfg!(feature = "lab-bridged-hid-probe") && command == "probe-bridged-hid")
        {
            support_args.extend_from_slice(&args[index..]);
            break;
        }
        match args[index].as_str() {
            "validate-config" => command = "validate-config",
            "inventory" => command = "inventory",
            "diagnose" => command = "diagnose",
            "permissions" => command = "permissions",
            "diagnostics" => command = "diagnostics",
            "probe-media" => command = "probe-media",
            "probe-input" => command = "probe-input",
            "probe-audio" => command = "probe-audio",
            "probe-microphone" => command = "probe-microphone",
            "register-audio-consent" => command = "register-audio-consent",
            "core-audio-ready" => command = "core-audio-ready",
            "request-permissions" => command = "request-permissions",
            "probe-cursor" => command = "probe-cursor",
            "probe-desk-privacy" => command = "probe-desk-privacy",
            "probe-modes" => command = "probe-modes",
            "probe-scroll" => command = "probe-scroll",
            "probe-virtual-display" => command = "probe-virtual-display",
            "probe-virtual-hid" => command = "probe-virtual-hid",
            #[cfg(feature = "lab-pen-probe")]
            "probe-pen" => command = "probe-pen",
            "probe-pen-hid" => command = "probe-pen-hid",
            "probe-virtual-keyboard" => command = "probe-virtual-keyboard",
            "probe-clipboard" => command = "probe-clipboard",
            "probe-keyboard" => command = "probe-keyboard",
            "new-host-cert" => command = "new-host-cert",
            "paired-peers" => command = "paired-peers",
            "serve" => command = "serve",
            "daemon" => command = "daemon",
            "agent" => command = "agent",
            "launchd-plist" => command = "launchd-plist",
            "hid-injector" => command = "hid-injector",
            "lock-guard" => command = "lock-guard",
            #[cfg(feature = "lab-bridged-hid-probe")]
            "probe-bridged-hid" => command = "probe-bridged-hid",
            "virtual-display-child" => command = "virtual-display-child",
            "keymap-watch" => command = "keymap-watch",
            "probe-keymap" => command = "probe-keymap",
            "install-service" => command = "install-service",
            "activate" => command = "activate",
            "uninstall-service" => command = "uninstall-service",
            "support-bundle" => command = "support-bundle",
            "--config" => {
                let path = args
                    .get(index + 1)
                    .ok_or_else(|| "--config requires a path".to_owned())?;
                config = PathBuf::from(path);
                index += 1;
            }
            "--help" | "-h" | "--version" | "-V" => {}
            argument => return Err(format!("unknown argument: {argument}")),
        }
        index += 1;
    }
    Ok((command, config, support_args))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{
        AudioStartupKind, audio_startup_kind, mute_policy_allows_session, parse_args,
        resolve_bind_addr_for_test, send_audio_result_with_timeout,
        send_microphone_result_with_timeout,
    };
    use std::time::{Duration, Instant};
    use tokio_tungstenite::tungstenite::Message;

    /// Two armings of one agent overlap (a streamed sign-in's hold beside a
    /// reconnecting Deck): the second waits for the slot instead of being
    /// refused, and only a slot still busy past the wait fails (#712 R5-10).
    #[tokio::test]
    async fn an_arming_waits_for_another_instead_of_failing() {
        static SLOT: arcen_pier_macos::blocking::BlockingSlot =
            arcen_pier_macos::blocking::BlockingSlot::new();
        let slow = || {
            std::thread::sleep(Duration::from_millis(300));
            1
        };
        let first = tokio::spawn(super::run_when_free(
            "test-first",
            &SLOT,
            Duration::ZERO,
            slow,
        ));
        while !SLOT.is_running() {
            tokio::task::yield_now().await;
        }
        let second = super::run_when_free("test-second", &SLOT, Duration::from_secs(5), || 2).await;
        assert_eq!(second, Ok(2));
        assert_eq!(first.await.expect("first"), Ok(1));

        let holder = tokio::spawn(super::run_when_free(
            "test-holder",
            &SLOT,
            Duration::ZERO,
            slow,
        ));
        while !SLOT.is_running() {
            tokio::task::yield_now().await;
        }
        let impatient =
            super::run_when_free("test-impatient", &SLOT, Duration::from_millis(50), || 3).await;
        assert!(impatient.is_err());
        assert_eq!(holder.await.expect("holder"), Ok(1));
    }

    /// A service that cannot tell its Agent Helper refuses to start unless a
    /// developer asked to run it unpinned; a known helper is always pinned
    /// (#712 R5-06).
    #[test]
    fn a_service_that_cannot_pin_its_agents_starts_only_when_asked() {
        let helper = std::path::PathBuf::from(arcen_pier_macos::service::AGENT_PROGRAM);
        assert_eq!(
            super::agent_pin(Some(helper.clone()), false),
            Ok(Some(helper.clone()))
        );
        assert_eq!(
            super::agent_pin(Some(helper.clone()), true),
            Ok(Some(helper))
        );
        assert_eq!(super::agent_pin(None, true), Ok(None));
        assert_eq!(super::agent_pin(None, false), Err(super::UnpinnedAgents));
    }

    /// A service whose own signing check failed refuses to start, pinned or
    /// not; it is never read as a development build that pins agents by
    /// path only (night review N-01).
    #[test]
    fn a_service_whose_signing_check_failed_does_not_start() {
        use super::{UnverifiedService, agents_must_be_release_signed};
        use arcen_pier_macos::hid_grant::SelfSignature;
        assert_eq!(
            agents_must_be_release_signed(true, SelfSignature::Release),
            Ok(true)
        );
        assert_eq!(
            agents_must_be_release_signed(false, SelfSignature::Release),
            Ok(false)
        );
        assert_eq!(
            agents_must_be_release_signed(true, SelfSignature::Development),
            Ok(false)
        );
        assert_eq!(
            agents_must_be_release_signed(false, SelfSignature::Development),
            Ok(false)
        );
        for pinned in [true, false] {
            assert_eq!(
                agents_must_be_release_signed(pinned, SelfSignature::Unverified),
                Err(UnverifiedService)
            );
        }
    }

    /// The same fact reads the same as on the Linux and Windows Piers
    /// (`arcen_telemetry::session_failure`); this Pier's own failures keep
    /// static classes, and every pair is a valid `SESSION_AUTH_FAIL`.
    #[test]
    fn a_failed_handshake_is_named_by_the_shared_vocabulary() {
        use arcen_pier_macos::auth::AuthFailure;
        use arcen_pier_macos::session::HandshakeError;
        use arcen_session::session_setup::SetupRefusal;
        let cases: Vec<(HandshakeError, (&str, &str))> = vec![
            (
                HandshakeError::Rejected(AuthFailure::InvalidCredentials),
                ("credential_verification", "invalid_credentials"),
            ),
            (
                HandshakeError::Rejected(AuthFailure::SignInServiceUnavailable),
                ("credential_verification", "sign_in_service_unavailable"),
            ),
            (
                HandshakeError::Rejected(AuthFailure::PolicyUnavailable),
                ("credential_verification", "sign_in_service_unavailable"),
            ),
            (
                HandshakeError::Rejected(AuthFailure::TooManyAttempts),
                ("throttle", "too_many_attempts"),
            ),
            (
                HandshakeError::Rejected(AuthFailure::NotConsoleOwner),
                ("authenticate", "not_console_owner"),
            ),
            (
                HandshakeError::Rejected(AuthFailure::HostBusy),
                ("session_admission", "host_busy"),
            ),
            (
                HandshakeError::AuthTimeout,
                ("await_auth_response", "timeout"),
            ),
            (
                HandshakeError::ApplicationHandshakeTimeout,
                ("application_handshake_timeout", "timeout"),
            ),
            (
                HandshakeError::WrongAuthFrame,
                ("await_auth_response", "protocol_error"),
            ),
            (
                HandshakeError::MalformedAuthResponse,
                ("parse_auth_response", "protocol_error"),
            ),
            (
                HandshakeError::SetupRefused(SetupRefusal::video_request("no 10-bit")),
                ("validate_video_request", "setup_refused"),
            ),
            (
                HandshakeError::SetupRefused(SetupRefusal::multi_monitor("no displays")),
                ("validate_multi_monitor_request", "setup_refused"),
            ),
            (HandshakeError::PeerClosed, ("handshake", "peer_closed")),
            (
                HandshakeError::Transport("password=hunter2".to_owned()),
                ("handshake", "transport_error"),
            ),
        ];
        for (error, expected) in cases {
            let (stage, reason_class) = super::handshake_failure_class(&error);
            assert_eq!((stage, reason_class), expected, "{error}");
            let fields =
                arcen_telemetry::lifecycle_fields::session_auth_fail("pam", stage, reason_class)
                    .expect("a valid SESSION_AUTH_FAIL");
            let text = format!("{fields:?}");
            assert!(!text.contains("hunter2"), "{text}");
        }
    }

    /// The body of `name` in `source`, up to its closing brace `end`.
    fn body_of<'a>(source: &'a str, name: &str, end: &str) -> &'a str {
        let body = &source[source
            .find(name)
            .unwrap_or_else(|| panic!("{name} in source"))..];
        &body[..body.find(end).unwrap_or_else(|| panic!("end of {name}"))]
    }

    /// R4-07, D-01: an agent whose watchdog did not start is replaced before
    /// any Deck is admitted, and a Deck that left before its hello is locked
    /// out before anything is printed.
    #[test]
    fn the_first_lock_has_nothing_to_wait_for() {
        let source = include_str!("main.rs");
        let agent_loop = body_of(source, "async fn agent_loop(", "\n}\n");
        let at = |needle: &str| {
            agent_loop
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} in agent_loop"))
        };
        assert!(at("warmup::spawn_watchdog()") < at("warmup::replace_without_watchdog("));
        assert!(at("warmup::replace_without_watchdog(") < at("agent_slot("));

        let serve_one = body_of(source, "async fn serve_one(", "\n}\n");
        let left = &serve_one[serve_one
            .find("HandshakeError::LeftBeforeHello {")
            .expect("LeftBeforeHello in serve_one")..];
        let locked = left.find("end_before_hello(").expect("end_before_hello");
        let printed = left
            .find("println!(")
            .expect("the departure is still reported");
        assert!(locked < printed, "the lock comes before stdout");
    }

    #[test]
    fn a_refused_transport_offer_is_classified_after_sign_in() {
        use arcen_pier_macos::session::HandshakeError;
        let error = HandshakeError::TransportOffer {
            refusal: arcen_protocol::TransportRefusal::NotOffered,
            admission: None,
        };
        assert_eq!(
            super::handshake_failure_class(&error),
            ("await_client_hello", "transport_offer_refused")
        );
    }

    #[test]
    fn a_failed_input_revision_is_classified_after_sign_in() {
        use arcen_pier_macos::session::HandshakeError;
        let mismatch = arcen_protocol::messages::require_current_input_protocol(4).unwrap_err();
        let error = HandshakeError::InputProtocol {
            mismatch,
            admission: None,
        };
        assert_eq!(
            super::handshake_failure_class(&error),
            ("await_client_hello", "input_protocol_mismatch")
        );
        assert!(error.to_string().contains("update both peers"));
    }

    #[test]
    fn an_unbuildable_hello_is_classified_after_sign_in() {
        use arcen_pier_macos::session::{HandshakeError, HelloError};
        let error = HandshakeError::HelloUnavailable {
            error: HelloError::Serialize("detail".to_owned()),
            admission: None,
        };
        assert_eq!(
            super::handshake_failure_class(&error),
            ("send_server_hello", "hello_unavailable")
        );
    }

    /// #597: nothing on the agent's executor reaches `VideoToolbox` or Core
    /// Audio before the agent registers and before a Deck's warm-up wait.
    #[test]
    fn a_wedged_core_audio_never_holds_the_agent_before_it_registers() {
        let session = include_str!("session.rs");
        let policy = body_of(session, "pub fn from_config(", "\n    }\n");
        assert!(
            !policy.contains("encoder_capabilities()"),
            "building the policy must not probe VideoToolbox"
        );

        let source = include_str!("main.rs");
        let agent = body_of(source, "fn run_agent(", "\n}\n");
        let started = agent
            .find("warmup::start()")
            .expect("the agent starts the warm-up");
        assert!(started < agent.find("agent_loop(").expect("agent_loop"));
        assert!(!agent.contains("encoder_capabilities()"));
        let agent_loop = body_of(source, "async fn agent_loop(", "\n}\n");
        assert!(agent_loop.contains("warmup::spawn_watchdog()"));
        assert!(agent_loop.contains("warmup::beat()"));
        // Only the agent, which launchd starts again, may replace itself:
        // `serve` would just end (review of #597).
        let production = &source[..source.find("\nmod tests {").expect("tests")];
        assert_eq!(production.matches("warmup::spawn_watchdog()").count(), 1);
        assert!(body_of(source, "fn run_serve(", "\n}\n").contains("warmup::start()"));

        let serve_one = body_of(source, "async fn serve_one(", "\n}\n");
        let at = |needle: &str| {
            serve_one
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} in serve_one"))
        };
        let gate = at("warmup::ready_for_deck().await");
        // The first Core Audio read of a connection, and the handshake that
        // advertises the encoder, wait for the warm-up.
        assert!(gate < at("microphone_input::backend_available_if_enabled("));
        // And never synchronously on this thread (#714 R5-12).
        assert!(!serve_one.contains("microphone_input::backend_available()"));
        assert!(gate < at("perform_for_peer("));
        assert!(serve_one[gate..at("perform_for_peer(")].contains("stalled.deck_reason()"));
    }

    #[test]
    fn probe_microphone_answers_its_own_help() {
        let args = |values: &[&str]| -> Vec<String> {
            values.iter().map(|value| (*value).to_string()).collect()
        };
        assert!(super::wants_general_help(&args(&[
            "arcen-pier-macos",
            "--help"
        ])));
        assert!(super::wants_general_help(&args(&[
            "arcen-pier-macos",
            "probe-audio",
            "-h"
        ])));
        assert!(!super::wants_general_help(&args(&[
            "arcen-pier-macos",
            "probe-microphone",
            "--help"
        ])));
        let probe = args(&["probe-microphone", "--help"]);
        let (command, _, rest) = super::parse_args(&probe).unwrap();
        assert_eq!(command, "probe-microphone");
        assert_eq!(rest, ["--help"]);
    }

    /// #630: a stream the shared receiver refuses never opens the device, so
    /// it never admits a session to the microphone hub.
    #[test]
    fn the_microphone_receiver_starts_before_the_device_is_opened() {
        let source = include_str!("main.rs");
        let serve_one = body_of(source, "async fn serve_one(", "\n}\n");
        let at = |needle: &str| {
            serve_one
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} in serve_one"))
        };
        assert!(at("PreparedMicrophone::new(") < at("NativeMicrophoneDevice::open("));
        assert!(!serve_one.contains("MicrophoneIngress::new("));
    }

    /// Records the hand-back in order; never touches this Mac.
    struct RecordedEnd {
        lock: super::LockOutcome,
        steps: Vec<String>,
    }

    impl super::AttachmentEnd for RecordedEnd {
        async fn tell_deck(&mut self, reason: &str) {
            self.steps.push(format!("tell:{reason}"));
        }
        async fn lock(
            &mut self,
            departure: arcen_session::console_session::Departure,
        ) -> super::LockOutcome {
            self.steps.push(format!("lock:{}", departure.token()));
            self.lock
        }
        async fn await_lock_screen(
            &mut self,
            locked: super::LockOutcome,
            departure: arcen_session::console_session::Departure,
        ) {
            self.steps
                .push(format!("await:{locked:?}:{}", departure.token()));
        }
        async fn restore_outputs(&mut self) {
            self.steps.push("outputs".to_owned());
        }
        fn restore_audio(&mut self) {
            self.steps.push("audio".to_owned());
        }
        async fn release_input(&mut self) {
            self.steps.push("input".to_owned());
        }
        fn release_guard(&mut self) {
            self.steps.push("guard".to_owned());
        }
    }

    fn stream_ended(
        error: &arcen_pier_macos::stream::StreamError,
        frames_sent: u64,
    ) -> arcen_session::console_session::stream_end::StreamEnd {
        arcen_session::console_session::stream_end::StreamEnd::classify(
            error.end_cause(),
            frames_sent,
        )
    }

    /// What `stream:didStopWithError:` reports for `code` in
    /// `SCStreamErrorDomain` (-3817: a person pressed Stop Sharing).
    fn stopped_by(code: i64) -> arcen_pier_macos::stream::StreamError {
        arcen_pier_macos::stream::StreamError::Capture(
            arcen_pier_macos::capture::CaptureError::StreamStopped(
                arcen_pier_macos::capture::StreamStop {
                    description: "The stream stopped.".to_owned(),
                    domain:
                        arcen_session::console_session::stream_end::SCREEN_CAPTURE_KIT_ERROR_DOMAIN
                            .to_owned(),
                    code,
                },
            ),
        )
    }

    #[tokio::test]
    async fn a_stream_the_system_stopped_is_not_told_and_still_locks() {
        use arcen_session::console_session::stream_end::StreamEnd;
        // The system stopped it, the window server connection was lost, a
        // display went away: the Deck may reconnect, the session locks.
        for code in [-3821, -3805, -3815] {
            let end = stream_ended(&stopped_by(code), 300);
            assert_eq!(end, StreamEnd::Failed, "{code}");
            let mut host = RecordedEnd {
                lock: super::LockOutcome::Locked,
                steps: Vec::new(),
            };
            super::end_attachment(&mut host, Some(end)).await;
            assert_eq!(
                host.steps.first().map(String::as_str),
                Some("lock:deck_left")
            );
            assert!(!host.steps.iter().any(|step| step.starts_with("tell:")));
            assert_eq!(host.steps.last().map(String::as_str), Some("guard"));
        }
    }

    #[tokio::test]
    async fn stopped_sharing_tells_the_deck_then_locks_and_releases_the_guard() {
        use arcen_session::console_session::stream_end::{DECK_REASON_SHARING_STOPPED, StreamEnd};
        // A person pressed Stop Sharing after a session that had streamed
        // for a while.
        let end = stream_ended(&stopped_by(-3817), 4_200);
        assert_eq!(end, StreamEnd::CaptureStopped);
        assert_eq!(end.reason_class(), "capture_stopped");

        let mut host = RecordedEnd {
            lock: super::LockOutcome::Locked,
            steps: Vec::new(),
        };
        let locked = super::end_attachment(&mut host, Some(end)).await;
        assert_eq!(locked, super::LockOutcome::Locked);
        assert_eq!(
            host.steps,
            [
                format!("tell:{DECK_REASON_SHARING_STOPPED}"),
                "lock:capture_stopped".to_owned(),
                "await:Locked:capture_stopped".to_owned(),
                "outputs".to_owned(),
                "audio".to_owned(),
                "input".to_owned(),
                "guard".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn a_refused_lock_is_awaited_before_anything_is_given_back() {
        let end = stream_ended(&stopped_by(-3817), 0);
        let mut host = RecordedEnd {
            lock: super::LockOutcome::NotLocked,
            steps: Vec::new(),
        };
        super::end_attachment(&mut host, Some(end)).await;
        let position = |step: &str| host.steps.iter().position(|seen| seen == step);
        let awaited = position("await:NotLocked:capture_stopped").expect("the lock is awaited");
        assert!(awaited < position("outputs").expect("outputs"));
        assert_eq!(host.steps.last().map(String::as_str), Some("guard"));
    }

    #[tokio::test]
    async fn a_dropped_deck_is_not_told_and_still_locks() {
        let end = stream_ended(
            &arcen_pier_macos::stream::StreamError::PeerGone("reset".to_owned()),
            10,
        );
        let mut host = RecordedEnd {
            lock: super::LockOutcome::Locked,
            steps: Vec::new(),
        };
        super::end_attachment(&mut host, Some(end)).await;
        assert_eq!(
            host.steps.first().map(String::as_str),
            Some("lock:deck_left")
        );
        assert!(!host.steps.iter().any(|step| step.starts_with("tell:")));

        // The desk watch told the Deck itself.
        let mut host = RecordedEnd {
            lock: super::LockOutcome::Locked,
            steps: Vec::new(),
        };
        super::end_attachment(&mut host, None).await;
        assert_eq!(
            host.steps.first().map(String::as_str),
            Some("lock:deck_left")
        );
        assert_eq!(host.steps.last().map(String::as_str), Some("guard"));
    }

    /// Waits as the hand-back does for a session that refused its first
    /// lock and refuses every ask again (or locks once `lock_after` asks
    /// were refused), for at most `limit` of this runtime's paused clock; a
    /// Deck asks for the slot all along. Returns how it ended (`None`: still
    /// waiting), the slot marks, the asks and how many of them were told the
    /// desk was held.
    async fn wait_refused(
        desk: arcen_session::console_session::lock_wait::WaitingDesk,
        lock_after: Option<u32>,
        limit: Duration,
    ) -> (
        Option<arcen_session::console_session::lock_wait::LockWaitEnd>,
        Vec<bool>,
        u32,
        u32,
    ) {
        let asks = std::cell::Cell::new(0_u32);
        let held_asks = std::cell::Cell::new(0_u32);
        let held = std::cell::RefCell::new(Vec::new());
        let wait = super::await_lock_screen(
            super::LockOutcome::NotLocked,
            Some(501),
            arcen_session::console_session::Departure::DeckLeft,
            desk,
            |held| {
                asks.set(asks.get() + 1);
                held_asks.set(held_asks.get() + u32::from(held));
                std::future::ready(if lock_after.is_some_and(|after| asks.get() > after) {
                    super::LockOutcome::Locked
                } else {
                    super::LockOutcome::NotLocked
                })
            },
            || true,
            |mark| held.borrow_mut().push(mark),
        );
        let end = tokio::time::timeout(limit, wait).await.ok().flatten();
        (end, held.into_inner(), asks.get(), held_asks.get())
    }

    #[tokio::test(start_paused = true)]
    async fn a_required_desk_stays_private_past_the_grace_and_marks_its_slot() {
        use arcen_session::console_session::lock_wait::WaitingDesk;
        // A lock screen off by policy: an hour on, the desk is still held,
        // the newcomer never ended the wait, and the asks stay bounded
        // (every 5 s for the grace, then every 30 s).
        let (end, held, asks, held_asks) =
            wait_refused(WaitingDesk::Required, None, Duration::from_secs(3_600)).await;
        assert_eq!(end, None);
        assert_eq!(held, [true]);
        assert!((120..=135).contains(&asks), "{asks}");
        // Asks within the grace are errors of their own; held ones are not.
        assert_eq!(asks - held_asks, 12);
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_desk_is_given_back_once_its_session_locks() {
        use arcen_session::console_session::lock_wait::{LockWaitEnd, WaitingDesk};
        let (end, held, _, _) =
            wait_refused(WaitingDesk::Required, Some(20), Duration::from_secs(3_600)).await;
        assert_eq!(end, Some(LockWaitEnd::Locked));
        assert_eq!(held, [true, false]);
    }

    #[tokio::test(start_paused = true)]
    async fn on_and_off_keep_the_grace_and_the_yield() {
        use arcen_session::console_session::lock_wait::{LockWaitEnd, WaitingDesk};
        // privacy.desk "on", the Deck asked for privacy: given back after
        // the grace, unlocked and reported.
        let (end, held, _, _) =
            wait_refused(WaitingDesk::Private, None, Duration::from_secs(3_600)).await;
        assert_eq!(end, Some(LockWaitEnd::GraceExpired));
        assert!(held.is_empty());
        // A desk that was not private gives the slot to the waiting Deck.
        let (end, held, _, _) =
            wait_refused(WaitingDesk::Live, None, Duration::from_secs(3_600)).await;
        assert_eq!(end, Some(LockWaitEnd::YieldedToNewDeck));
        assert!(held.is_empty());
    }

    /// Serialises the tests that publish an abandoned startup: there is one
    /// per process.
    static ABANDONED_STARTUP: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_startup_waiting_on_the_prompt_keeps_admitting_on_its_proven_mute() {
        use super::{
            StartupMute, abandon_audio_startup, hand_over_startup, mute_held_by_abandoned_startup,
        };
        let _published = ABANDONED_STARTUP
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let muted = arcen_session::local_playback::MuteEvidence::observed(true, Some(true));
        let startup = std::sync::Arc::new(std::sync::Mutex::new(StartupMute::Pending));
        // Nothing to hold before the tap exists.
        assert!(abandon_audio_startup(&startup).is_none());
        *startup.lock().expect("startup") = StartupMute::Held(muted);
        assert_eq!(abandon_audio_startup(&startup), Some(muted));
        let (evidence, admitted) = mute_held_by_abandoned_startup().expect("still muting");
        assert_eq!(evidence, muted);
        assert!(
            mute_policy_allows_session(
                arcen_session::pier_config::LocalPlayback::Muted,
                Some(evidence)
            )
            .is_ok()
        );
        // A worker that returned without a tap proves nothing more.
        assert!(matches!(
            hand_over_startup(&startup, Ok::<_, arcen_pier_macos::audio::AudioError>(None)),
            Ok(None)
        ));
        assert!(mute_held_by_abandoned_startup().is_none());
        // Nobody holds the startup: it is gone, not muting.
        drop((startup, admitted));
        assert!(mute_held_by_abandoned_startup().is_none());

        // A worker that unwound dropped its tap: nothing is admitted on it.
        let startup = std::sync::Arc::new(std::sync::Mutex::new(StartupMute::Held(muted)));
        assert_eq!(abandon_audio_startup(&startup), Some(muted));
        drop(super::StartupUnwound(std::sync::Arc::clone(&startup)));
        assert!(mute_held_by_abandoned_startup().is_none());
    }

    #[test]
    fn relays_are_bounded_overall_and_per_source() {
        use arcen_session::session_admission::{
            PREAUTH_PER_SOURCE, PreauthAdmission, PreauthRefusal,
        };
        let count = std::sync::Arc::new(PreauthAdmission::new(
            super::RELAY_LIMIT,
            PREAUTH_PER_SOURCE,
        ));
        let one: std::net::IpAddr = "203.0.113.1".parse().expect("address");
        let two: std::net::IpAddr = "203.0.113.2".parse().expect("address");
        let first = count.try_enter(one).expect("first");
        let second = count.try_enter(one).expect("second");
        assert_eq!(
            count.try_enter(one).err(),
            Some(PreauthRefusal::SourceBusy),
            "one address may not take every slot"
        );
        let third = count.try_enter(two).expect("another address");
        assert_eq!(
            count.try_enter(two).err(),
            Some(PreauthRefusal::Full),
            "overall bound"
        );
        drop(first);
        assert!(count.try_enter(one).is_ok(), "a slot comes back");
        drop((second, third));
    }

    #[test]
    #[cfg(not(feature = "lab-pen-probe"))]
    fn shipped_builds_have_no_pen_injecting_probe() {
        // `probe-pen` posts clicks under the installed agent's Accessibility
        // approval; any same-user process could start it as a launchd job.
        for args in [&["probe-pen"][..], &["probe-pen", "--strokes"]] {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            assert!(parse_args(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    #[cfg(not(feature = "lab-bridged-hid-probe"))]
    fn shipped_builds_have_no_bridged_hid_probe() {
        // `probe-bridged-hid` sends the Wacom mode switch to a bridged
        // tablet's HID device.
        for args in [&["probe-bridged-hid"][..], &["probe-bridged-hid", "--json"]] {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            assert!(parse_args(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    #[cfg(feature = "lab-pen-probe")]
    fn lab_builds_parse_the_pen_probe_and_its_arguments() {
        let args: Vec<String> = ["probe-pen", "--area", "1,2,3,4", "--strokes"]
            .iter()
            .map(|arg| (*arg).to_owned())
            .collect();
        let (command, _, support) = parse_args(&args).expect("lab build");
        assert_eq!(command, "probe-pen");
        assert_eq!(support, args[1..]);
    }

    #[test]
    fn parses_validation_and_config_path() {
        let args = vec![
            "validate-config".to_owned(),
            "--config".to_owned(),
            "/tmp/pier.json".to_owned(),
        ];
        let (command, path, _) = parse_args(&args).expect("valid arguments");
        assert_eq!(command, "validate-config");
        assert_eq!(path.to_str(), Some("/tmp/pier.json"));
    }

    #[test]
    fn rejects_missing_config_path() {
        let args = vec!["--config".to_owned()];
        assert!(parse_args(&args).is_err());
    }

    #[tokio::test]
    async fn a_session_the_desk_watch_ends_reports_the_frames_its_stream_sent() {
        use super::{Watched, serve_watched};
        use std::sync::atomic::{AtomicBool, Ordering};
        let lost = AtomicBool::new(false);
        // The stream `serve_one` runs, counting into the tally it is handed;
        // the watch ends the session after 42 frames and drops it.
        let outcome: Watched<u64> = serve_watched(
            |sent_frames| {
                let lost = &lost;
                async move {
                    for _ in 0..42 {
                        sent_frames.add_one();
                        tokio::task::yield_now().await;
                    }
                    lost.store(true, Ordering::Release);
                    std::future::pending::<u64>().await
                }
            },
            Some(&lost),
            None::<std::future::Pending<()>>,
            arcen_telemetry::SentFrames::default(),
        )
        .await;
        assert!(
            matches!(outcome, Watched::WatchEnded { frames_sent: 42 }),
            "{outcome:?}"
        );

        // Without a watch the stream's own result stands.
        let outcome = serve_watched(
            |_| async { 7_u64 },
            None,
            None::<std::future::Pending<()>>,
            arcen_telemetry::SentFrames::default(),
        )
        .await;
        assert!(matches!(outcome, Watched::Stream(7)), "{outcome:?}");
    }

    #[tokio::test]
    async fn an_unlocked_lock_screen_ends_its_stream_as_signed_in() {
        use super::{Watched, serve_watched};
        let unlocked = tokio::sync::Notify::new();
        let outcome: Watched<u64> = serve_watched(
            |sent_frames| {
                let unlocked = &unlocked;
                async move {
                    for _ in 0..5 {
                        sent_frames.add_one();
                        tokio::task::yield_now().await;
                    }
                    unlocked.notify_one();
                    std::future::pending::<u64>().await
                }
            },
            None,
            Some(unlocked.notified()),
            arcen_telemetry::SentFrames::default(),
        )
        .await;
        assert!(
            matches!(outcome, Watched::SignedIn { frames_sent: 5 }),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn an_unlocked_lock_screen_is_handed_back_without_a_lock() {
        use arcen_session::console_session::stream_end::StreamEnd;
        let mut host = RecordedEnd {
            lock: super::LockOutcome::NotOurs,
            steps: Vec::new(),
        };
        let locked = super::end_attachment(&mut host, Some(StreamEnd::SignedIn)).await;
        assert_eq!(locked, super::LockOutcome::NotOurs);
        // No close reason: the Deck follows a plain close into the desktop.
        assert_eq!(
            host.steps.first().map(String::as_str),
            Some("lock:signed_in_at_lock_screen")
        );
        assert_eq!(
            super::lock_on_departure(
                Some(u32::MAX - 7),
                arcen_session::console_session::Departure::SignedInAtLockScreen,
                false,
            )
            .await,
            super::LockOutcome::NotOurs
        );
    }

    /// The hand-over slot is one per process: its tests take turns.
    static HANDOVER_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    /// An account that holds no console: a lock the code under test asks for
    /// is skipped as another account's, never this Mac's.
    const NOBODY: u32 = u32::MAX - 7;

    fn hold_for_test() -> u64 {
        use std::sync::atomic::Ordering;
        super::hold_handover(NOBODY, None, None, None);
        super::HANDOVER_GENERATION.load(Ordering::Acquire)
    }

    #[tokio::test]
    async fn a_deck_that_comes_back_and_streams_commits_the_hand_over_without_a_lock() {
        static LOCKED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let _turn = HANDOVER_TESTS.lock().await;
        let generation = hold_for_test();
        assert!(super::poll_handover(generation).is_err());
        let takeover = super::take_over_handover().await;
        assert!(takeover.holds());
        // Taken: its timer finds nothing to lock.
        assert!(matches!(super::poll_handover(generation), Ok(None)));
        let mut takeover = takeover;
        takeover.lock_now = |uid| LOCKED.store(uid, std::sync::atomic::Ordering::Release);
        drop(takeover.commit(true));
        assert_eq!(LOCKED.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn a_re_attach_that_fails_before_streaming_locks_the_session() {
        static DROPPED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let _turn = HANDOVER_TESTS.lock().await;
        // An early return abandons the take-over: it locks, then gives back.
        let generation = hold_for_test();
        let takeover = super::take_over_handover().await;
        assert!(takeover.holds());
        let locked = std::sync::Mutex::new(None);
        takeover
            .abandon_with(|uid, _, _| {
                *locked.lock().expect("lock") = Some(uid);
                async {}
            })
            .await;
        assert_eq!(*locked.lock().expect("lock"), Some(NOBODY));
        assert!(matches!(super::poll_handover(generation), Ok(None)));

        // A path that neither commits nor abandons (a panic) locks on drop.
        let _ = hold_for_test();
        let mut takeover = super::take_over_handover().await;
        takeover.lock_now = |uid| DROPPED.store(uid, std::sync::atomic::Ordering::Release);
        drop(takeover);
        assert_eq!(DROPPED.load(std::sync::atomic::Ordering::Acquire), NOBODY);

        // `serve_one` takes the hand-over before it arms its own guard, and
        // every return before the stream abandons it.
        let source = include_str!("main.rs");
        let body = &source[source.find("async fn serve_one(").expect("serve_one")..];
        let body = &body[..body.find("\n}\n").expect("end of serve_one")];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} in serve_one"))
        };
        let taken = at("take_over_handover().await");
        let committed = at("takeover.commit(");
        assert!(taken < at("arm_lock_guard("));
        assert!(at("send_microphone_result(") < committed);
        assert!(committed < at("serve_watched("));
        let span = &body[taken..committed];
        // A refusal abandons the hand-over; a Deck that could not be sent
        // its sound or microphone result is gone, and ends as a lost
        // transport through the hand-back, which locks first (R2-01).
        assert_eq!(
            span.matches("return SessionOutcome::").count(),
            span.matches("takeover.abandon().await;").count()
                + span.matches("end_unstreamed_attachment(").count(),
            "every return before the stream locks the session"
        );
        // The two ways a Deck that could not be sent its sound or microphone
        // result ends, and the agent's own stop before it starts.
        assert_eq!(span.matches("end_unstreamed_attachment(").count(), 3);
        // The mirror watch starts after the last return before the stream,
        // so no early return detaches it while its displays go (R2-04).
        let watched = at("MirrorWatch::start(");
        assert!(at("send_microphone_result(") < watched && watched < committed);
        assert!(!body[watched..committed].contains("return "));
        assert!(
            !span.contains(")?") && !span.contains("await?"),
            "no early exit by `?`"
        );
    }

    /// A3-05: every step that may still refuse the session comes before the
    /// shown desk is arranged, so a refusal never lets the guard and its
    /// record go while the desk is arranged; from the arrangement on, every
    /// ending is the hand-back, which gives the desk back first.
    #[test]
    fn a_shown_desk_is_arranged_after_the_last_refusal_before_the_stream() {
        let source = include_str!("main.rs");
        let serve_one = body_of(source, "async fn serve_one(", "\n}\n");
        let at = |needle: &str| {
            serve_one
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} in serve_one"))
        };
        let arranged = at(".arrange_and_place(cover,");
        for refusal in [
            "arm_lock_guard(",
            "arm_desk_privacy(",
            "start_session_audio(",
            "send_audio_result(",
            "send_microphone_result(",
        ] {
            assert!(at(refusal) < arranged, "{refusal} after the arrangement");
        }
        let last_return = serve_one[..at("serve_watched(")]
            .rfind("return SessionOutcome::")
            .expect("refusals before the stream");
        assert!(last_return < arranged, "a return after the arrangement");
        assert!(arranged < at("MirrorWatch::start(") && arranged < at("takeover.commit("));
        assert_eq!(serve_one.matches(".arrange_and_place(").count(), 1);
        // #1107: unread places start no stream; the hand-back ends it.
        assert!(arranged < at("(!places_unread).then("));
        assert!(at("(!places_unread).then(") < at("serve_desktop("));
        let unread = super::unread_places();
        assert_eq!(
            arcen_session::console_session::stream_end::StreamEnd::classify(
                unread.error.end_cause(),
                unread.stats.frames_sent,
            )
            .deck_reason(),
            Some(arcen_session::session_setup::DECK_REASON_CAPTURE_START_FAILED),
        );
    }

    #[tokio::test]
    async fn a_deck_that_leaves_before_its_hello_ends_with_the_lock_first() {
        // #589: the Deck left while the agent set its session up. Not a
        // failed handshake: the session is locked first, as for any Deck
        // that leaves.
        let _turn = HANDOVER_TESTS.lock().await;
        let abandoned = std::sync::Mutex::new(None);
        let mut host = RecordedEnd {
            lock: super::LockOutcome::Locked,
            steps: Vec::new(),
        };
        let locked =
            super::finish_before_hello(super::take_over_handover().await, &mut host, |_| async {
                *abandoned.lock().expect("lock") = Some(());
            })
            .await;
        assert_eq!(locked, super::LockOutcome::Locked);
        assert_eq!(abandoned.lock().expect("lock").take(), None);
        assert_eq!(
            host.steps.first().map(String::as_str),
            Some("lock:deck_left"),
            "the lock comes first, and the departed Deck is told nothing"
        );

        // A Deck of the account back after a lock-screen hand-over took it,
        // and left before it streamed: the hand-over is abandoned, which
        // locks the session and gives the desk back.
        let generation = hold_for_test();
        let mut host = RecordedEnd {
            lock: super::LockOutcome::Locked,
            steps: Vec::new(),
        };
        let takeover = super::take_over_handover().await;
        super::finish_before_hello(takeover, &mut host, |takeover| async {
            takeover
                .abandon_with(|uid, _, _| {
                    *abandoned.lock().expect("lock") = Some(());
                    assert_eq!(uid, NOBODY);
                    async {}
                })
                .await;
        })
        .await;
        assert_eq!(abandoned.lock().expect("lock").take(), Some(()));
        assert!(host.steps.is_empty());
        assert!(matches!(super::poll_handover(generation), Ok(None)));
    }

    #[tokio::test]
    async fn a_deck_that_stops_waiting_for_an_expiry_takes_its_desk_and_guard() {
        use arcen_session::console_session::desk_privacy::{
            DeckDeskPrivacy, DeskExposure, DeskPrivacyPolicy,
        };
        use std::sync::atomic::{AtomicU8, Ordering};
        // 1: the expiry gave back a desk plan (so its desk and guard); 2: it
        // gave back an entry with nothing left in it.
        static EXPIRY_GAVE: AtomicU8 = AtomicU8::new(0);
        static LOCKED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let _turn = HANDOVER_TESTS.lock().await;
        let plan = DeskPrivacyPolicy::default().plan(
            DeskExposure::PhysicalDesk,
            DeckDeskPrivacy::from_request(None),
        );
        super::hold_handover(NOBODY, None, Some(plan), None);
        let generation = super::HANDOVER_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        assert!(matches!(
            super::poll_handover_at(generation, Duration::from_secs(1_000_000)),
            Ok(Some((NOBODY, false, Some(_))))
        ));
        // The expiry's lock is still being refused when the Deck stops
        // waiting: it takes the hand-over's desk and guard with it, so its
        // own end (here before it streams) locks and gives the desk back
        // with the restore, whatever the expiry does later.
        let mut takeover = super::take_over_handover_within(Duration::from_millis(200)).await;
        assert!(takeover.holds());
        assert!(
            takeover
                .pending
                .as_ref()
                .is_some_and(|pending| pending.desk_plan == Some(plan))
        );
        // A later Deck does not wait for that expiry again.
        let started = std::time::Instant::now();
        assert!(!super::take_over_handover().await.holds());
        assert!(started.elapsed() < Duration::from_secs(1));
        takeover.lock_now = |uid| LOCKED.store(uid, Ordering::Release);
        let given_back = std::sync::Mutex::new(false);
        takeover
            .abandon_with(|_, _, plan| {
                *given_back.lock().expect("lock") = plan.is_some();
                async {}
            })
            .await;
        assert!(
            *given_back.lock().expect("lock"),
            "the successor's end gives it back"
        );
        // The expiry ends with nothing of the desk left to give back.
        super::finish_expiry_with(generation, |pending| {
            EXPIRY_GAVE.store(
                if pending.desk_plan.is_some() || pending.desk_privacy.is_some() {
                    1
                } else {
                    2
                },
                Ordering::Release,
            );
        });
        assert_eq!(EXPIRY_GAVE.load(Ordering::Acquire), 2);
        assert!(matches!(super::poll_handover(generation), Ok(None)));
    }

    #[tokio::test]
    async fn a_waiter_cannot_arm_before_the_expiry_has_given_the_desk_back() {
        let _turn = HANDOVER_TESTS.lock().await;
        let generation = hold_for_test();
        let _ = super::poll_handover_at(generation, Duration::from_secs(1_000_000));
        // The give-back takes its time (joining the watcher, releasing the
        // guard): the entry stays in the slot until it is done.
        let expiry = std::thread::spawn(move || {
            super::finish_expiry_with(generation, |_| {
                std::thread::sleep(Duration::from_millis(400));
            });
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Even a Deck whose own wait has run out waits for the give-back.
        let attach = tokio::spawn(super::take_over_handover_within(Duration::ZERO));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !attach.is_finished(),
            "it waits for the give-back to finish"
        );
        expiry.join().expect("expiry");
        let takeover = attach.await.expect("attach");
        assert!(!takeover.holds());
        assert!(matches!(super::poll_handover(generation), Ok(None)));
    }

    #[tokio::test]
    async fn a_re_attach_during_an_expiry_waits_and_takes_nothing() {
        let _turn = HANDOVER_TESTS.lock().await;
        let generation = hold_for_test();
        // The hold runs out: the expiry is locking the session.
        assert!(matches!(
            super::poll_handover_at(generation, Duration::from_secs(1_000_000)),
            Ok(Some((NOBODY, false, None)))
        ));
        let attach = tokio::spawn(super::take_over_handover());
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!attach.is_finished(), "it waits for the expiry");
        // The expiry locked and gives the desk back; only then does the
        // Deck go on, as an attachment to a locked session.
        super::finish_expiry(generation);
        let takeover = attach.await.expect("attach");
        assert!(
            !takeover.holds(),
            "nothing of the expired hand-over is taken"
        );
        assert!(matches!(super::poll_handover(generation), Ok(None)));
    }

    #[tokio::test]
    async fn a_streamed_sign_in_handed_on_after_its_guard_is_locked_at_once() {
        let _turn = HANDOVER_TESTS.lock().await;
        // #595: the account's agent came after the guard had run out (a
        // first sign-in starts it late): the expiry locks at its first poll.
        let generation = super::hold_handover_for(NOBODY, None, None, None, Duration::ZERO);
        assert!(matches!(
            super::poll_handover_at(generation, super::handover_now()),
            Ok(Some((NOBODY, false, None)))
        ));
        super::finish_expiry(generation);
        // With time left, a Deck of the account that attaches takes it over.
        let generation =
            super::hold_handover_for(NOBODY, None, None, None, Duration::from_secs(15));
        assert!(matches!(
            super::poll_handover_at(generation, super::handover_now()),
            Err(left) if left <= Duration::from_secs(15)
        ));
        let takeover = super::take_over_handover().await;
        assert!(takeover.holds());
        drop(takeover.commit(false));
        assert!(matches!(super::poll_handover(generation), Ok(None)));
    }

    #[tokio::test]
    async fn a_streamed_sign_in_is_held_unless_a_deck_already_streams() {
        let _turn = HANDOVER_TESTS.lock().await;
        let policy = arcen_pier_macos::session::SessionPolicy {
            serving_uid: Some(NOBODY),
            ..arcen_pier_macos::session::SessionPolicy::default()
        };
        let no_guard = || async { None };
        let generation = || super::HANDOVER_GENERATION.load(std::sync::atomic::Ordering::Acquire);

        // A committed attachment owns the session: its every ending locks.
        let streaming = super::StreamingSession::begin();
        let before = generation();
        assert!(
            !super::hold_streamed_sign_in_with(&policy, Duration::from_secs(15), no_guard).await
        );
        assert_eq!(generation(), before);
        drop(streaming);

        // Review of #602: the returning Deck passed its handshake and looked
        // for a hand-over before `HoldSignIn` arrived, then fails its set-up
        // (a refused required desk, a lost audio result): it neither commits
        // nor locks, so the hold must be there to lock the session.
        let counted = super::ActiveSession::begin();
        let takeover = super::take_over_handover().await;
        assert!(!takeover.holds());
        assert!(
            super::hold_streamed_sign_in_with(&policy, Duration::from_secs(15), no_guard).await
        );
        let held = generation();
        takeover
            .abandon_with(|_, _, _| async { panic!("nothing was taken over") })
            .await;
        drop(counted);
        assert!(matches!(
            super::poll_handover_at(held, Duration::from_secs(1_000_000)),
            Ok(Some((NOBODY, false, None)))
        ));
        super::finish_expiry(held);

        // The same attachment set up to the stream takes the hold over: no
        // expiry locks the session it streams, and a later hold is declined.
        let counted = super::ActiveSession::begin();
        let takeover = super::take_over_handover().await;
        assert!(
            super::hold_streamed_sign_in_with(&policy, Duration::from_secs(15), no_guard).await
        );
        let held = generation();
        let streaming = takeover.commit(false);
        assert!(matches!(super::poll_handover(held), Ok(None)));
        assert!(
            !super::hold_streamed_sign_in_with(&policy, Duration::from_secs(15), no_guard).await
        );
        drop(streaming);
        drop(counted);

        // The login window's agent and a hand run hold nothing.
        let login_window = arcen_pier_macos::session::SessionPolicy {
            login_window: true,
            ..policy.clone()
        };
        assert!(
            !super::hold_streamed_sign_in_with(&login_window, Duration::from_secs(15), no_guard)
                .await
        );
        assert!(
            !super::hold_streamed_sign_in_with(
                &arcen_pier_macos::session::SessionPolicy::default(),
                Duration::from_secs(15),
                no_guard
            )
            .await
        );
    }

    /// An attachment record beside the test binary: its directory, path
    /// and contents. The caller removes the directory.
    fn record_scratch(
        name: &str,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        arcen_session::console_session::owner_death::AttachmentRecord,
    ) {
        let directory = std::env::current_exe()
            .expect("test binary")
            .parent()
            .expect("binary directory")
            .join(format!(
                "arcen-handover-record-{name}-{}",
                std::process::id()
            ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("scratch created");
        let path = directory.join("deck-attachment");
        let record = arcen_session::console_session::owner_death::AttachmentRecord::new(
            "100017",
            "6F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0",
            501,
        )
        .expect("record");
        (directory, path, record)
    }

    #[tokio::test]
    async fn an_attachment_that_commits_as_the_hold_expires_keeps_its_record() {
        use arcen_pier_macos::lock_guard::LockGuard;
        let _turn = HANDOVER_TESTS.lock().await;
        let (directory, path, record) = record_scratch("expiring");
        let policy = arcen_pier_macos::session::SessionPolicy {
            serving_uid: Some(NOBODY),
            ..arcen_pier_macos::session::SessionPolicy::default()
        };
        // A returning Deck is set up, its own guard armed, when the
        // streamed sign-in's hold arrives with nothing left of its guard.
        let counted = super::ActiveSession::begin();
        let attachment = LockGuard::record_only(path.clone(), &record).expect("attachment");
        let takeover = super::take_over_handover().await;
        let hold_guard = LockGuard::record_only(path.clone(), &record).expect("hold");
        assert!(
            super::hold_streamed_sign_in_with(&policy, Duration::ZERO, || async {
                Some(hold_guard)
            })
            .await
        );
        let held = super::HANDOVER_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        // Its expiry locks the session at the first poll.
        assert!(matches!(
            super::poll_handover_at(held, super::handover_now()),
            Ok(Some((NOBODY, false, None)))
        ));
        // The attachment commits meanwhile and leaves that expiry alone; the
        // expiry then gives its guard back.
        let streaming = takeover.commit(false);
        super::finish_expiry(held);
        assert!(
            path.exists(),
            "the streaming attachment's record outlives the expired hold's guard"
        );
        drop(streaming);
        attachment.release();
        drop(counted);
        assert!(!path.exists(), "its own hand-back removes it");
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[tokio::test]
    async fn an_attachment_that_fails_set_up_leaves_the_record_to_the_hold() {
        use arcen_pier_macos::lock_guard::LockGuard;
        let _turn = HANDOVER_TESTS.lock().await;
        let (directory, path, record) = record_scratch("setup-failed");
        let policy = arcen_pier_macos::session::SessionPolicy {
            serving_uid: Some(NOBODY),
            ..arcen_pier_macos::session::SessionPolicy::default()
        };
        let counted = super::ActiveSession::begin();
        let attachment = LockGuard::record_only(path.clone(), &record).expect("attachment");
        let takeover = super::take_over_handover().await;
        let hold_guard = LockGuard::record_only(path.clone(), &record).expect("hold");
        assert!(
            super::hold_streamed_sign_in_with(&policy, Duration::from_secs(15), || async {
                Some(hold_guard)
            })
            .await
        );
        let held = super::HANDOVER_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        // The attachment fails its set-up: nothing taken over to abandon,
        // and its guard released by the early return.
        takeover
            .abandon_with(|_, _, _| async { panic!("nothing was taken over") })
            .await;
        drop(attachment);
        drop(counted);
        assert!(
            path.exists(),
            "the hold still stands on the record until it locks the session"
        );
        assert!(matches!(
            super::poll_handover_at(held, Duration::from_secs(1_000_000)),
            Ok(Some((NOBODY, false, None)))
        ));
        super::finish_expiry(held);
        assert!(
            !path.exists(),
            "the hold's give-back, after its lock, removes it"
        );
        std::fs::remove_dir_all(&directory).expect("scratch removed");
    }

    #[tokio::test]
    async fn configured_loopback_bind_stays_on_loopback() {
        let address = resolve_bind_addr_for_test("127.0.0.1", 18444)
            .await
            .expect("loopback resolves");
        assert_eq!(address.ip(), std::net::IpAddr::from([127, 0, 0, 1]));
        assert_eq!(address.port(), 18444);
    }

    /// A lease whose release takes as long as a capture's teardown does
    /// while the System Audio Recording prompt is unanswered (scaled down),
    /// and says which thread released it.
    struct SlowLease(std::sync::mpsc::Sender<Option<String>>);

    impl super::AudioRelease for SlowLease {
        fn release(self) {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let _ = self
                .0
                .send(std::thread::current().name().map(str::to_owned));
        }
    }

    fn muted() -> arcen_pier_macos::audio::MuteEvidence {
        arcen_pier_macos::audio::MuteEvidence {
            requested: true,
            observed_muted: Some(true),
            honoured: true,
        }
    }

    /// #534: the lease a startup returns after its session stopped waiting
    /// (the prompt held its capture start for ~90 s) used to be torn down by
    /// the worker, holding the startup slot (the next sessions were refused
    /// as busy), or by the agent's session thread when a session held it
    /// last (every session froze). Its release blocks for as long as the
    /// prompt waits, so it happens on a thread of its own.
    #[test]
    fn a_startups_late_lease_is_released_on_a_thread_of_its_own() {
        use super::{StartupMute, hand_over_startup, stop_waiting_for_startup};
        let fast = std::time::Duration::from_millis(150);
        for held in [true, false] {
            let (sent, released) = std::sync::mpsc::channel();
            let startup = std::sync::Arc::new(std::sync::Mutex::new(if held {
                StartupMute::<SlowLease>::Held(muted())
            } else {
                StartupMute::<SlowLease>::Pending
            }));
            // The session's budget runs out.
            assert_eq!(stop_waiting_for_startup(&startup).is_some(), held);
            // The worker returns late, with a lease, and must not release it.
            let returned = std::time::Instant::now();
            let handed = hand_over_startup(&startup, Ok::<_, ()>(Some(SlowLease(sent))));
            assert!(
                matches!(handed, Ok(None)),
                "nobody reads the worker's result"
            );
            assert!(returned.elapsed() < fast, "the worker returns at once");
            // The last holder (a session ending, or the worker) lets go.
            let dropped = std::time::Instant::now();
            drop(startup);
            assert!(dropped.elapsed() < fast, "dropping it does not wait");
            assert_eq!(
                released
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("released"),
                Some(super::AUDIO_RELEASE_THREAD.to_owned()),
                "held: {held}"
            );
        }
    }

    /// #534 review: a tap created after its session's budget ran out (the
    /// real order: `Pending`, the session stops waiting, then the worker's
    /// tap exists) is not mistaken for one a session waits on. Later
    /// sessions are admitted on its mute, and its late lease is released
    /// off the worker, which holds the startup slot.
    #[test]
    fn a_tap_created_after_its_session_stopped_waiting_admits_later_sessions() {
        use super::{
            StartupMute, abandon_audio_startup, hand_over_startup, hold_startup_tap,
            mute_held_by_abandoned_startup, note_tap_held, stop_waiting_for_startup,
        };
        let fast = std::time::Duration::from_millis(150);
        // What `start_capture_with_mute_lease` does, in the order a slow tap
        // create runs it, on the cell the agent publishes.
        {
            let _published = ABANDONED_STARTUP
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let startup = std::sync::Arc::new(std::sync::Mutex::new(StartupMute::Pending));
            assert!(abandon_audio_startup(&startup).is_none(), "no tap yet");
            note_tap_held(&startup, muted());
            let (evidence, admitted) =
                mute_held_by_abandoned_startup().expect("later sessions are admitted on it");
            assert_eq!(evidence, muted());
            drop((startup, admitted));
        }
        // The worker's late lease, on the same order: released off the
        // worker, at once.
        let (sent, released) = std::sync::mpsc::channel();
        let startup = std::sync::Arc::new(std::sync::Mutex::new(StartupMute::<SlowLease>::Pending));
        assert!(stop_waiting_for_startup(&startup).is_none());
        assert!(
            hold_startup_tap(&startup, muted()),
            "abandoned with its mute"
        );
        let returned = std::time::Instant::now();
        let handed = hand_over_startup(&startup, Ok::<_, ()>(Some(SlowLease(sent))));
        assert!(
            matches!(handed, Ok(None)),
            "the lease is not handed to nobody"
        );
        assert!(returned.elapsed() < fast, "the worker returns at once");
        drop(startup);
        assert_eq!(
            released
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("released"),
            Some(super::AUDIO_RELEASE_THREAD.to_owned())
        );
        // A session still waiting gets the lease, as before.
        let (sent, _released) = std::sync::mpsc::channel();
        let startup = std::sync::Arc::new(std::sync::Mutex::new(StartupMute::<SlowLease>::Pending));
        assert!(!hold_startup_tap(&startup, muted()));
        assert!(matches!(
            hand_over_startup(&startup, Ok::<_, ()>(Some(SlowLease(sent)))),
            Ok(Some(_))
        ));
    }

    /// #534: a session that finds the startup slot taken by another
    /// session's startup waits for it (here, until that startup is
    /// abandoned to the prompt with the Mac muted) instead of being refused.
    #[tokio::test]
    async fn a_busy_startup_slot_is_waited_for_not_a_refusal() {
        use super::{StartAttempt, through_busy_slot};
        let attempts = std::cell::Cell::new(0_u32);
        let admitted = through_busy_slot(
            || (attempts.get() >= 3).then_some(Ok("muted by the waiting startup")),
            || {
                attempts.set(attempts.get() + 1);
                std::future::ready(Err::<&str, _>(StartAttempt::Busy))
            },
            std::time::Duration::from_secs(4),
        )
        .await;
        assert_eq!(admitted, Ok("muted by the waiting startup"));
        // A slot that stays taken past the wait is refused, with a reason
        // that does not send the Deck to the host.
        let refused = through_busy_slot(
            || None,
            || std::future::ready(Err::<(), _>(StartAttempt::Busy)),
            std::time::Duration::from_millis(120),
        )
        .await
        .expect_err("refused");
        assert!(!super::deck_reason_for_audio_refusal(&refused).contains("At the host"));
    }

    /// #534: no audio refusal sends the person at the Deck to the host to
    /// answer the prompt; a prompt waiting for an answer is served (and
    /// named) instead.
    #[test]
    fn no_audio_refusal_sends_the_deck_to_the_host() {
        let timed_out = "local playback mute could not be established: host audio did not start \
            within 1500 ms. If this host has never been granted system audio recording, approve \
            \"Arcen Agent Helper\" under System Settings > Privacy & Security > System Audio \
            Recording; the prompt blocks capture until it is answered.";
        for reason in [
            timed_out,
            &super::audio_startup_failure(arcen_pier_macos::blocking::ExclusiveFailure::Busy),
        ] {
            assert!(
                !super::deck_reason_for_audio_refusal(reason).contains("At the host"),
                "{reason}"
            );
        }
    }

    #[test]
    fn the_session_audio_line_tells_a_quiet_mac_from_a_capture_that_failed() {
        use super::session_audio_line;
        assert_eq!(session_audio_line(true, true, true), "host audio: on");
        assert!(session_audio_line(true, true, false).contains("nothing is playing"));
        assert!(session_audio_line(true, false, false).contains("CaptureUnavailable"));
        assert!(session_audio_line(false, false, false).contains("did not ask"));
    }

    #[tokio::test]
    async fn audio_result_send_uses_the_stream_write_deadline() {
        struct PendingSink;
        impl futures_util::Sink<Message> for PendingSink {
            type Error = std::io::Error;
            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Pending
            }
            fn start_send(self: std::pin::Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
                unreachable!("poll_ready never permits a send")
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        let mut sink = PendingSink;
        let started = Instant::now();
        let audio = arcen_media::audio::ResolvedAudioStream::disabled(
            arcen_media::audio::AudioProtocolMode::V1,
            arcen_protocol::messages::AudioStreamReason::CaptureUnavailable,
        );
        let error = send_audio_result_with_timeout(&mut sink, audio, Duration::from_millis(5))
            .await
            .expect_err("audio result writes must not wait forever");
        assert!(error.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(1));

        let mut sink = PendingSink;
        let started = Instant::now();
        let microphone = arcen_media::audio::ResolvedMicrophoneStream::disabled(
            1,
            arcen_protocol::messages::MicrophoneStreamReason::BackendUnavailable,
        );
        let error =
            send_microphone_result_with_timeout(&mut sink, microphone, Duration::from_millis(5))
                .await
                .expect_err("microphone result writes must not wait forever");
        assert!(error.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn parses_inventory_command_without_config() {
        let args = vec!["inventory".to_owned()];
        let (command, path, _) = parse_args(&args).expect("valid arguments");
        assert_eq!(command, "inventory");
        assert_eq!(
            path.to_str(),
            Some("/Library/Application Support/Arcen/pier.json")
        );
    }

    #[test]
    fn registering_audio_consent_is_its_own_command() {
        // macOS lists a subject under Privacy & Security only once it has
        // asked, and for system audio only a Core Audio process tap asks.
        // Until something asks there is nothing in the pane to switch on, so
        // audio stayed unavailable on a healthy host with no prompt and no
        // entry. This must stay a separate command: creating a tap holds the
        // output device, and doing it inside `serve` would contend with the
        // first session's own tap.
        let args = vec!["register-audio-consent".to_owned()];
        let (command, _, _) = parse_args(&args).expect("valid arguments");
        assert_eq!(command, "register-audio-consent");
    }

    #[test]
    fn mandatory_mute_without_evidence_refuses_the_session() {
        let refused = mute_policy_allows_session(
            arcen_session::pier_config::LocalPlayback::Muted,
            Some(arcen_pier_macos::audio::MuteEvidence {
                requested: true,
                observed_muted: Some(false),
                honoured: false,
            }),
        )
        .expect_err("unhonoured mandatory mute must refuse admission");
        assert!(refused.contains("mute was not honoured"));
        assert!(
            mute_policy_allows_session(arcen_session::pier_config::LocalPlayback::Muted, None)
                .is_err()
        );
        assert!(
            mute_policy_allows_session(arcen_session::pier_config::LocalPlayback::Audible, None)
                .is_ok(),
            "the explicit audible override does not require mute evidence",
        );
    }

    #[test]
    fn video_only_mute_starts_only_the_tap_lease() {
        let disabled = arcen_media::audio::ResolvedAudioStream::disabled(
            arcen_media::audio::AudioProtocolMode::V1,
            arcen_protocol::messages::AudioStreamReason::DisabledByPolicy,
        );

        assert_eq!(
            audio_startup_kind(disabled, arcen_session::pier_config::LocalPlayback::Muted),
            AudioStartupKind::MuteOnly,
            "a video-only muted session must not enter the recorder's sample-rate checks"
        );
        assert_eq!(
            audio_startup_kind(disabled, arcen_session::pier_config::LocalPlayback::Audible),
            AudioStartupKind::None
        );
    }

    #[test]
    fn negotiated_opus_starts_capture_for_the_opus_encoder() {
        let opus = arcen_media::audio::ResolvedAudioStream {
            mode: arcen_media::audio::AudioProtocolMode::V1,
            codec: Some(arcen_protocol::wire::AudioCodec::Opus),
            frame_spec: arcen_media::audio::AudioFrameSpec::V1,
            bitrate: arcen_media::audio::AudioBitrateTier::Kbps128,
            fec: false,
            dtx: false,
            reason: arcen_protocol::messages::AudioStreamReason::Enabled,
        };

        // The macOS Pier encodes Opus itself, so an Opus
        // negotiation needs the same capture a PCM one does.
        assert_eq!(
            audio_startup_kind(opus, arcen_session::pier_config::LocalPlayback::Audible),
            AudioStartupKind::Capture,
        );
        assert_eq!(
            audio_startup_kind(opus, arcen_session::pier_config::LocalPlayback::Muted),
            AudioStartupKind::Capture,
            "a muted session that sends audio holds its mute lease through the capture"
        );
    }

    #[test]
    fn parses_permissions_command_without_config() {
        let args = vec!["permissions".to_owned()];
        let (command, path, _) = parse_args(&args).expect("valid arguments");
        assert_eq!(command, "permissions");
        assert_eq!(
            path.to_str(),
            Some("/Library/Application Support/Arcen/pier.json")
        );
    }

    #[test]
    fn parses_diagnostics_command_with_config_path() {
        let args = vec![
            "diagnostics".to_owned(),
            "--config".to_owned(),
            "/tmp/pier.json".to_owned(),
        ];
        let (command, path, _) = parse_args(&args).expect("valid arguments");
        assert_eq!(command, "diagnostics");
        assert_eq!(path.to_str(), Some("/tmp/pier.json"));
    }

    #[test]
    fn preserves_support_bundle_arguments_after_command() {
        let args = vec![
            "--config".to_owned(),
            "/tmp/pier.json".to_owned(),
            "support-bundle".to_owned(),
            "--out".to_owned(),
            "/tmp/support".to_owned(),
        ];
        let (command, path, support_args) = parse_args(&args).expect("valid arguments");
        assert_eq!(command, "support-bundle");
        assert_eq!(path.to_str(), Some("/tmp/pier.json"));
        assert_eq!(
            support_args,
            vec!["--out".to_owned(), "/tmp/support".to_owned()]
        );
    }

    thread_local! {
        /// Whether this thread's next hand-back steps cannot start a thread.
        static REFUSE_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(super) fn spawn_step<T: Send + 'static>(
        name: &str,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<std::thread::JoinHandle<T>> {
        if REFUSE_SPAWN.get() {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
        }
        std::thread::Builder::new().name(name.to_owned()).spawn(job)
    }

    #[tokio::test]
    async fn a_step_whose_thread_cannot_start_still_runs() {
        REFUSE_SPAWN.set(true);
        let here = std::thread::current().id();
        let ran = super::off_executor("refused", move || std::thread::current().id()).await;
        REFUSE_SPAWN.set(false);
        assert_eq!(ran, Some(here));
    }

    #[tokio::test]
    async fn a_tear_down_without_a_thread_keeps_the_admission() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let torn_down = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&torn_down);
        REFUSE_SPAWN.set(true);
        let admission =
            super::tear_down_displays(move || done.store(true, Ordering::SeqCst), Some(7)).await;
        REFUSE_SPAWN.set(false);
        assert!(torn_down.load(Ordering::SeqCst));
        assert_eq!(admission, Some(7));
    }

    thread_local! {
        /// The hand-back steps this thread was asked to replace the agent for.
        static REPLACED: std::cell::RefCell<Vec<(String, Duration)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The agent's replacement, recorded: it returns as `serve`'s would.
    pub(super) fn replace_for_stuck_hand_back(step: &str, waited: Duration) -> bool {
        REPLACED.with(|replaced| replaced.borrow_mut().push((step.to_owned(), waited)));
        false
    }

    /// A display tear-down that never ends (a mirror watch stuck in a
    /// display transaction) keeps the session's admission and replaces the
    /// agent after the hand-back step's wait, its lock guard still armed;
    /// one that finishes late gives the admission back (A1-01, F-02).
    #[tokio::test(start_paused = true)]
    async fn a_stuck_display_tear_down_keeps_the_admission_and_replaces_the_agent() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Admission(Arc<AtomicBool>);
        impl Drop for Admission {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let released = Arc::new(AtomicBool::new(false));
        let (never_signalled, stuck) = std::sync::mpsc::channel::<()>();
        let tear_down = super::tear_down_displays(
            move || {
                let _ = stuck.recv();
            },
            Some(Admission(Arc::clone(&released))),
        );
        tokio::pin!(tear_down);
        let replaced = || REPLACED.with(|replaced| replaced.borrow().clone());

        let early = super::HAND_BACK_STEP_WAIT.saturating_sub(Duration::from_secs(1));
        assert!(tokio::time::timeout(early, &mut tear_down).await.is_err());
        assert!(replaced().is_empty());
        assert!(!released.load(Ordering::SeqCst));

        // Past the wait the agent is replaced; a process nothing restarts
        // keeps waiting, the admission still held.
        let late = Duration::from_secs(60);
        assert!(tokio::time::timeout(late, &mut tear_down).await.is_err());
        let replaced = replaced();
        assert_eq!(replaced.len(), 1, "{replaced:?}");
        assert_eq!(replaced[0].0, "display-tear-down");
        assert!(replaced[0].1 >= super::HAND_BACK_STEP_WAIT);
        assert!(!released.load(Ordering::SeqCst));

        // The worker finishing late hands the admission back, unreleased.
        drop(never_signalled);
        let admission = tear_down.await.expect("the admission comes back");
        assert!(!released.load(Ordering::SeqCst));
        drop(admission);
        assert!(released.load(Ordering::SeqCst));
    }
}
