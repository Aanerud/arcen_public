// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! `arcen-host` binary entry point.
//!
//! Parses the CLI, brings up the logging backbone, installs the rustls crypto
//! provider, then runs the TLS/WebSocket server (`net::serve`) on a Tokio
//! runtime until SIGINT/SIGTERM. PAM authentication is available in Stage 2;
//! native display control and input arrive in later stages.

use std::process::ExitCode;
use std::sync::Arc;

use arcen_pier_linux::cli;
use arcen_pier_linux::logging::{self, target};
use arcen_pier_linux::net;

const TLS_VERSION_USAGE: &str = "TLS1.3";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = dispatch_multicall(&args) {
        return code;
    }

    fn dispatch_multicall(args: &[String]) -> Option<ExitCode> {
        let subcommand = args.get(1)?.as_str();
        let helper_args = || {
            let mut rewritten = Vec::with_capacity(args.len() - 1);
            rewritten.push(format!("arcen-{subcommand}"));
            rewritten.extend(args.iter().skip(2).cloned());
            rewritten
        };
        match subcommand {
            "capenc" => {
                arcen_capenc::run_with_args(helper_args());
                Some(ExitCode::SUCCESS)
            }
            "audiocap" => {
                arcen_audiocap::run_with_args(&helper_args());
                Some(ExitCode::SUCCESS)
            }
            "input-helper" => Some(match arcen_input_helper::run_with_args(&helper_args()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("input-helper: {error}");
                    ExitCode::FAILURE
                }
            }),
            "session-agent" => {
                let args = args.iter().skip(2).cloned().collect::<Vec<_>>();
                Some(arcen_pier_linux::session::agent::agent_main(&args))
            }
            "session-launcher" => {
                let args = args.iter().skip(2).cloned().collect::<Vec<_>>();
                Some(arcen_pier_linux::session::launcher::launcher_main(&args))
            }
            #[cfg(target_os = "linux")]
            "login-session" => {
                let args = args.iter().skip(2).cloned().collect::<Vec<_>>();
                Some(arcen_pier_linux::session::login_session::login_session_main(&args))
            }
            "usb-bridge-helper" => {
                let args = args.iter().skip(2).cloned().collect::<Vec<_>>();
                Some(arcen_pier_linux::usb_bridge::helper_main(&args))
            }
            "usb-bridge-ipc-self-test" => Some(arcen_pier_linux::usb_bridge::ipc_self_test_main()),
            "new-host-cert" => Some(arcen_pier_linux::host_cert::main(&args[2..])),
            "paired-peers" => Some(arcen_pier_linux::paired_peers::main(&args[2..])),
            "probe-microphone" => Some(arcen_pier_linux::microphone_probe::probe_main(&args[2..])),
            "wayland" => Some(arcen_pier_linux::session::wayland::wayland_main(&args[2..])),
            #[cfg(target_os = "linux")]
            "polkit-rule" => Some(arcen_pier_linux::session::polkit_remote::cli_main(
                &args[2..],
            )),
            #[cfg(target_os = "linux")]
            "diagnose" => Some(arcen_pier_linux::session::diagnose::diagnose_main(
                &args[2..],
            )),
            #[cfg(target_os = "linux")]
            "repair-x11-unix-dir" => {
                Some(arcen_pier_linux::session::socket_dirs::cli_main(&args[2..]))
            }
            _ => None,
        }
    }

    if args
        .get(1)
        .is_some_and(|argument| argument == "support-bundle")
    {
        let options = match arcen_pier_linux::support_bundle::parse_options(&args[2..]) {
            Ok(options) => options,
            Err(error) => {
                eprintln!("support bundle arguments failed: {error}");
                return ExitCode::FAILURE;
            }
        };
        return match arcen_pier_linux::support_bundle::run(&options) {
            Ok(result) => {
                println!("{}", result.path.display());
                if result.omission_count != 0 {
                    eprintln!(
                        "support bundle completed with {} unavailable or omitted sources",
                        result.omission_count
                    );
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("support bundle failed: {error}");
                ExitCode::FAILURE
            }
        };
    }

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("arcen-host {}", arcen_pier_linux::VERSION);
        println!("{}", arcen_pier_linux::SOURCE_OFFER);
        println!("Source: {}", arcen_pier_linux::SOURCE_URL);
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return ExitCode::SUCCESS;
    }
    if args
        .get(1)
        .is_some_and(|argument| argument == "validate-config")
    {
        return match resolve_startup(&args[2..]) {
            Ok((config, _)) => {
                println!("Pier configuration is valid.");
                println!("effective {}", config.multi_monitor_policy.summary());
                println!("effective {}", config.log_policy.summary());
                println!(
                    "effective login display: {}",
                    config.effective_login_display().summary()
                );
                if let Some(problem) = &config.login_display_record_problem {
                    println!("warning: {problem}");
                }
                print_legacy_keys(&config.multi_monitor_policy, &config.log_policy);
                for warning in &config.usb_passthrough.warnings {
                    println!("warning: {warning}");
                }
                arcen_pier_linux::usb_bridge::configure_usb_passthrough(
                    config.usb_passthrough.policy,
                );
                if let Some(line) = arcen_pier_linux::usb_bridge::native_tablet_status() {
                    println!("{line}");
                }
                println!("{}", arcen_pier_linux::usb_bridge::forwarded::status_line());
                println!(
                    "{}",
                    arcen_media::refine::operator_status_line(
                        arcen_pier_linux::media::capenc::REFINE_COMPILED,
                        config.lossless_refinement,
                    )
                );
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("invalid configuration: {error}");
                ExitCode::FAILURE
            }
        };
    }

    let (mut config, logging_options) = match resolve_startup(&args[1..]) {
        Ok(resolved) => resolved,
        Err(error) => {
            eprintln!("configuration failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    let log_controller = match logging::init(&logging_options) {
        Ok(controller) => Arc::new(controller),
        Err(error) => {
            eprintln!("logging setup failed: {error}");
            return ExitCode::FAILURE;
        }
    };

    // Multi-monitor heads are discovered once, after logging is up and before
    // the configuration is shared with the listener.
    #[cfg(target_os = "linux")]
    let config = {
        let mut config = config;
        arcen_pier_linux::display::nvidia_discovery::apply_startup_discovery(&mut config);
        config
    };
    let config = Arc::new(config);

    let build = arcen_pier_linux::build_identity();
    tracing::info!(
        target: target::NET,
        version = %arcen_pier_linux::VERSION,
        build_id = %build.build_id,
        revision = %build.source_revision,
        profile = %build.build_profile,
        license = "AGPL-3.0-only",
        source = arcen_pier_linux::SOURCE_URL,
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        host = %config.host,
        port = config.port,
        audio = config.audio_enabled,
        audio_compressed = config.audio_compressed,
        microphone_input = config.microphone_input_enabled,
        lossless_refinement = config.lossless_refinement,
        "arcen-host starting"
    );
    // The effective common settings and where each came from.
    tracing::info!(
        target: target::NET,
        multi_monitor = %config.multi_monitor_policy.summary(),
        logging = %config.log_policy.summary(),
        login_display = %config.effective_login_display().summary(),
        login_display_source = config.effective_login_display().source.token(),
        "effective operator settings"
    );
    if let Some(problem) = &config.login_display_record_problem {
        tracing::warn!(target: target::NET, problem = %problem, "installer's login display ignored");
    }
    let legacy_keys: Vec<&str> = config
        .multi_monitor_policy
        .legacy_keys
        .iter()
        .chain(&config.log_policy.legacy_keys)
        .copied()
        .collect();
    if !legacy_keys.is_empty() {
        tracing::warn!(
            target: target::NET,
            keys = %legacy_keys.join(", "),
            "Pier config uses earlier platform keys; the common multi_monitor and logging keys replace them"
        );
    }
    if logging_options.retention_was_clamped {
        tracing::warn!(
            target: target::NET,
            retention_days = logging_options.policy.retention_days(),
            "configured log retention was clamped to the supported range"
        );
    }
    match log_controller.managed_log_path() {
        Some(path) => tracing::info!(
            target: target::NET,
            log = %path.display(),
            "managed logging backbone up"
        ),
        None => tracing::info!(
            target: target::NET,
            log_dir = %logging::log_dir().display(),
            "legacy logging backbone up (rolling file + stderr)"
        ),
    }

    #[cfg(not(target_os = "linux"))]
    tracing::warn!(
        target: target::NET,
        "running the LINUX host binary on {}: WS/TLS/handshake/relay are exercised, \
         but real capture/encode needs a Linux GPU host — use a stub via --capenc-bin",
        std::env::consts::OS
    );

    // Install the ring crypto provider ONCE before any rustls ServerConfig.
    net::tls::init_crypto();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(target: target::NET, error = %e, "failed to build Tokio runtime");
            flush_logging_before_exit(&log_controller);
            return ExitCode::FAILURE;
        }
    };

    // Before any start-up work, which can take minutes (an automatic Wayland
    // re-qualification): a SIGHUP from logrotate must not end the process,
    // and a SIGTERM must stop it in order.
    let mut signals =
        runtime.block_on(async { arcen_pier_linux::service_signals::ServiceSignals::install() });

    if let Err(error) = runtime.block_on(signals.during_startup(
        &log_controller,
        arcen_pier_linux::deskside::recover_pending_display(),
    )) {
        tracing::error!(
            target: target::NET,
            %error,
            "deskside startup recovery failed; refusing service readiness"
        );
        flush_logging_before_exit(&log_controller);
        return ExitCode::FAILURE;
    }

    if let Err(message) = arcen_pier_linux::session::wayland::apply_configured_compositor_prefix(
        config.wayland_compositor_prefix.as_deref(),
    ) {
        tracing::error!(target: target::SESSION, "{message}");
        eprintln!("{message}");
        flush_logging_before_exit(&log_controller);
        return ExitCode::FAILURE;
    }
    // A Pier that crashed left its desktops' seat-pen rules (their devices
    // and grants died with it); none survives into this Pier.
    arcen_pier_linux::input::seat_pen::sweep_stale_rules();
    // A bridge helper that was killed (SIGKILL at a Pier stop or crash) left
    // its port's seat rule; the kernel already disconnected the port when the
    // helper's USB/IP socket closed.
    for rule in arcen_pier_linux::usb_bridge::seat::sweep_stale_rules() {
        tracing::info!(target: target::SESSION, rule = %rule, "removed a stale USB bridge seat rule");
    }
    // Desk privacy is on unless the administrator turned it off
    // (`privacy.desk`); the effective choice is said once, at start (off at
    // error level, so every log profile records it).
    if config.desk_privacy.enabled() {
        tracing::info!(target: target::SESSION, "{}", config.desk_privacy.startup_line());
    } else {
        tracing::error!(target: target::SESSION, "{}", config.desk_privacy.startup_line());
    }
    // USB passthrough (Native tablet and device forwarding) is on unless
    // the administrator disabled it (`usb.passthrough`), fixed for this
    // Pier's lifetime.
    for warning in &config.usb_passthrough.warnings {
        tracing::warn!(target: target::SESSION, "{warning}");
    }
    let usb_passthrough =
        arcen_pier_linux::usb_bridge::configure_usb_passthrough(config.usb_passthrough.policy);
    // Load the bridge's controller once, before serving: connections only
    // check sysfs, never run modprobe on an async task. A missing
    // controller leaves passthrough unavailable, with its reason; it never
    // stops the Pier.
    arcen_pier_linux::usb_bridge::prepare_backend();
    if let Some(warning) = usb_passthrough.unprovidable_warning(
        "Native tablet or device forwarding",
        &arcen_pier_linux::usb_bridge::runtime_unavailable_reason().map_or(Ok(()), Err),
    ) {
        tracing::warn!(target: target::SESSION, "{warning}");
    }
    tracing::info!(
        target: target::SESSION,
        "{}",
        arcen_pier_linux::usb_bridge::forwarded::status_line()
    );
    // Native tablet's controller belongs to one kernel release: after a
    // kernel update the operator is told the exact package to install.
    if let Some(line) = arcen_pier_linux::usb_bridge::native_tablet_status().filter(|_| {
        usb_passthrough.enabled
            && arcen_pier_linux::usb_bridge::kmod::kernel_mismatch_warning().is_some()
    }) {
        tracing::warn!(target: target::SESSION, "{line}");
    }
    // Arcen's polkit rule follows the actions installed now (packages may
    // have added some, or an upgrade from a build without it).
    #[cfg(target_os = "linux")]
    arcen_pier_linux::session::polkit_remote::ensure_at_start();
    #[cfg(target_os = "linux")]
    arcen_pier_linux::session::account_desktop::check_at_start(
        config.default_desktop.as_ref(),
        config.default_desktop_from.as_deref(),
    );
    let mut config = config;
    // Set when start-up re-qualified the host after an update: the X11
    // trigger below then waits for the next start.
    let mut requalified_at_start = false;
    match runtime.block_on(signals.during_startup(
        &log_controller,
        arcen_pier_linux::session::wayland::select_configured_provider(
            config.provider_preference,
            &config.xorg_bin,
            std::path::Path::new(config.wayland_qualification_target.record_path()),
        ),
    )) {
        // Nothing shares the configuration yet, so this does not clone it.
        Ok(configured) => {
            let config = Arc::make_mut(&mut config);
            config.desktop_provider = configured.selection.provider;
            config.wayland_qualification = configured.qualification;
        }
        Err(error) => {
            // An update that made the record stale is re-qualified here,
            // before anything listens; every other refusal stands.
            use arcen_pier_linux::session::wayland::{requalify_at_start, StartRequalify};
            let stop = signals.stop_receiver();
            match runtime.block_on(
                signals.during_startup(&log_controller, requalify_at_start(&config, &error, stop)),
            ) {
                StartRequalify::Selected(configured) => {
                    requalified_at_start = true;
                    let config = Arc::make_mut(&mut config);
                    config.desktop_provider = configured.selection.provider;
                    config.wayland_qualification = configured.qualification;
                }
                StartRequalify::Refused(message) => {
                    tracing::error!(target: target::SESSION, "{message}");
                    eprintln!("{message}");
                    flush_logging_before_exit(&log_controller);
                    return ExitCode::FAILURE;
                }
                StartRequalify::NotApplicable => {
                    eprintln!("{error}");
                    flush_logging_before_exit(&log_controller);
                    return ExitCode::FAILURE;
                }
                StartRequalify::Interrupted => {
                    tracing::info!(
                        target: target::SESSION,
                        signal = signals.stop_requested().unwrap_or("stop"),
                        "stopped during the automatic Wayland re-qualification; its desktop \
                         and temporary account were removed and no attempt was recorded"
                    );
                    flush_logging_before_exit(&log_controller);
                    return ExitCode::SUCCESS;
                }
            }
        }
    }
    // Whichever way the provider was settled (the record as found, or one
    // re-qualified after an update), X11 applications follow that record,
    // judged against the socket directory's state now.
    let mut x11_plan = arcen_pier_linux::session::wayland::configured_x11_plan(
        config.desktop_provider,
        config.wayland_x11_apps,
        config.wayland_qualification.as_deref(),
        x11_unix_dir_now(&config),
    );
    // A record that skipped X11 applications for a host precondition that
    // holds again (an operator repaired `/tmp/.X11-unix`) is re-proved now,
    // with the same bounded, SIGHUP-safe run an update uses; once per boot.
    let x11_reason = match &x11_plan {
        Ok(Some(arcen_session::wayland_x11::X11AppsPlan::Disabled(reason))) => Some(*reason),
        Err(refusal) => Some(refusal.reason),
        Ok(_) => None,
    };
    if x11_reason == Some(arcen_session::wayland_x11::X11AppsDisabledReason::PreconditionCleared) {
        use arcen_pier_linux::session::wayland::{requalify_x11_at_start, X11StartRequalify};
        if requalified_at_start {
            tracing::warn!(
                target: target::SESSION,
                x11_requalify = "after_record_version",
                "X11 applications are re-proved at the next start (this start already \
                 re-qualified the host after an update)"
            );
        } else {
            let stop = signals.stop_receiver();
            match runtime.block_on(signals.during_startup(
                &log_controller,
                requalify_x11_at_start(&config, x11_reason, stop),
            )) {
                X11StartRequalify::Finished {
                    configured: Some(configured),
                    ..
                } => {
                    {
                        let config = Arc::make_mut(&mut config);
                        config.desktop_provider = configured.selection.provider;
                        config.wayland_qualification = configured.qualification;
                    }
                    x11_plan = arcen_pier_linux::session::wayland::configured_x11_plan(
                        config.desktop_provider,
                        config.wayland_x11_apps,
                        config.wayland_qualification.as_deref(),
                        x11_unix_dir_now(&config),
                    );
                }
                X11StartRequalify::Finished {
                    configured: None, ..
                }
                | X11StartRequalify::HeldOff
                | X11StartRequalify::NotApplicable => {}
                X11StartRequalify::Interrupted => {
                    tracing::info!(
                        target: target::SESSION,
                        signal = signals.stop_requested().unwrap_or("stop"),
                        "stopped during the automatic re-qualification for X11 applications; its \
                         desktop and temporary account were removed and no attempt was recorded"
                    );
                    flush_logging_before_exit(&log_controller);
                    return ExitCode::SUCCESS;
                }
            }
        }
    }
    match x11_plan {
        Ok(plan) => Arc::make_mut(&mut config).wayland_x11_plan = plan,
        Err(refusal) => {
            eprintln!("{refusal}");
            flush_logging_before_exit(&log_controller);
            return ExitCode::FAILURE;
        }
    }

    if let Some(signal) = signals.stop_requested() {
        tracing::info!(target: target::NET, signal, "stopped before serving");
        flush_logging_before_exit(&log_controller);
        return ExitCode::SUCCESS;
    }

    let admission_runtime = arcen_pier_linux::session_admission::SessionAdmissionRuntime::new();

    let served = runtime.block_on(net::serve(
        config,
        Arc::clone(&log_controller),
        admission_runtime,
        signals,
    ));
    // Desktops still alive at exit take their pens with them when the
    // process ends; their rules go now.
    arcen_pier_linux::input::seat_pen::sweep_stale_rules();
    match served {
        Ok(()) => {
            tracing::info!(target: target::NET, "arcen-host stopped");
            flush_logging_before_exit(&log_controller);
            ExitCode::SUCCESS
        }
        Err(e) => {
            tracing::error!(target: target::NET, error = %e, "server exited with error");
            flush_logging_before_exit(&log_controller);
            ExitCode::FAILURE
        }
    }
}

/// The shared X11/ICE socket directories, when Wayland sessions may run
/// Xwayland: a missing one is recreated, an unsafe one is logged as an
/// error now (and checked again before every desktop); the result is the
/// state of `/tmp/.X11-unix`, against which a record whose X11 proof was
/// skipped for it is judged.
#[cfg(target_os = "linux")]
fn x11_unix_dir_now(
    config: &cli::Config,
) -> Result<(), arcen_session::wayland_x11::SocketDirFault> {
    if config.desktop_provider != arcen_session::desktop_provider::DesktopProvider::Wayland
        || config.wayland_x11_apps == arcen_session::wayland_x11::X11AppsSetting::Off
        || !arcen_pier_linux::session::wayland::xwayland_installed()
    {
        return Ok(());
    }
    let results = arcen_pier_linux::session::socket_dirs::prepare_production();
    for (_, result) in &results {
        if let Err(fault) = result {
            tracing::error!(
                target: target::SESSION,
                fault = fault.token(),
                "{fault}"
            );
        }
    }
    arcen_pier_linux::session::socket_dirs::x11_result(&results)
}

#[cfg(not(target_os = "linux"))]
fn x11_unix_dir_now(
    _config: &cli::Config,
) -> Result<(), arcen_session::wayland_x11::SocketDirFault> {
    Ok(())
}

/// Bounded best-effort drain of every registered observability sink before
/// process exit. The runtime is never installed via `install_global`, so
/// this explicit flush is the only way to guarantee queued canonical/dev
/// console/journald deliveries are attempted before the process exits.
fn flush_logging_before_exit(log_controller: &logging::LogController) {
    const SHUTDOWN_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
    if let Err(error) = log_controller.shutdown(SHUTDOWN_FLUSH_TIMEOUT) {
        eprintln!("logging shutdown flush incomplete: {error}");
    }
}

fn resolve_startup(args: &[String]) -> Result<(cli::Config, logging::LoggingOptions), String> {
    let mut config = cli::parse(args)?;
    // The installer's login display (#600) belongs to the installed Pier,
    // which runs with a configuration file.
    if config.config_path.is_some() {
        config.read_login_display_record(std::path::Path::new(
            arcen_session::console_session::display_convention::INSTALLER_RECORD_PATH,
        ));
    }
    let logging = logging::LoggingOptions::from_config(&config, args)?;
    // `--managed-log` outranks the configuration; report it as such.
    if logging.managed_log != config.log_policy.managed_log.value {
        config.log_policy.managed_log = arcen_session::operator_policy::Setting {
            value: logging.managed_log.clone(),
            source: arcen_session::operator_policy::SettingSource::CommandLine,
        };
    }
    Ok((config, logging))
}

fn print_help() {
    println!(
        "arcen-host {ver} — native Linux host (control plane)\n\
         \n\
         USAGE:\n    arcen-host [FLAGS] [OPTIONS]\n\
         \x20  arcen-pier support-bundle [--out <DIR>]\n\
         \x20  arcen-pier validate-config [--config <PATH>] [overrides]\n\
         \x20  arcen-pier capenc|audiocap|input-helper|session-agent|session-launcher ...\n\
         \x20  arcen-pier new-host-cert [--directory <DIR>]\n\
         \x20  arcen-pier paired-peers [--directory <DIR>] list | revoke <ID> | revoke-all\n\
         \x20  arcen-pier wayland qualify [--write] [--user <NAME> --password-file <FILE>]\n\
         \x20  arcen-pier repair-x11-unix-dir [--check | [--requalify] [--record PATH]]\n\
         \x20  arcen-pier diagnose displays [--json]\n\
         \x20  arcen-pier probe-microphone [--seconds N] [--min-tone-ms MS]\n\
         \n\
         FLAGS:\n\
         \x20   -V, --version    Print version and exit\n\
         \x20   -h, --help       Print this help and exit\n\
         \x20   -q, --quiet      Warnings and errors only\n\
         \x20   -v, --verbose    Per-event debug logging\n\
         \x20   -vv, --trace     Firehose logging\n\
         \x20       --verbosity <0..3>  Coarse logging tier\n\
         \x20       --no-auth    Disable authentication (Stage 1 default)\n\
         \x20       --unsafe-allow-remote-no-auth\n\
         \x20                      Expose no-auth mode beyond loopback (isolated dev only)\n\
         \n\
         OPTIONS:\n\
         \x20       --config <PATH>      Unified Pier JSON (default /etc/arcen/pier.json)\n\
         \x20       --no-config         Skip JSON for CLI-only diagnostics\n\
         \x20       --host <ADDR>        Bind address (default 127.0.0.1)\n\
         \x20       --port <PORT>        Direct QUIC UDP port (default 18444)\n\
         \x20       --quic-port <PORT>   Deprecated QUIC UDP port alias\n\
         \x20       --tls-cert <PATH>    Required QUIC TLS 1.3 certificate chain (PEM)\n\
         \x20       --tls-key <PATH>     Required TLS private key (PEM)\n\
         \x20       --tls-minimum-version <{tls_version_usage}>  Minimum TLS version\n\
         \x20       --tls-disabled-cipher-suite <IANA-NAME>  Repeatable ring suite blacklist\n\
         \x20       --tls-expiry-warning-days <0..3650>  Expiry warning window (default 30)\n\
         \x20       --tls-expected-san <DNS|IP>  Repeatable exact SAN requirement\n\
         \x20       --encoder <auto|nvenc|software-h264>  Encoder backend (default auto)\n\
         \x20       --codec <h264|h265>  Video codec (default h264)\n\
         \x20       --chroma <yuv420|yuv444>  Chroma; yuv444 requires h265 (default yuv420)\n\
         \x20       --bit-depth <8|10|12>  Coded component depth (default 8; 12 needs the software tier)\n\
         \x20       --color-range <limited|full>  Coded sample range (default limited)\n\
         \x20       --color-matrix <identity|bt709|bt601|bt2020ncl>  Matrix coefficients (default bt709)\n\
         \x20       --color-policy <always-on|always-off|default-on|default-off>\n\
         \x20                      Colour fidelity ceiling/default vs. client negotiation (default default-off)\n\
         \x20       --variant <id>       Probe-matrix variant id; overrides codec/chroma/bit-depth/range/matrix\n\
         \x20       --fps <N>            Target FPS (default 60)\n\
         \x20       --monitor <N>        1-based monitor index (default 1)\n\
         \x20       --display <:N>       X display to capture (default :0)\n\
         \x20       --xauthority <PATH>  XAUTHORITY for the capture child\n\
         \x20       --capenc-bin <PATH>  Ignored legacy external-helper path\n\
         \x20       --auth-mode <none|pam>  Authentication mode (default none)\n\
         \x20       --pam-service <NAME>    PAM service (default login)\n\
         \x20       --reconnect-window-secs <0..7200>  Direct resume window (default 180)\n\
         \x20       --timezone-redirection  Redirect authenticated desktop TZ (default off)\n\
         \x20       --no-timezone-redirection  Disable authenticated desktop TZ redirection\n\
         \x20       --zoneinfo-root <PATH>  Zoneinfo database root (default /usr/share/zoneinfo)\n\
         \x20       --disclaimer            Require disclaimer acceptance before PAM\n\
         \x20       --disclaimer-dir <PATH> Directory containing locale text files\n\
         \x20       --disclaimer-locale <ID> Disclaimer locale (default en_US)\n\
         \x20       --session-agent-bin <PATH>  Explicit arcen-session-agent binary\n\
         \x20       --session-launcher-bin <PATH>  Explicit privileged PAM launcher binary\n\
         \x20       --desktop-session <gnome|gnome-classic>  Desktop (default gnome)\n\
         \x20       --session-display <:N>  Dedicated PAM display (default :10; never :0)\n\
         \x20       --session-gpu-head <DFP-N>  Dedicated NVIDIA head (default DFP-1)\n\
         \x20       --xorg-bin <PATH>  Xorg executable (default /usr/libexec/Xorg)\n\
         \x20       --xorg-config-template <PATH>  Single-head NVIDIA Xorg template\n\
         \x20       --session-runtime-root <PATH>  Root-owned session artifact directory\n\
         \x20       --input-mode <none|uinput>  Native input backend (default none)\n\
         \x20       --deskside          Require physical-console input/display privacy\n\
         \x20       --deskside-firmware-sha256 <HASH>  Pinned normalized DMI/chassis hash\n\
         \x20       --deskside-console-uid <UID>  Expected active local seat0 owner\n\
         \x20       --deskside-console-display <:N>  Physical console DISPLAY\n\
         \x20       --deskside-console-xauthority <PATH>  Physical console Xauthority\n\
         \x20       --deskside-input </dev/input/by-id/...>  Repeat for every keyboard/pointer\n\
         \x20       --deskside-output <NAME,DRM_SHA256,EDID_SHA256>  Repeat for every output\n\
         \x20       --multi-monitor / --no-multi-monitor  Enable/disable multi_monitor_v1 advertisement\n\
         \x20       --multi-monitor-head <DFP-N>  Repeat to override automatic NVIDIA head discovery\n\
         \x20       --audio / --no-audio  Enable/disable host audio\n\
         \x20       --audio-compressed / --audio-uncompressed\n\
         \x20                           Force Opus 128 kbps or uncompressed PCM\n\
         \x20       --audiocap-bin <PATH> Ignored legacy external-helper path\n\
         \x20       --audio-user <session|host>  Audio runtime owner (default session)\n\
         \x20       --microphone-input / --no-microphone-input\n\
         \x20                           Allow/deny Deck microphone publication\n\
         \x20       --pactl-bin <PATH>   Session-user PipeWire-Pulse/PulseAudio control binary\n\
         \x20       --clipboard-direction <both|client_to_host|host_to_client|disabled>\n\
         \x20       --clipboard-content <all|text|image>\n\
         \x20       --clipboard-max-bytes <BYTES>  Encoded cap, 1 MiB through 20 MiB\n\
         \x20       --no-clipboard       Disable clipboard advertisement and X11 child\n\
         \x20       --managed-log <PATH>  Fixed file reopened on SIGHUP\n\
         \n\
         ENV:\n\
         \x20   ARCEN_LOG        EnvFilter override (e.g. arcen::capenc=debug)\n\
         \x20   ARCEN_LOG_DIR    Override the legacy rolling-log directory\n\
         \n\
         {offer}\n\
         Source: {source}",
        ver = arcen_pier_linux::VERSION,
        tls_version_usage = TLS_VERSION_USAGE,
        offer = arcen_pier_linux::SOURCE_OFFER,
        source = arcen_pier_linux::SOURCE_URL
    );
}

/// Names the earlier platform keys a configuration still uses.
fn print_legacy_keys(
    multi_monitor: &arcen_session::operator_policy::MultiMonitorPolicy,
    logging: &arcen_session::operator_policy::LogPolicy,
) {
    let keys: Vec<&str> = multi_monitor
        .legacy_keys
        .iter()
        .chain(&logging.legacy_keys)
        .copied()
        .collect();
    if !keys.is_empty() {
        println!(
            "earlier platform keys in use (the common multi_monitor and logging keys replace them): {}",
            keys.join(", ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args() -> Vec<String> {
        [
            "--no-config",
            "--tls-cert",
            "host.crt",
            "--tls-key",
            "host.key",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    }

    #[test]
    fn validation_uses_the_complete_startup_resolver() {
        let mut invalid_verbosity = base_args();
        invalid_verbosity.extend(["--verbosity".to_string(), "9".to_string()]);
        assert!(resolve_startup(&invalid_verbosity).is_err());

        let mut missing_log_path = base_args();
        missing_log_path.push("--managed-log".to_string());
        assert!(resolve_startup(&missing_log_path).is_err());

        let mut unknown = base_args();
        unknown.push("--surprise".to_string());
        assert!(resolve_startup(&unknown).is_err());

        let mut positional = base_args();
        positional.push("unexpected".to_string());
        assert!(resolve_startup(&positional).is_err());
    }
}
