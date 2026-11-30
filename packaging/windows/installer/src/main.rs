// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#[cfg(not(windows))]
fn main() {
    eprintln!("install-arcen-pier is Windows-only");
    std::process::exit(1);
}

/// Not `#[cfg(windows)]`: the ACL rules decide who can read the Pier's private
/// key, so they are kept unit-testable on every host.
#[cfg_attr(not(windows), allow(dead_code))]
mod acl;

/// Not `#[cfg(windows)]` for the same reason as `acl`: this rule decides
/// whether an operator's configuration is preserved or replaced.
#[cfg_attr(not(windows), allow(dead_code))]
mod diagnosis;
#[cfg_attr(not(windows), allow(dead_code))]
mod service_outcome;

/// Not `#[cfg(windows)]` for the same reason as `acl`: uninstall must not
/// delete a binary whose service is still starting.
#[cfg_attr(not(windows), allow(dead_code))]
mod scm_state;

/// Pure Windows SAN producer from discovered machine facts.
///
/// Kept outside the Windows-only installer module so migration comparisons are
/// testable on every development host.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_subject_alt_names_from_facts(
    short: Option<&str>,
    domain: Option<&str>,
    dns_fqdn: Option<&str>,
    ips: &[String],
) -> Vec<String> {
    let mut dns: Vec<String> = vec!["localhost".to_string(), "arcen-pier.local".to_string()];
    let lower = |value: &str| value.trim().trim_matches('.').to_ascii_lowercase();
    let push = |value: String, dns: &mut Vec<String>| {
        if !value.is_empty() && !dns.contains(&value) {
            dns.push(value);
        }
    };

    if let Some(short) = short.map(lower).filter(|value| !value.is_empty()) {
        push(short.clone(), &mut dns);
        // `Win32_ComputerSystem.Domain` is "WORKGROUP" on a machine that is
        // not domain-joined. Appending it would mint a name that resolves
        // nowhere, so only a domain that actually looks like a DNS suffix
        // is used.
        if let Some(domain) = domain.map(lower).filter(|value| value.contains('.')) {
            push(format!("{short}.{domain}"), &mut dns);
        }
    }
    if let Some(fqdn) = dns_fqdn.map(lower).filter(|value| !value.is_empty()) {
        push(fqdn.clone(), &mut dns);
        // Mirror of the Linux defect: a host known only by its FQDN must
        // still answer to the short name a person types.
        if let Some((short, _)) = fqdn.split_once('.') {
            push(short.to_string(), &mut dns);
        }
    }

    let mut ordered = dns;
    for address in ips {
        if !ordered.contains(address) {
            ordered.push(address.clone());
        }
    }
    ordered
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn windows_generated_bare_sans_match_typed_certificate_sans() {
        let facts = windows_subject_alt_names_from_facts(
            Some("PIER-WINDOWS"),
            Some("ad.example.internal"),
            Some("pier-windows.ad.example.internal"),
            &["127.0.0.1".to_string(), "203.0.113.55".to_string()],
        );
        let key = rcgen::KeyPair::generate().expect("key");
        let mut params = rcgen::CertificateParams::new(facts.clone()).expect("params");
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        let cert = params.self_signed(&key).expect("cert");

        assert!(
            arcen_transport::cert_marker::subject_alt_names_match_pem(
                cert.pem().as_bytes(),
                &facts,
            ),
            "typed cert SANs must match the bare Windows producer output"
        );
    }
}

#[cfg(windows)]
#[path = "../../../quic_config_migration.rs"]
mod quic_config_migration;

#[cfg(windows)]
fn main() {
    if let Err(error) = windows_main() {
        eprintln!("install-arcen-pier failed: {error}");
        std::process::exit(1);
    }
}

/// Reparse-point, owner and creation-time ACL guards for the TLS paths.
#[cfg(windows)]
mod secure_fs;

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use arcen_transport::cert_issuance::{
        HostKey, IssuanceProfile, IssuedMaterial, IssuerKey, issue,
    };
    use arcen_transport::cert_provisioning::{
        MaterialState, ProvisioningAction, ProvisioningRefusal, ProvisioningRequest, plan,
    };
    use arcen_transport::cert_publication::{self, Publication, PublicationFiles, Slot};
    use arcen_transport::cert_store::{self, InspectContext, MaterialPaths};
    use arcen_transport::cert_transaction::{JOURNAL_FILE, transaction_id};
    use time::OffsetDateTime;

    use crate::acl::{AclClass, assert_acl_sddl};
    use crate::diagnosis::is_tls_failure;
    use crate::scm_state::{ScmState, parse_state};
    use crate::service_outcome::{ServiceOutcome, finish_install};
    use arcen_session::install_lifecycle::{
        InstallEvent, InstallTransaction, ServiceStartFailure, ServiceStartPolicy,
        ServiceStartStanding, ServiceStartVerdict, ServiceStartWatch, ServiceStatusReading,
    };

    /// Set by `--verbose`. Off by default, so an administrator sees what
    /// changed, not every icacls and reg.exe line behind it.
    static VERBOSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn verbose() -> bool {
        VERBOSE.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Prints only with `--verbose`.
    macro_rules! detail {
        ($($arg:tt)*) => {
            if verbose() {
                println!($($arg)*);
            }
        };
    }

    const PIER_BYTES: &[u8] = include_bytes!(env!("ARCEN_EMBED_PIER_EXE"));
    const CP_BYTES: &[u8] = include_bytes!(env!("ARCEN_EMBED_CP_DLL"));
    /// Canonical location of the corresponding source.
    ///
    /// The installer is a distributed binary of an AGPL-3.0 work, so the offer
    /// belongs in it too, not only in the Pier it installs.
    const SOURCE_URL: &str = "https://github.com/Aanerud/arcen_public";
    /// AGPL-3.0 section 13 source offer, surfaced by `--version`.
    const SOURCE_OFFER: &str = "Arcen is free software under the GNU AGPL-3.0. It comes with ABSOLUTELY NO WARRANTY. \
         You may redistribute it under the terms of that licence. If you run a modified version \
         that others connect to over a network, you must offer them its corresponding source.";
    const DEFAULT_CONFIG: &str = include_str!("../../pier.json");
    const EVENTLOG_SOURCE_SCRIPT: &str = include_str!("../../host/eventlog-source.ps1");
    /// Shipped with the binary rather than kept only in the repository, so a
    /// sysadmin can tune the Pier on the host and so the third-party notices
    /// travel with what they describe.
    const ADMIN_GUIDE: &str = include_str!("../../../../docs/operations/pier-administration.md");
    const THIRD_PARTY_NOTICES: &str = include_str!("../../../../legal/THIRD_PARTY_NOTICES.md");
    /// The licence set written to `%ProgramData%\Arcen` beside the Pier: the
    /// AGPL, the store exception, the notice, the trademark policy and the
    /// third-party notices.
    const LEGAL_FILES: [(&str, &str); 5] = [
        ("LICENSE", include_str!("../../../../LICENSE")),
        (
            "LICENSE-EXCEPTION.md",
            include_str!("../../../../LICENSE-EXCEPTION.md"),
        ),
        ("NOTICE", include_str!("../../../../NOTICE")),
        ("TRADEMARKS.md", include_str!("../../../../TRADEMARKS.md")),
        ("THIRD_PARTY_NOTICES.md", THIRD_PARTY_NOTICES),
    ];
    const SERVICE_NAME: &str = "ArcenPier";
    const CP_DLL: &str = "arcen_credential_provider.dll";
    const EVENTLOG_SOURCE_SCRIPT_NAME: &str = "eventlog-source.ps1";
    const CLSID: &str = "{2FBE34F2-9E7A-42FA-BFBF-44897694BE60}";
    const PROVIDER_NAME: &str = "Arcen Credential Provider";
    const THREADING_MODEL: &str = "Apartment";
    #[derive(Debug)]
    struct Options {
        prefix: PathBuf,
        programdata: PathBuf,
        dry_run: bool,
        uninstall: bool,
        purge: bool,
        version: bool,
        force: bool,
        /// Take ownership of a certificate an earlier installer left without
        /// an ownership marker, keeping its key so paired Decks still trust it.
        adopt_legacy: bool,
        /// Reissue the TLS certificate over the existing key now (`--renew`).
        renew: bool,
        /// Only provision the TLS material (`--tls-only`): what
        /// `new-host-cert.ps1` runs, without installing or touching the service.
        tls_only: bool,
        service_name: String,
        /// Extra names or addresses to place in the generated TLS certificate.
        ///
        /// The certificate is otherwise built from what the machine can see of
        /// itself, and a host published through NAT or a firewall cannot see
        /// the address a Deck actually dials. The admin knows it; nothing on
        /// the host does.
        extra_sans: Vec<String>,
        /// Install usbip-win2 for USB device forwarding (on unless
        /// `--without-usbip-win2`); on uninstall, remove it when Arcen
        /// installed it.
        usbip_win2: bool,
    }

    impl Options {
        fn parse() -> Result<Self, String> {
            let mut opts = Self {
                prefix: PathBuf::from(r"C:\Program Files\Arcen\Pier"),
                programdata: default_programdata(),
                dry_run: false,
                uninstall: false,
                purge: false,
                version: false,
                force: false,
                adopt_legacy: false,
                renew: false,
                tls_only: false,
                service_name: SERVICE_NAME.to_string(),
                extra_sans: Vec::new(),
                usbip_win2: true,
            };
            let mut args = std::env::args().skip(1);
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--prefix" => {
                        opts.prefix =
                            PathBuf::from(args.next().ok_or("--prefix requires a directory")?)
                    }
                    "--programdata" => {
                        opts.programdata =
                            PathBuf::from(args.next().ok_or("--programdata requires a directory")?)
                    }
                    "--dry-run" => opts.dry_run = true,
                    "--uninstall" => opts.uninstall = true,
                    "--purge" => opts.purge = true,
                    "--version" => opts.version = true,
                    "--force" => opts.force = true,
                    "--adopt-legacy" => opts.adopt_legacy = true,
                    "--renew" => opts.renew = true,
                    "--tls-only" => opts.tls_only = true,
                    "--without-usbip-win2" => opts.usbip_win2 = false,
                    "--verbose" | "-v" => {
                        VERBOSE.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    "--service-name" => {
                        opts.service_name = args.next().ok_or("--service-name requires a name")?
                    }
                    "--extra-san" => {
                        let value = args
                            .next()
                            .ok_or("--extra-san requires a DNS name or IP address")?;
                        for entry in value.split(',') {
                            let entry = entry.trim();
                            if !entry.is_empty() {
                                opts.extra_sans.push(entry.to_ascii_lowercase());
                            }
                        }
                    }
                    "-h" | "--help" => {
                        print_usage();
                        std::process::exit(0);
                    }
                    other => return Err(format!("unknown argument: {other}")),
                }
            }
            if opts.adopt_legacy && opts.force {
                return Err(
                    "--adopt-legacy keeps the existing key and --force replaces it; \
                     pass one of them"
                        .to_owned(),
                );
            }
            if opts.adopt_legacy && opts.uninstall {
                return Err("--adopt-legacy applies to an install, not --uninstall".to_owned());
            }
            if opts.renew && opts.force {
                return Err(
                    "--renew keeps the existing key and --force replaces it; pass one of them"
                        .to_owned(),
                );
            }
            if opts.tls_only && opts.uninstall {
                return Err("--tls-only provisions TLS material; it cannot uninstall".to_owned());
            }
            // Judged as typed (an NT path such as `\??\UNC\...` would read
            // as `C:\??\...` once made absolute), then used only in the
            // absolute form every later check sees.
            opts.prefix = checked_location("--prefix", &opts.prefix)?;
            opts.programdata = checked_location("--programdata", &opts.programdata)?;
            Ok(opts)
        }

        fn staging(&self) -> bool {
            self.service_name != SERVICE_NAME
                || self.prefix != PathBuf::from(r"C:\Program Files\Arcen\Pier")
                || self.programdata != default_programdata()
        }
    }

    /// `dir` made absolute, or refused when, as typed, it names a network
    /// or device location ([`crate::acl::is_network_path`]).
    fn checked_location(option: &str, dir: &Path) -> Result<PathBuf, String> {
        if crate::acl::is_network_path(&dir.to_string_lossy()) {
            return Err(format!(
                "refusing {option} {}: it is on a network share, or not on a local drive letter",
                dir.display()
            ));
        }
        std::path::absolute(dir).map_err(|error| format!("resolve {}: {error}", dir.display()))
    }

    pub(super) fn run() -> Result<(), String> {
        let opts = Options::parse()?;
        if opts.version {
            println!("install-arcen-pier {}", env!("CARGO_PKG_VERSION"));
            println!("{SOURCE_OFFER}");
            println!("Source: {SOURCE_URL}");
            return Ok(());
        }
        if !opts.dry_run {
            require_elevated()?;
        }
        if opts.uninstall {
            uninstall(&opts)
        } else if opts.tls_only {
            install_tls_only(&opts)
        } else {
            install(&opts)
        }
    }

    fn print_usage() {
        println!(
            "USAGE: install-arcen-pier [--prefix <dir>] [--programdata <dir>] [--dry-run]\n\
             \x20                        [--uninstall] [--purge] [--version]\n\
             \x20                        [--force | --adopt-legacy | --renew] [--tls-only]\n\
             \x20                        [--verbose] [--service-name <name>]\n\
             \x20                        [--extra-san <name-or-ip>] [--without-usbip-win2]\n\
             \n\
             --prefix     Install directory (default C:\\Program Files\\Arcen\\Pier).\n\
             --programdata  Configuration and TLS directory (default\n\
             \x20            C:\\ProgramData\\Arcen). For both, every folder above it must\n\
             \x20            be administrator-only: one a non-administrator owns, or may\n\
             \x20            rename, delete, re-permission or take ownership of, is\n\
             \x20            refused (install into a separate location; never delete or\n\
             \x20            repair it in place), and a missing one is made\n\
             \x20            administrator-only. Both must be on a local disk, reached\n\
             \x20            without a link: a network share is refused.\n\
             --tls-only   Only create, keep or renew the TLS material in\n\
             \x20            <programdata>\\tls; install nothing else and leave the\n\
             \x20            service alone (what new-host-cert.ps1 runs). Reload a\n\
             \x20            running Pier after a change: sc.exe control ArcenPier 202\n\
             \x20            A --programdata of your own and the folders above it are\n\
             \x20            yours and left as they are; keep them administrator-only\n\
             \x20            (a warning names one a non-administrator could replace).\n\
             --renew      Reissue the TLS certificate over the existing key now. Paired\n\
             \x20            Decks keep trusting the host.\n\
             --adopt-legacy  Not needed any more: a self-signed key pair an older Arcen\n\
             \x20            install left behind is taken over automatically, keeping the\n\
             \x20            key so paired Decks keep trusting the host. Accepted so\n\
             \x20            existing scripts keep working.\n\
             --force      Replace the TLS key and certificate. Every paired Deck must\n\
             \x20            re-pin the host.\n\
             --verbose    Show every command and access-control check as it runs.\n\
             --without-usbip-win2  Do not install usbip-win2, the signed USB/IP\n\
             \x20            driver the Pier forwards a Deck's USB HID devices (game\n\
             \x20            controllers, control panels) through. It is installed by\n\
             \x20            default; Windows restarts its USB 3 hubs once while it\n\
             \x20            installs. On --uninstall: keep it even when Arcen installed it.\n\
             \n\
             --extra-san  Add a DNS name or IP address to the generated TLS certificate.\n\
             \x20            Repeatable, or comma-separated. Use this when the host is\n\
             \x20            reached through NAT or a firewall: the certificate is built\n\
             \x20            from what the machine can see of itself, and it cannot see\n\
             \x20            the public address a Deck dials. Without it the Deck reports\n\
             \x20            \"certificate not valid for name ...\".\n\
             \x20            Only affects a certificate being generated, so pass --force\n\
             \x20            to replace one that already exists."
        );
    }

    fn require_elevated() -> Result<(), String> {
        // `net session` prints "There are no entries in the list" in the
        // console's language; only its exit status matters here.
        let status = Command::new("net")
            .arg("session")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|e| format!("check Administrator elevation: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err("Administrator elevation is required: net session returned access denied; rerun from an elevated console".to_string())
        }
    }

    fn install(opts: &Options) -> Result<(), String> {
        println!(
            "Installing Arcen Pier {} into {} (data in {})",
            env!("CARGO_PKG_VERSION"),
            opts.prefix.display(),
            opts.programdata.display()
        );
        // Windows will not let anyone replace a running executable, so an
        // upgrade must stop the service first. Refusing and telling the
        // operator to do it by hand made every upgrade fail for anyone who did
        // not already know the service name — and this installer is aimed at
        // people who do not run services for a living. Stop it here, once, and
        // put it back at the end exactly as it was found.
        //
        // Deliberately before the first `create_dir`: the guard that produced
        // "refusing to replace ... without stopping it first" fires deep inside
        // the file writes, after directories and ACLs have already been
        // changed, which left a half-configured machine behind every time.
        let restart_service = if opts.dry_run {
            let running = service_running(&opts.service_name).unwrap_or(false);
            if running {
                println!(
                    "dry-run: stop service {} for the upgrade, then start it again",
                    opts.service_name
                );
            }
            false
        } else if service_running(&opts.service_name)? {
            println!(
                "service {} is running; stopping it to replace the installed files",
                opts.service_name
            );
            println!("any connected session will be disconnected");
            stop_service_and_wait(opts)?;
            true
        } else {
            false
        };
        let outcome = install_files(opts);
        // A successful install starts the service itself, at the end of
        // `install_files`. This only has to repair the failure case: leaving a
        // machine that was serving sessions with a stopped service, because an
        // unrelated later step failed, is a worse outcome than the failure.
        if restart_service && outcome.is_err() && !service_coming_up(&opts.service_name) {
            println!(
                "install failed; restarting service {} as it was found",
                opts.service_name
            );
            match start_service(opts) {
                Ok(ServiceOutcome::Running | ServiceOutcome::NotRequested) => {}
                Ok(ServiceOutcome::NotRunning(failure)) => println!(
                    "warning: {} did not come back after the failed install ({failure})",
                    opts.service_name
                ),
                Err(error) => {
                    println!("warning: could not restart {}: {error}", opts.service_name);
                }
            }
        }
        outcome
    }

    fn install_files(opts: &Options) -> Result<(), String> {
        // Elevation and argument checks already passed in `windows_main`.
        crate::secure_fs::refuse_network_location("--prefix", &opts.prefix)?;
        crate::secure_fs::refuse_network_location("--programdata", &opts.programdata)?;
        let mut transaction = InstallTransaction::new();
        transaction
            .apply(InstallEvent::PreflightPassed)
            .map_err(|error| format!("installer transaction: {error}"))?;
        let logs = opts.programdata.join("logs");
        let sessions = logs.join("sessions");
        let runtime = opts.programdata.join("runtime");
        let tls = opts.programdata.join("tls");
        let rollback = opts.programdata.join("rollback");
        // Crash-recovery journals (time zone, display) live here. Nothing
        // created it, so time-zone redirection failed on every session.
        let recovery = opts.programdata.join("recovery");
        // The Arcen root carries a protected DACL with exactly two entries,
        // SYSTEM and Administrators. Sub-directories the session agent must
        // write, such as runtime, carry their own explicit grant and remain
        // reachable because Windows gives Everyone bypass-traverse-checking by
        // default. Each is created with its DACL, or accepted only when it
        // belongs to SYSTEM or Administrators, and never through a link.
        // Every folder secured here, and those above it, stay held until
        // the payloads are written and registered, and are judged again
        // before each is written (`recheck`).
        let mut held = Vec::new();
        for dir in [&opts.programdata, &logs, &sessions, &rollback, &recovery] {
            held.push(secure_directory(
                opts,
                dir,
                AclClass::SecretDirectory,
                Place::Data,
            )?);
        }
        // The install prefix holds arcen-pier.exe and, below,
        // arcen_credential_provider.dll — the DLL registered under
        // HKLM\...\Credential Providers and loaded by LogonUI as SYSTEM.
        //
        // Both files already get a protected DACL of their own when written.
        // That is not sufficient on its own: FILE_DELETE_CHILD on the
        // *directory* lets a caller delete and replace a file regardless of the
        // file's ACL. With a default --prefix under Program Files the inherited
        // ACL happens to be safe, but --prefix is operator-supplied, and a
        // directory created fresh under, say, C:\ inherits the root's
        // inherit-only "Authenticated Users: Modify" ACE. On such a deployment
        // any local user could swap the DLL and get SYSTEM code execution on
        // the secure desktop at the next lock screen.
        //
        // AclClass::PublicDirectory and its helper existed and were unit-tested
        // but were called from nowhere, so the protection was designed and then
        // never applied.
        held.push(secure_directory(
            opts,
            &opts.prefix,
            AclClass::PublicDirectory,
            Place::Program,
        )?);
        // Only now, with the prefix and every folder above it held, is
        // anything in it read or removed.
        remove_set_aside_credential_providers(opts);
        // The per-session agent writes the display-recovery journal here under
        // the user's unelevated token. Treating it as secret made every session
        // fail with "create display recovery journal ...: Access is denied".
        held.push(secure_directory(
            opts,
            &runtime,
            AclClass::AgentWritableDirectory,
            Place::Data,
        )?);
        held.push(secure_directory(
            opts,
            &tls,
            AclClass::SecretDirectory,
            Place::Data,
        )?);
        let pier_path = opts.prefix.join("arcen-pier.exe");
        recheck(&held)?;
        atomic_write(opts, &pier_path, PIER_BYTES, true)?;
        let config = opts.programdata.join("pier.json");
        // A preview reads nothing below the data directory (see `Payload`).
        let kept_config = !opts.dry_run && config.exists();
        recheck(&held)?;
        if kept_config {
            println!("keeping existing config: {}", config.display());
            migrate_existing_config(opts, &config)?;
        } else {
            atomic_write(opts, &config, DEFAULT_CONFIG.as_bytes(), false)?;
            detail!(
                "wrote the packaged default config; multi-monitor selection is resolved at Pier startup"
            );
        }
        apply_secret_file_acl(opts, &config)?;
        recheck(&held)?;
        ensure_tls(opts, &tls)?;
        verify_acl(opts, &tls.join("host.key"), AclClass::SecretFile)?;
        if kept_config {
            // A kept config is not necessarily a config this binary can read.
            // The QUIC migration only rewrites transport keys, so a file
            // written before a later field was added still parses as invalid,
            // and nothing noticed until the service failed to start long after
            // the install reported success.
            //
            // Deliberately after `ensure_tls`. `validate-config --schema-only`
            // loads the TLS material before it honours the flag, so running it
            // first judged a perfectly good config unreadable whenever the
            // certificate, the key, or that key's ACL needed the repair
            // `ensure_tls` was about to perform anyway.
            validate_kept_config(opts, &pier_path, &config)?;
        }
        recheck(&held)?;
        atomic_write(opts, &opts.prefix.join(CP_DLL), CP_BYTES, true)?;
        recheck(&held)?;
        atomic_write(
            opts,
            &opts.programdata.join("pier-administration.md"),
            ADMIN_GUIDE.as_bytes(),
            false,
        )?;
        for (name, text) in LEGAL_FILES {
            recheck(&held)?;
            atomic_write(opts, &opts.programdata.join(name), text.as_bytes(), false)?;
        }
        let eventlog_script = opts.programdata.join(EVENTLOG_SOURCE_SCRIPT_NAME);
        recheck(&held)?;
        atomic_write(
            opts,
            &eventlog_script,
            EVENTLOG_SOURCE_SCRIPT.as_bytes(),
            false,
        )?;
        if let Err(error) = register_eventlog_source(opts, &eventlog_script) {
            eprintln!(
                "warning: ArcenPier Event Log source registration failed; \
                 file logging remains active: {error}"
            );
        }
        transaction
            .apply(InstallEvent::PayloadStaged)
            .map_err(|error| format!("installer transaction: {error}"))?;
        recheck(&held)?;
        register_service(opts, &config)?;
        register_credential_provider(opts)?;
        open_firewall(opts);
        recheck(&held)?;
        if let Err(error) = install_usbip_win2(opts) {
            eprintln!(
                "warning: usbip-win2 was not installed, so this Pier forwards no USB \
                 device; the rest of the install goes on: {error}"
            );
        }
        let outcome = start_service(opts)?;
        if !opts.dry_run && !opts.staging() {
            println!();
            println!(
                "Restart Windows once before the first remote sign-in: the sign-in screen \
                 picks up Arcen's credential provider only when it starts."
            );
            println!(
                "Administration guide: {}",
                opts.programdata.join("pier-administration.md").display()
            );
        }
        // Held until the payloads are written and registered.
        drop(held);
        finish_install(transaction, &outcome, &opts.service_name)
    }

    /// Judges every held folder again before something is written into one.
    fn recheck(held: &[crate::secure_fs::ChainHold]) -> Result<(), String> {
        held.iter()
            .try_for_each(crate::secure_fs::ChainHold::recheck)
    }

    /// Proves the kept configuration is one this binary can actually read.
    ///
    /// A config is only preserved because an operator may have tuned it, so an
    /// unreadable one is moved aside and replaced rather than silently kept:
    /// the previous behaviour reported a successful install and then produced a
    /// service that could not start, with the reason visible only in a log.
    ///
    /// `--schema-only` is deliberate. A full validation also resolves the
    /// display adapter, which legitimately finds nothing when this runs without
    /// an attached desktop, and that must not be mistaken for a bad config.
    fn validate_kept_config(opts: &Options, pier: &Path, config: &Path) -> Result<(), String> {
        if opts.dry_run {
            println!("dry-run: would validate {}", config.display());
            return Ok(());
        }
        let output = Command::new(pier)
            .args(["validate-config", "--schema-only", "--config"])
            .arg(config)
            .output()
            .map_err(|error| format!("validate {}: {error}", config.display()))?;
        if output.status.success() {
            return Ok(());
        }
        let reason = String::from_utf8_lossy(&output.stderr);
        let reason = reason
            .lines()
            .find(|line| line.contains("config validation failed") || line.contains("error:"))
            .unwrap_or_else(|| reason.lines().next().unwrap_or("unreadable"))
            .trim();

        // `validate-config` checks TLS before it honours `--schema-only`, so a
        // broken certificate or key fails a config that is in fact perfectly
        // readable. `ensure_tls` has already run and kept whatever material was
        // there, which is correct for operator-supplied certificates, so the
        // answer here is to name the real fault rather than destroy a good
        // config on its behalf.
        if is_tls_failure(reason) {
            println!("existing config was kept; the TLS material is what this build rejects:");
            println!("  {reason}");
            println!(
                "  the service will not start until it is fixed. Replace the pair with \
                 --force (optionally with --extra-san), or install a matching \
                 certificate and key in {}.",
                config.parent().map_or_else(
                    || "the TLS directory".to_string(),
                    |dir| dir.join("tls").display().to_string()
                )
            );
            return Ok(());
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let preserved = config.with_extension(format!("json.unreadable-{stamp}"));
        fs::rename(config, &preserved)
            .map_err(|error| format!("preserve {}: {error}", config.display()))?;
        println!("existing config cannot be read by this build: {reason}");
        println!("preserved it as {}", preserved.display());

        atomic_write(opts, config, DEFAULT_CONFIG.as_bytes(), false)?;
        println!("wrote a fresh default config: {}", config.display());
        detail!(
            "wrote the packaged default config; multi-monitor selection is resolved at Pier startup"
        );
        println!("re-apply any settings you had customised, using the preserved copy.");
        Ok(())
    }

    fn migrate_existing_config(opts: &Options, path: &Path) -> Result<(), String> {
        let original =
            fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
        let Some(migrated) = crate::quic_config_migration::migrate_quic_product_config(&original)?
        else {
            return Ok(());
        };
        atomic_write(opts, path, &migrated, false)?;
        println!("migrated {} to QUIC/UDP 18444 and TLS 1.3", path.display());
        Ok(())
    }

    /// Open the Pier's listening port. Best effort: an unrecognised or absent
    /// firewall is not an install failure, but the operator is told.
    const FIREWALL_RULE: &str = "Arcen Pier QUIC 18444";

    /// Deletes every inbound rule with this name; netsh reports "No rules
    /// match" when there is none, which is not an error here.
    fn delete_firewall_rule(name: &str) {
        let _ = Command::new("netsh")
            .args(["advfirewall", "firewall", "delete", "rule"])
            .arg(format!("name={name}"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }

    fn open_firewall(opts: &Options) {
        if opts.dry_run || opts.staging() {
            return;
        }
        delete_firewall_rule("Arcen Pier 18443");
        // netsh adds a new rule on every call, so an upgrade or repair that
        // only added one left a duplicate per run.
        delete_firewall_rule(FIREWALL_RULE);
        let status = Command::new("netsh")
            .args([
                "advfirewall",
                "firewall",
                "add",
                "rule",
                &format!("name={FIREWALL_RULE}"),
                "dir=in",
                "action=allow",
                "protocol=UDP",
                "localport=18444",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if matches!(status, Ok(status) if status.success()) {
            println!("firewall: opened 18444/udp");
        } else {
            println!("warning: could not open 18444/udp automatically; open it manually");
        }
    }

    /// Bring the service up after installation, and report what the service
    /// control manager says came of it.
    ///
    /// The service is waited for while it reports progress (a rising
    /// checkpoint within its own wait hint), up to the shared ceiling. A
    /// fixed 30 s poll reported a Pier still starting as a failed install,
    /// while it was running a few seconds later. Pending, stalled, stopped
    /// and unreadable are all reported as not running, by name.
    fn start_service(opts: &Options) -> Result<ServiceOutcome, String> {
        if opts.dry_run || opts.staging() {
            println!("staging or dry-run: service not started");
            return Ok(ServiceOutcome::NotRequested);
        }
        let failed = |failure: ServiceStartFailure| {
            match failure.standing() {
                ServiceStartStanding::Failed => {
                    println!("service: registered; its start failed ({failure})");
                }
                ServiceStartStanding::StillStarting => {
                    println!("service: registered; {failure}, not yet proven to run");
                }
                ServiceStartStanding::Unknown => {
                    println!("service: registered; its state is not known ({failure})");
                }
            }
            Ok(ServiceOutcome::NotRunning(failure))
        };
        let service = match crate::scm_state::native::Service::open(&opts.service_name) {
            Ok(service) => service,
            Err(error) => return failed(ServiceStartFailure::Unreadable(error)),
        };
        let started = std::time::Instant::now();
        if let Err(error) = service.start() {
            return failed(ServiceStartFailure::Refused(error));
        }
        let mut watch = ServiceStartWatch::new(ServiceStartPolicy::DEFAULT);
        let mut told_still_starting = false;
        loop {
            match watch.observe(started.elapsed(), service.query()) {
                ServiceStartVerdict::Wait(pause) => {
                    if !told_still_starting && started.elapsed() >= STILL_STARTING_NOTICE {
                        told_still_starting = true;
                        println!("service: still starting; waiting while it reports progress");
                    }
                    std::thread::sleep(pause);
                }
                ServiceStartVerdict::Running => {
                    println!("service: registered and running");
                    return Ok(ServiceOutcome::Running);
                }
                ServiceStartVerdict::Failed(failure) => return failed(failure),
            }
        }
    }

    /// Whether the service is starting or running already, so a failed
    /// install that ended while it was still coming up does not start it
    /// again and wait a second time.
    fn service_coming_up(name: &str) -> bool {
        crate::scm_state::native::Service::open(name).is_ok_and(|service| {
            matches!(
                service.query(),
                ServiceStatusReading::Starting { .. } | ServiceStatusReading::Running { .. }
            )
        })
    }

    /// When a slow start is first mentioned in the transcript.
    const STILL_STARTING_NOTICE: std::time::Duration = std::time::Duration::from_secs(10);

    /// Stop the service and wait for it to actually be gone.
    ///
    /// `sc.exe delete` only marks a service for deletion; a running process
    /// keeps its executable locked, so removing the files afterwards fails with
    /// "Access is denied" and leaves a half-uninstalled machine.
    fn stop_service_and_wait(opts: &Options) -> Result<(), String> {
        if opts.dry_run {
            println!("dry-run: would stop {}", opts.service_name);
            return Ok(());
        }
        let query = |name: &str| {
            Command::new("sc.exe")
                .arg("query")
                .arg(name)
                .output()
                .ok()
                .and_then(|output| parse_state(&String::from_utf8_lossy(&output.stdout)))
        };
        // A service that is still starting refuses a stop request (1052) and
        // does not read as RUNNING, so stopping it straight away deleted a
        // service whose binary was still in use. Wait out the start first,
        // for as long as the SCM itself allows a start to take.
        let mut state = query(&opts.service_name);
        for _ in 0..60 {
            if !state.is_some_and(ScmState::is_transitional) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            state = query(&opts.service_name);
        }
        if matches!(state, None | Some(ScmState::Stopped)) {
            return Ok(());
        }
        let _ = Command::new("sc.exe")
            .arg("stop")
            .arg(&opts.service_name)
            .stdout(std::process::Stdio::null())
            .status();
        for _ in 0..60 {
            state = query(&opts.service_name);
            if matches!(state, None | Some(ScmState::Stopped)) {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        Err(format!(
            "{} did not stop within 30 seconds (state: {state:?}); stop it and retry",
            opts.service_name
        ))
    }

    fn uninstall(opts: &Options) -> Result<(), String> {
        // Uninstall must tolerate any partial prior state. A previous run that
        // stopped halfway leaves the service already deleted, and treating
        // "service does not exist" as fatal aborts before the files are
        // removed, so retrying can never converge.
        if opts.dry_run || service_exists(&opts.service_name)? {
            stop_service_and_wait(opts)?;
            if opts.dry_run {
                println!("dry-run: sc.exe delete {}", opts.service_name);
            } else {
                let output = Command::new("sc.exe")
                    .arg("delete")
                    .arg(&opts.service_name)
                    .output()
                    .map_err(|error| format!("sc.exe delete: {error}"))?;
                let text = String::from_utf8_lossy(&output.stdout);
                if output.status.success() {
                    println!("service {} deleted", opts.service_name);
                } else if text.contains("1060") {
                    println!("service {} was already absent", opts.service_name);
                } else {
                    return Err(format!(
                        "sc.exe delete {} failed: {}",
                        opts.service_name,
                        text.trim()
                    ));
                }
            }
        } else {
            println!("service {} is not registered", opts.service_name);
        }
        if let Err(error) = unregister_eventlog_source(opts) {
            eprintln!(
                "warning: ArcenPier Event Log source removal failed; preserving the registry \
                 entry and continuing uninstall: {error}"
            );
        }
        if let Err(error) = uninstall_usbip_win2(opts) {
            eprintln!("warning: usbip-win2 was not removed; continuing uninstall: {error}");
        }
        if !opts.staging() || opts.force {
            unregister_credential_provider(opts)?;
        } else {
            println!("staging mode: skipped live Credential Provider registry removal");
        }
        if opts.dry_run {
            println!("dry-run: would delete firewall rule {FIREWALL_RULE}");
        } else if !opts.staging() {
            delete_firewall_rule(FIREWALL_RULE);
            println!("firewall: closed 18444/udp ({FIREWALL_RULE})");
        }
        remove_file(opts, &opts.prefix.join("arcen-pier.exe"))?;
        // LogonUI can pin the Credential Provider DLL until the next reboot.
        // That is worth reporting, but it must not cancel the purge: aborting
        // here left ProgramData intact after an explicit --purge, so a stale
        // configuration survived and broke the following install, while the
        // operator had every reason to believe the machine was now clean.
        let credential_provider = remove_credential_provider_file(opts, &opts.prefix.join(CP_DLL));
        if credential_provider.is_ok() {
            if opts.purge {
                remove_installer_leftovers(opts)?;
            }
            remove_prefix_if_empty(opts)?;
        }
        if opts.purge {
            preserve_config_before_purge(opts)?;
            purge_programdata(opts)?;
        }
        credential_provider
    }

    /// What other Arcen products keep in `%ProgramData%\Arcen`: the Windows
    /// Deck's USB component (its state and prepared packages in `USB`, and
    /// the leftover list its uninstall writes beside it). `--purge` removes
    /// the Pier's state, never theirs.
    const OTHER_PRODUCTS_PROGRAMDATA: [&str; 2] = ["USB", "usb-component-uninstall.txt"];

    /// Deletes the Pier's state under ProgramData, and the directory itself
    /// once nothing else is left in it.
    fn purge_programdata(opts: &Options) -> Result<(), String> {
        if opts.dry_run {
            println!("dry-run: purge {}", opts.programdata.display());
            return Ok(());
        }
        let entries = match fs::read_dir(&opts.programdata) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("read {}: {error}", opts.programdata.display())),
        };
        let mut kept = false;
        for entry in entries {
            let entry = entry.map_err(|e| format!("read {}: {e}", opts.programdata.display()))?;
            let name = entry.file_name();
            let other_product = OTHER_PRODUCTS_PROGRAMDATA
                .iter()
                .any(|other| name.to_string_lossy().eq_ignore_ascii_case(other));
            if other_product {
                println!(
                    "purge: kept {} (another Arcen product)",
                    entry.path().display()
                );
                kept = true;
                continue;
            }
            let path = entry.path();
            let directory = entry
                .file_type()
                .map_err(|e| format!("inspect {}: {e}", path.display()))?
                .is_dir();
            if directory {
                remove_dir_all(opts, &path)?;
            } else {
                remove_file(opts, &path)?;
            }
        }
        if !kept {
            remove_dir_all(opts, &opts.programdata)?;
        }
        Ok(())
    }

    /// Copy `pier.json` clear of the tree `--purge` is about to delete.
    ///
    /// The configuration is the one thing on a Pier the installer must not
    /// reconstruct. GPU exclusions, monitor layout and transport tuning are
    /// site facts, not product defaults.
    ///
    /// The copy lands beside the purged directory rather than inside it, and
    /// purge still proceeds if it cannot be made: refusing to clean a machine
    /// because a backup failed is worse than the lost file.
    fn preserve_config_before_purge(opts: &Options) -> Result<(), String> {
        let config = opts.programdata.join("pier.json");
        let Some(parent) = opts.programdata.parent() else {
            return Ok(());
        };
        if opts.dry_run {
            println!(
                "dry-run: preserve {}, if present, beside {}",
                config.display(),
                parent.display()
            );
            return Ok(());
        }
        if !config.exists() {
            return Ok(());
        }
        let backup = parent.join(format!("arcen-pier.json.purged-{}", timestamp()));
        match fs::copy(&config, &backup) {
            Ok(_) => println!("preserved config before purge: {}", backup.display()),
            Err(e) => println!(
                "warning: could not preserve {} before purge: {e}",
                config.display()
            ),
        }
        Ok(())
    }

    /// Remove the copies the installer itself made in the prefix.
    ///
    /// Upgrades leave `arcen-pier.exe.rollback-<stamp>` and `arcen-pier.exe.new`
    /// beside the binary. Uninstall removed only `arcen-pier.exe`, so
    /// `remove_dir_if_empty` then quietly did nothing and a purged machine kept
    /// a prefix full of old product binaries — on a lab host, seven of them.
    /// An operator who ran `--purge` had every reason to believe the prefix was
    /// gone.
    ///
    /// Only files this installer creates are matched. Anything else in the
    /// prefix was put there by someone else and is left alone, which is also why
    /// the directory removal stays conditional on the prefix then being empty.
    fn remove_installer_leftovers(opts: &Options) -> Result<(), String> {
        if opts.dry_run {
            println!(
                "dry-run: remove the copies the installer made in {}",
                opts.prefix.display()
            );
            return Ok(());
        }
        let entries = match fs::read_dir(&opts.prefix) {
            Ok(entries) => entries,
            // Already gone is the desired end state.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("read {}: {error}", opts.prefix.display())),
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let ours = name.starts_with("arcen-pier.exe.")
                || name.starts_with("arcen_credential_provider.dll.");
            if ours {
                remove_file(opts, &entry.path())?;
            }
        }
        Ok(())
    }

    fn atomic_write(
        opts: &Options,
        path: &Path,
        bytes: &[u8],
        executable: bool,
    ) -> Result<Payload, String> {
        atomic_write_with_acl(opts, path, bytes, executable, AclClass::PublicFile)
    }

    /// What a payload write did.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Payload {
        /// The file already held these bytes; its ACL was applied.
        Unchanged,
        /// The file was written and its ACL applied.
        Written,
        /// A dry run: planned, with nothing below the install directory
        /// read, since a preview never walks and holds it.
        Previewed,
    }

    fn atomic_write_with_acl(
        opts: &Options,
        path: &Path,
        bytes: &[u8],
        executable: bool,
        acl_class: AclClass,
    ) -> Result<Payload, String> {
        // First, before anything is read: a preview does not walk and hold
        // the install directory, so nothing below it may be looked up (a
        // link there would be followed).
        if opts.dry_run {
            println!(
                "dry-run: write {} bytes to {} unless it already holds them, then apply the {} ACL",
                bytes.len(),
                path.display(),
                acl_class.label()
            );
            return Ok(Payload::Previewed);
        }
        // Skipping an identical file is an optimisation, so failing to read it
        // must not fail the install. A file with an empty DACL cannot be read
        // by anyone, including Administrators, and that is a state this
        // installer can leave behind if it is interrupted while applying an
        // ACL. Treating the read as fatal made that state unrecoverable: every
        // retry, with or without --force, died on
        //     read ...\tls\host.crt: Access is denied. (os error 5)
        // before reaching the code that would overwrite the file and repair the
        // ACL. A file that cannot be read is simply not known to be identical,
        // so fall through to the rewrite that was going to happen anyway.
        //
        // Identical bytes do not imply an up-to-date ACL. ACL policy can change
        // between releases, and verifying without applying made an otherwise
        // repairable upgrade fail on the unchanged Credential Provider DLL.
        if path.exists() && fs::read(path).is_ok_and(|existing| existing == bytes) {
            detail!("unchanged: {}", path.display());
            return apply_acl(opts, path, acl_class).map(|()| Payload::Unchanged);
        }
        if executable && service_running(&opts.service_name)? {
            return Err(format!(
                "service {} is running; refusing to replace {} without stopping it first",
                opts.service_name,
                path.display()
            ));
        }
        let parent = path
            .parent()
            .ok_or_else(|| format!("{} has no parent", path.display()))?;
        // A folder made here would inherit its parent's ACL; every folder a
        // payload goes into is made and secured first (`secure_directory`).
        if !parent.is_dir() {
            return Err(format!(
                "refusing to write {}: {} does not exist, and a payload never makes its own \
                 folder",
                path.display(),
                parent.display()
            ));
        }
        let tmp = parent.join(format!(
            ".{}.new-{}",
            path.file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("payload"),
            std::process::id()
        ));
        {
            let mut file =
                fs::File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
            file.write_all(bytes)
                .map_err(|e| format!("write {}: {e}", tmp.display()))?;
            file.sync_all()
                .map_err(|e| format!("sync {}: {e}", tmp.display()))?;
        }
        if path.exists() {
            let backup = opts.programdata.join("rollback").join(format!(
                "{}.pre-{}",
                path.file_name()
                    .and_then(OsStr::to_str)
                    .unwrap_or("payload"),
                timestamp()
            ));
            let rollback = backup.parent().expect("rollback parent");
            if !rollback.is_dir() {
                return Err(format!(
                    "refusing to move {} aside: {} does not exist",
                    path.display(),
                    rollback.display()
                ));
            }
            fs::rename(path, &backup).map_err(|e| {
                format!(
                    "move existing {} to rollback {}: {e}",
                    path.display(),
                    backup.display()
                )
            })?;
            detail!("rollback backup: {}", backup.display());
        }
        fs::rename(&tmp, path).map_err(|e| format!("publish {}: {e}", path.display()))?;
        apply_acl(opts, path, acl_class).map(|()| Payload::Written)
    }

    /// Assemble the certificate name list from discovered facts.
    ///
    /// Pure so the awkward cases can be tested without a domain controller:
    /// a workgroup machine must never be given a `host.WORKGROUP` name, and a
    /// domain machine must get both `host` and `host.domain.tld` even when only
    /// one of the discovery sources answered.
    fn assemble_names(
        short: Option<&str>,
        domain: Option<&str>,
        dns_fqdn: Option<&str>,
        ips: &[String],
    ) -> Vec<String> {
        crate::windows_subject_alt_names_from_facts(short, domain, dns_fqdn, ips)
    }

    /// Names and addresses this host will actually be reached by.
    ///
    /// A certificate for `localhost` and `arcen-pier.local` alone is useless:
    /// a Deck connecting to `192.168.1.20` is told
    ///     certificate not valid for name "192.168.1.20";
    ///     certificate is only valid for DnsName("localhost") or
    ///     DnsName("arcen-pier.local")
    /// and cannot connect at all. The session probe missed this for weeks
    /// because it disables certificate verification; the real client does not.
    ///
    /// Both the short name and the fully qualified name must appear, because
    /// either is a reasonable thing to type. Discovery therefore asks several
    /// independent sources and unions the answers rather than trusting one:
    /// `USERDNSDOMAIN` was tried first and is empty when the installer runs
    /// elevated without a domain user token, which is the normal case, so a
    /// domain-joined host got a certificate with no FQDN in it and refused
    /// `host.domain.tld` with a hostname mismatch.
    ///
    /// rcgen classifies each entry itself, so an address string becomes an IP
    /// SAN and a name becomes a DNS SAN.
    fn subject_alt_names() -> Vec<String> {
        let mut short = std::env::var("COMPUTERNAME").ok();
        let mut domain = None;
        let mut dns_fqdn = None;
        let mut ips: Vec<String> = vec!["127.0.0.1".to_string()];

        // One call, structured output. Every field is queried from an API whose
        // property names are English regardless of display language, unlike
        // parsing `ipconfig`.
        if let Ok(output) = powershell_command(
            "$cs = Get-CimInstance Win32_ComputerSystem; \
                 'NAME=' + $cs.Name; \
                 if ($cs.PartOfDomain) { 'DOMAIN=' + $cs.Domain }; \
                 try { 'FQDN=' + [System.Net.Dns]::GetHostEntry($env:COMPUTERNAME).HostName } catch {}; \
                 Get-NetIPAddress -AddressFamily IPv4 | ForEach-Object { 'IP=' + $_.IPAddress }",
        )
        .output()
        {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let line = line.trim();
                if let Some(value) = line.strip_prefix("NAME=") {
                    if !value.is_empty() {
                        short = Some(value.to_string());
                    }
                } else if let Some(value) = line.strip_prefix("DOMAIN=") {
                    if !value.is_empty() {
                        domain = Some(value.to_string());
                    }
                } else if let Some(value) = line.strip_prefix("FQDN=") {
                    if !value.is_empty() {
                        dns_fqdn = Some(value.to_string());
                    }
                } else if let Some(value) = line.strip_prefix("IP=") {
                    // Link-local addresses are not reachable identities.
                    if value.parse::<std::net::Ipv4Addr>().is_ok()
                        && !value.starts_with("169.254.")
                        && !ips.contains(&value.to_string())
                    {
                        ips.push(value.to_string());
                    }
                }
            }
        }

        assemble_names(
            short.as_deref(),
            domain.as_deref(),
            dns_fqdn.as_deref(),
            &ips,
        )
    }

    /// The certificate (and, for a new key, the key) this install publishes.
    ///
    /// What to issue is shared with every Pier: the profile, the names a
    /// renewal keeps (every name the existing certificate covers, then
    /// `names`), and the key. A renewal or adoption reissues over the key on
    /// disk, SEC1 or PKCS #8, without rewriting it, so every SPKI-pinned Deck
    /// keeps trusting the host; generating unconditionally would silently
    /// break them at the moment the host renewed itself. Separate from
    /// `ensure_tls` so it can be tested without the file system or ACLs.
    fn issue_tls(
        action: ProvisioningAction,
        names: &[String],
        existing_certificate: Option<&[u8]>,
        existing_key: Option<&[u8]>,
        now_epoch_secs: u64,
    ) -> Result<IssuedMaterial, String> {
        let profile =
            IssuanceProfile::for_action(action, names, existing_certificate, now_epoch_secs)
                .map_err(|error| format!("TLS certificate profile: {error}"))?;
        if IssuanceProfile::preserves_key(action) {
            let key = existing_key
                .ok_or_else(|| "the existing TLS key is missing".to_string())
                .and_then(|pem| {
                    HostKey::from_pem(pem)
                        .map_err(|error| format!("reuse existing TLS key: {error}"))
                })?;
            issue(&profile, IssuerKey::Existing(&key))
        } else {
            issue(&profile, IssuerKey::Generate)
        }
        .map_err(|error| format!("issue TLS certificate: {error}"))
    }

    /// Reads the TLS directory into the shared provisioning input.
    ///
    /// The decision itself belongs to `arcen_transport::cert_provisioning`, so
    /// Windows, Linux and macOS answer create/keep/renew/rekey/adopt
    /// identically rather than each installer inventing its own rules.
    fn inspect_tls(tls: &Path) -> Result<MaterialState, String> {
        let now = u64::try_from(OffsetDateTime::now_utc().unix_timestamp()).unwrap_or(0);
        let machine_sans = subject_alt_names();
        cert_store::inspect(
            &MaterialPaths::in_directory(tls),
            now,
            InspectContext {
                stale_staging_present: MaterialPaths::in_directory(tls)
                    .managed()
                    .iter()
                    .any(|path| tls_staging(path).exists()),
                machine_sans: Some(&machine_sans),
            },
        )
        .map_err(|error| {
            format!(
                "read {}: {error}",
                tls.join(cert_store::CERTIFICATE_FILE).display()
            )
        })
    }

    /// Creates `dir` with the DACL of `class` from the start, or accepts an
    /// existing one only when it belongs to SYSTEM or Administrators, then
    /// applies the class's ACL. No component of the path may be a reparse
    /// point, before or after it is created: an ACL applied through a
    /// junction would protect someone else's folder, and a key written there
    /// would be theirs to read.
    fn secure_directory(
        opts: &Options,
        dir: &Path,
        class: AclClass,
        place: Place,
    ) -> Result<crate::secure_fs::ChainHold, String> {
        secure_directory_in(opts, dir, class, Chain::Installer(place))
    }

    /// What a refused directory is, for the other way out its message names.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Place {
        /// `--prefix`: binaries.
        Program,
        /// `--programdata` and below: configuration, logs, TLS.
        Data,
    }

    impl Place {
        const fn instead(self) -> &'static str {
            match self {
                Self::Program => r"such as a new folder under C:\Program Files",
                Self::Data => r"such as the default --programdata C:\ProgramData\Arcen",
            }
        }
    }

    /// Whose the folders above a directory the installer restricts are.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Chain {
        /// Above the install prefix or Arcen's `ProgramData`: a folder the
        /// installer makes is administrator-only from its creation, and
        /// one a non-administrator could replace is refused
        /// ([`crate::secure_fs::walk_to`]): otherwise its holder
        /// could swap in a folder of their own, and the service, running
        /// as SYSTEM, would load what they put there.
        Installer(Place),
        /// Above an operator's own `--tls-only` directory: theirs, made if
        /// missing and never changed or refused; one a non-administrator
        /// could replace is named in a warning.
        Operator,
    }

    fn secure_directory_in(
        opts: &Options,
        dir: &Path,
        class: AclClass,
        chain: Chain,
    ) -> Result<crate::secure_fs::ChainHold, String> {
        crate::secure_fs::refuse_network_location(
            match chain {
                Chain::Installer(Place::Program) => "--prefix",
                Chain::Installer(Place::Data) | Chain::Operator => "--programdata",
            },
            dir,
        )?;
        if opts.dry_run {
            println!(
                "dry-run: create or check {} {} and the folders above it",
                class.label(),
                dir.display()
            );
            return Ok(crate::secure_fs::ChainHold::default());
        }
        // One walk from the volume root, each folder opened (or made)
        // relative to the one above it, never following a link, every one
        // held until the caller drops the hold.
        let option = match chain {
            Chain::Installer(Place::Program) => "--prefix",
            Chain::Installer(Place::Data) | Chain::Operator => "--programdata",
        };
        let above = match chain {
            Chain::Installer(place) => crate::secure_fs::Above::Installer {
                sddl: AclClass::PublicDirectory.sddl(),
                instead: place.instead(),
            },
            Chain::Operator => crate::secure_fs::Above::Operator,
        };
        let (mut hold, warning) = crate::secure_fs::walk_to(option, dir, above, true)?;
        if let Some(warning) = warning {
            println!(
                "warning: {warning}. The TLS directory {} is restricted all the same; keep the \
                 folders above it administrator-only",
                dir.display()
            );
        }
        hold.open_own(dir, class)?;
        // Verified through the held handles, never by path: an empty
        // directory turned into a junction meanwhile is refused, not read.
        hold.recheck()?;
        Ok(hold)
    }

    /// Provisions only the TLS material: the restricted `ProgramData` and TLS
    /// directories, then [`ensure_tls`]. The service is not touched; a
    /// running Pier serves a change after `sc.exe control ArcenPier 202`.
    fn install_tls_only(opts: &Options) -> Result<(), String> {
        crate::secure_fs::refuse_network_location("--programdata", &opts.programdata)?;
        let tls = opts.programdata.join("tls");
        let restricted = tls_only_restricted_dirs(opts);
        // An operator's own folder above `tls` is made, if missing, by the
        // walk to `tls` (`Chain::Operator`): with its parent's ACL, never
        // re-permissioned, never through a link.
        let chain = if restricted.contains(&opts.programdata) {
            Chain::Installer(Place::Data)
        } else {
            Chain::Operator
        };
        // Held until the material is written.
        let mut held = Vec::new();
        for dir in restricted {
            held.push(secure_directory_in(
                opts,
                &dir,
                AclClass::SecretDirectory,
                chain,
            )?);
        }
        recheck(&held)?;
        ensure_tls(opts, &tls)?;
        verify_acl(opts, &tls.join("host.key"), AclClass::SecretFile)?;
        if !opts.dry_run {
            // Read while `tls` and every folder above it are still held,
            // and only from `tls` itself: never through a link.
            recheck(&held)?;
            let canonical = canonical_tls_directory(&tls)?;
            let paths = MaterialPaths::in_directory(&tls);
            for path in [&paths.certificate_pin, &paths.spki_pin] {
                if let Ok(text) = crate::secure_fs::read_in_directory(path, &canonical) {
                    println!("{}: {}", path.display(), text.trim_end());
                }
            }
            println!(
                "Reload a running Pier to serve it: sc.exe control {} 202",
                opts.service_name
            );
        }
        drop(held);
        Ok(())
    }

    /// The directories `--tls-only` restricts. The parent of an operator's
    /// own TLS directory (`new-host-cert.ps1 -OutputRoot D:\certs\tls`) is
    /// theirs and keeps its ACL; only Arcen's own `ProgramData` root is locked
    /// down with it.
    fn tls_only_restricted_dirs(opts: &Options) -> Vec<PathBuf> {
        let tls = opts.programdata.join("tls");
        if opts.programdata == default_programdata() {
            vec![opts.programdata.clone(), tls]
        } else {
            vec![tls]
        }
    }

    /// The earlier PowerShell helper journalled differently and may have
    /// moved the pinned pair aside; judging the directory then would make a
    /// new key. An operator restores it by hand first.
    fn refuse_legacy_helper_journal(tls: &Path) -> Result<(), String> {
        let legacy = tls.join(LEGACY_HELPER_JOURNAL);
        if legacy.exists() {
            return Err(format!(
                "{} records an interrupted run of the earlier new-host-cert.ps1; restore \
                 host.key and host.crt from the .backup files it names, delete it, and \
                 re-run",
                legacy.display()
            ));
        }
        Ok(())
    }

    /// `--force` means "replace the key too", which is what lets an operator
    /// change the names the certificate covers after installation. Without
    /// it, existing material is kept or renewed, never silently replaced.
    fn tls_request(opts: &Options) -> ProvisioningRequest {
        if opts.force {
            ProvisioningRequest::Rekey
        } else if opts.adopt_legacy {
            ProvisioningRequest::AdoptLegacy
        } else if opts.renew {
            ProvisioningRequest::Renew
        } else {
            ProvisioningRequest::Ensure
        }
    }

    /// What a preview of [`ensure_tls`] says it would do: the requested
    /// operation, described without looking in `tls` (a preview does not
    /// walk and hold it).
    fn tls_preview(opts: &Options, tls: &Path) -> String {
        match tls_request(opts) {
            ProvisioningRequest::Rekey => format!(
                "dry-run: would replace the TLS key in {} if installer-owned material exists, \
                 which invalidates every paired Deck's pin; otherwise refused",
                tls.display()
            ),
            _ => format!(
                "dry-run: create, keep or renew the TLS material in {}",
                tls.display()
            ),
        }
    }

    fn ensure_tls(opts: &Options, tls: &Path) -> Result<(), String> {
        if opts.dry_run {
            // A preview does not walk and hold `tls`, so nothing in it is read.
            println!("{}", tls_preview(opts, tls));
            return Ok(());
        }
        let cert = tls.join("host.crt");
        let key = tls.join("host.key");
        crate::secure_fs::refuse_reparse_chain(tls)?;
        // Held to the end: neither `tls` nor any folder above it can be
        // renamed or replaced while the key is written into it.
        let _directory = if opts.dry_run {
            None
        } else {
            let directory = crate::secure_fs::Pinned::directory(tls)?;
            directory.require_trusted_owner()?;
            Some(directory)
        };
        // One run at a time, from recovery to commit; a dry run reads only.
        let _lock = if opts.dry_run {
            None
        } else {
            Some(TlsLock::acquire(tls)?)
        };
        refuse_legacy_helper_journal(tls)?;
        if !opts.dry_run {
            // Finish or undo an interrupted transaction before judging what
            // is here.
            if let Some(transaction) = cert_publication::recover(&mut WindowsFiles::new(opts, tls))
                .map_err(|error| error.to_string())?
            {
                println!("recovered interrupted TLS transaction {transaction}");
            }
        }
        let state = inspect_tls(tls)?;
        let decided = plan(tls_request(opts), state).map_err(|refusal| {
            let hint = if refusal == ProvisioningRefusal::ForeignMaterial {
                format!(
                    "\n  To keep this key so paired Decks still trust the host, re-run with \
                     --adopt-legacy.\n  Only do that if {} was created by an earlier Arcen \
                     installer; otherwise move it aside and re-run to create a new one.",
                    tls.display()
                )
            } else {
                String::new()
            };
            format!("{}: {}{hint}", refusal.as_str(), refusal.guidance())
        })?;
        if decided.clear_stale_staging && !opts.dry_run {
            WindowsFiles::new(opts, tls).discard_staging()?;
        }

        match decided.action {
            ProvisioningAction::KeepExisting => {
                println!(
                    "keeping existing TLS material in {} (pass --force to replace it, \
                     for example after adding --extra-san)",
                    tls.display()
                );
                return apply_secret_file_acl(opts, &key);
            }
            ProvisioningAction::RenewPreservingKey | ProvisioningAction::AdoptAndRenew => {
                // Reissuing over the existing key keeps every pinned Deck
                // working, so it is done without a warning.
                println!("reissuing the TLS certificate in {}", tls.display());
            }
            ProvisioningAction::CreateNew | ProvisioningAction::ReplaceKeyAndCertificate => {
                if decided.invalidates_pins && (cert.exists() || key.exists()) {
                    println!(
                        "--force: replacing the TLS key and certificate in {}. \
                         Every Deck that pinned the previous certificate must re-pin.",
                        tls.display()
                    );
                }
            }
        }

        let mut names = subject_alt_names();
        // Operator-supplied names last, so a duplicate of something discovered
        // locally does not appear twice.
        for extra in &opts.extra_sans {
            if !names.iter().any(|existing| existing == extra) {
                names.push(extra.clone());
            }
        }
        let preserve_key = IssuanceProfile::preserves_key(decided.action);
        let existing_certificate = std::fs::read(&cert).ok();
        let existing_key = if preserve_key {
            Some(
                std::fs::read(&key)
                    .map_err(|e| format!("read existing TLS key {}: {e}", key.display()))?,
            )
        } else {
            None
        };
        let now = u64::try_from(OffsetDateTime::now_utc().unix_timestamp()).unwrap_or(0);
        let issued = issue_tls(
            decided.action,
            &names,
            existing_certificate.as_deref(),
            existing_key.as_deref(),
            now,
        )?;
        let covered = arcen_transport::cert_marker::subject_alt_names_from_pem(
            issued.certificate_pem.as_bytes(),
        )
        .unwrap_or_default();
        println!("TLS certificate covers: {}", covered.join(", "));
        if opts.dry_run {
            println!(
                "dry-run: publish the TLS {} in {}",
                if issued.new_key_pem.is_some() {
                    "certificate, key, pins and marker"
                } else {
                    "certificate, pins and marker over the existing key"
                },
                tls.display()
            );
            return Ok(());
        }
        // The key is untouched by a renewal; a kept key still gets the
        // secret-file ACL, since an adopted key from an older install, or one
        // restored by hand, may carry inherited access.
        publish_tls(&mut WindowsFiles::new(opts, tls), &issued, now, usize::MAX)?;
        apply_secret_file_acl(opts, &key)
    }

    /// Publishes `issued` through `files` by the shared transaction. `limit`
    /// stops after that many steps, as a crash would; production passes
    /// `usize::MAX`.
    fn publish_tls(
        files: &mut WindowsFiles<'_>,
        issued: &IssuedMaterial,
        now: u64,
        limit: usize,
    ) -> Result<(), String> {
        cert_publication::publish(
            files,
            &Publication::from(issued),
            &transaction_id(std::process::id(), now),
            limit,
        )
        .map_err(|error| error.to_string())
    }

    /// The lock file every certificate transaction holds, beside the journal.
    const LOCK_FILE: &str = ".arcen-cert.lock";

    /// The journal the earlier PowerShell helper wrote; the shared
    /// transaction cannot recover it.
    const LEGACY_HELPER_JOURNAL: &str = "host-cert.transaction.json";

    /// `%ProgramData%\Arcen`, the installer's own data root.
    fn default_programdata() -> PathBuf {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("Arcen")
    }

    /// An exclusive hold on `<tls>\.arcen-cert.lock` for the whole
    /// transaction: the file is opened without sharing, so a second
    /// installer or helper run cannot open it until this one ends.
    struct TlsLock {
        _file: fs::File,
    }

    impl TlsLock {
        fn acquire(tls: &Path) -> Result<Self, String> {
            use std::os::windows::fs::OpenOptionsExt as _;

            /// `FILE_FLAG_OPEN_REPARSE_POINT`: open a link itself, not its target.
            const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            /// `ERROR_SHARING_VIOLATION`.
            const SHARING_VIOLATION: i32 = 32;

            let path = tls.join(LOCK_FILE);
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(0)
                .custom_flags(OPEN_REPARSE_POINT)
                .open(&path)
                .map_err(|error| {
                    if error.raw_os_error() == Some(SHARING_VIOLATION) {
                        "another host-certificate transaction is active".to_owned()
                    } else {
                        format!("open {}: {error}", path.display())
                    }
                })?;
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("inspect {}: {error}", path.display()))?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(format!("unsafe TLS transaction lock {}", path.display()));
            }
            crate::secure_fs::verify_in_directory(&file, &canonical_tls_directory(tls)?)?;
            Ok(Self { _file: file })
        }
    }

    /// `tls` as an absolute path, written as given rather than resolved,
    /// once no component of it is a link; what every file opened in it is
    /// checked against.
    fn canonical_tls_directory(tls: &Path) -> Result<PathBuf, String> {
        crate::secure_fs::refuse_reparse_chain(tls)?;
        crate::secure_fs::lexical(tls)
    }

    /// Where a replacement for `target` is staged.
    fn tls_staging(target: &Path) -> PathBuf {
        let name = target
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("material");
        target.with_file_name(format!(".{name}.staging"))
    }

    /// The Windows file operations behind the shared transaction. A staged
    /// file is created with its DACL (SYSTEM and Administrators only for the
    /// key) in the call that creates it, in the directory it was meant for,
    /// and a backup is the file itself moved aside: `MoveFileEx` keeps its
    /// DACL and is atomic.
    struct WindowsFiles<'a> {
        opts: &'a Options,
        paths: MaterialPaths,
        /// The TLS directory's final path, or why it could not be proven.
        canonical: Result<PathBuf, String>,
        /// Apply the final ACL after creation; off only in tests of the
        /// transaction itself (files are still created protected).
        protect: bool,
    }

    impl<'a> WindowsFiles<'a> {
        fn new(opts: &'a Options, tls: &Path) -> Self {
            Self {
                opts,
                paths: MaterialPaths::in_directory(tls),
                canonical: canonical_tls_directory(tls),
                protect: true,
            }
        }

        fn path(&self, name: &str) -> Result<PathBuf, String> {
            arcen_transport::cert_transaction::MANAGED_FILES
                .iter()
                .position(|managed| *managed == name)
                .map(|index| self.paths.managed()[index].clone())
                .ok_or_else(|| format!("unmanaged file {name}"))
        }

        fn in_directory(&self, name: &str) -> Result<PathBuf, String> {
            let path = self.paths.directory.join(name);
            if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
                return Err(format!("refusing reparse point {}", path.display()));
            }
            Ok(path)
        }

        /// Writes the new file `path` with the DACL of `class` from creation.
        fn write_new(&self, path: &Path, bytes: &[u8], class: AclClass) -> Result<(), String> {
            let directory = self.canonical.as_ref().map_err(Clone::clone)?;
            remove_if_present(path)?;
            crate::secure_fs::write_new_protected(path, bytes, class.sddl(), directory)
        }

        fn protect(&self, path: &Path, secret: bool) -> Result<(), String> {
            if !self.protect {
                return Ok(());
            }
            apply_acl(
                self.opts,
                path,
                if secret {
                    AclClass::SecretFile
                } else {
                    AclClass::PublicFile
                },
            )
        }
    }

    fn is_regular_file(path: &Path) -> bool {
        fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
    }

    fn remove_if_present(path: &Path) -> Result<(), String> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("remove {}: {error}", path.display())),
        }
    }

    fn read_regular(path: &Path) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
        if !is_regular_file(path) {
            return Err(format!(
                "{} is missing or not a regular file",
                path.display()
            ));
        }
        fs::read(path)
            .map(zeroize::Zeroizing::new)
            .map_err(|error| format!("read {}: {error}", path.display()))
    }

    fn move_file(from: &Path, to: &Path) -> Result<(), String> {
        fs::rename(from, to)
            .map_err(|error| format!("move {} to {}: {error}", from.display(), to.display()))
    }

    impl PublicationFiles for WindowsFiles<'_> {
        type Error = String;

        fn stage(&mut self, name: &'static str, bytes: &[u8], secret: bool) -> Result<(), String> {
            let staged = tls_staging(&self.path(name)?);
            // Never readable by anyone else, even before its ACL is applied.
            let class = if secret {
                AclClass::SecretFile
            } else {
                AclClass::PublicFile
            };
            self.write_new(&staged, bytes, class)?;
            self.protect(&staged, secret)
        }

        fn read(
            &mut self,
            name: &'static str,
            slot: Slot,
        ) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
            let path = self.path(name)?;
            match slot {
                Slot::Published => read_regular(&path),
                Slot::Staged => read_regular(&tls_staging(&path)),
            }
        }

        fn exists(&mut self, name: &'static str) -> Result<bool, String> {
            Ok(is_regular_file(&self.path(name)?))
        }

        fn back_up(&mut self, name: &'static str, backup: &str) -> Result<(), String> {
            let backup = self.in_directory(backup)?;
            move_file(&self.path(name)?, &backup)
        }

        fn backup_exists(&mut self, backup: &str) -> Result<bool, String> {
            Ok(is_regular_file(&self.in_directory(backup)?))
        }

        fn publish(&mut self, name: &'static str, secret: bool) -> Result<(), String> {
            let path = self.path(name)?;
            move_file(&tls_staging(&path), &path)?;
            self.protect(&path, secret)
        }

        fn restore(&mut self, name: &'static str, backup: &str) -> Result<(), String> {
            let backup = self.in_directory(backup)?;
            move_file(&backup, &self.path(name)?)
        }

        fn remove(&mut self, name: &'static str) -> Result<(), String> {
            remove_if_present(&self.path(name)?)
        }

        fn remove_backup(&mut self, backup: &str) -> Result<(), String> {
            remove_if_present(&self.in_directory(backup)?)
        }

        fn discard_staging(&mut self) -> Result<(), String> {
            for path in self.paths.managed() {
                remove_if_present(&tls_staging(path))?;
            }
            Ok(())
        }

        fn write_journal(&mut self, text: &str) -> Result<(), String> {
            let journal = self.in_directory(JOURNAL_FILE)?;
            let staged = tls_staging(&journal);
            self.write_new(&staged, text.as_bytes(), AclClass::SecretFile)?;
            move_file(&staged, &journal)
        }

        fn read_journal(&mut self) -> Result<Option<String>, String> {
            let journal = self.in_directory(JOURNAL_FILE)?;
            if !is_regular_file(&journal) {
                return Ok(None);
            }
            String::from_utf8(read_regular(&journal)?.to_vec())
                .map(Some)
                .map_err(|_| "certificate journal is not text".to_owned())
        }

        fn remove_journal(&mut self) -> Result<(), String> {
            remove_if_present(&self.in_directory(JOURNAL_FILE)?)
        }
    }

    /// A directory whose contents users must read and execute but never write.
    ///
    /// The install prefix: users run `arcen-pier.exe`, and LogonUI loads
    /// `arcen_credential_provider.dll` from here as SYSTEM. Neither may be
    /// replaceable by a non-administrator, and a file DACL alone does not
    /// achieve that — `FILE_DELETE_CHILD` on the directory would still allow
    /// delete-and-replace.
    fn apply_secret_file_acl(opts: &Options, path: &Path) -> Result<(), String> {
        apply_acl(opts, path, AclClass::SecretFile)
    }

    /// Sets the owner (Administrators) and the protected DACL of
    /// `acl_class` on `path` through a handle to the object itself: never
    /// a link's target, and only once the object is proven to be at `path`.
    /// The DACL is replaced whole, so no trustee the class does not grant
    /// can remain (an Explorer "you don't currently have permission" grant,
    /// an earlier installer's broad grant).
    fn apply_acl(opts: &Options, path: &Path, acl_class: AclClass) -> Result<(), String> {
        detail!(
            "applying {} SDDL to {}: {}",
            acl_class.label(),
            path.display(),
            acl_class.sddl()
        );
        if opts.dry_run {
            println!(
                "dry-run: apply the {} ACL to {}",
                acl_class.label(),
                path.display()
            );
            return Ok(());
        }
        let object = if acl_class.is_directory() {
            crate::secure_fs::Pinned::directory(path)?
        } else {
            crate::secure_fs::Pinned::file(path)?
        };
        object.set_security(acl_class.sddl())?;
        drop(object);
        verify_acl(opts, path, acl_class)
    }

    fn verify_acl(opts: &Options, path: &Path, acl_class: AclClass) -> Result<(), String> {
        if opts.dry_run {
            println!(
                "dry-run: verify {} ACL {}",
                acl_class.label(),
                path.display()
            );
            return Ok(());
        }
        // Read the descriptor as SDDL rather than parsing `icacls` output.
        // icacls prints resolved account names in the display language, so a
        // name comparison passes on English Windows and fails on every other
        // localization. SDDL carries SIDs, which are identical everywhere.
        let sddl = read_sddl(path)?;
        detail!("ACL {} {}", path.display(), sddl);
        assert_acl_sddl(&path.to_string_lossy(), &sddl, acl_class)
    }

    /// Windows PowerShell, with the module search path sanitized.
    ///
    /// The installer is routinely launched from PowerShell 7, which exports its
    /// own `PSModulePath`. Windows PowerShell 5.1 inherits that variable and
    /// then cannot find its own modules, so an autoloaded cmdlet fails with
    /// "the module could not be loaded". Removing the variable makes 5.1
    /// compute its documented defaults.
    ///
    /// Both call sites need this. `Get-Acl` fails loudly, which is how this was
    /// found; the host/IP query fails *silently* into an empty result, which
    /// would issue a TLS certificate carrying no hostname or address and only
    /// surface much later as "certificate not valid for name".
    fn powershell_command(script: &str) -> Command {
        let mut command = Command::new("powershell");
        command.env_remove("PSModulePath").args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ]);
        command
    }

    fn read_sddl(path: &Path) -> Result<String, String> {
        // Single-quoted PowerShell literal: the only escape is a doubled quote.
        let literal = path.to_string_lossy().replace('\'', "''");
        let output = powershell_command(&format!("(Get-Acl -LiteralPath '{literal}').Sddl"))
            .output()
            .map_err(|e| format!("read security descriptor for {}: {e}", path.display()))?;
        if !output.status.success() {
            return Err(format!(
                "read security descriptor for {} failed: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let sddl = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if sddl.is_empty() {
            return Err(format!(
                "read security descriptor for {} returned nothing",
                path.display()
            ));
        }
        Ok(sddl)
    }

    fn register_service(opts: &Options, config: &Path) -> Result<(), String> {
        let binary_path = format!(
            "\"{}\" service --config \"{}\"",
            opts.prefix.join("arcen-pier.exe").display(),
            config.display()
        );
        if service_exists(&opts.service_name)? {
            run_or_print(
                opts,
                Command::new("sc.exe")
                    .arg("config")
                    .arg(&opts.service_name)
                    .arg("binPath=")
                    .arg(&binary_path)
                    .arg("start=")
                    .arg("auto"),
            )?;
        } else {
            run_or_print(
                opts,
                Command::new("sc.exe")
                    .arg("create")
                    .arg(&opts.service_name)
                    .arg("binPath=")
                    .arg(&binary_path)
                    .arg("start=")
                    .arg("auto")
                    .arg("obj=")
                    .arg("LocalSystem"),
            )?;
        }
        detail!(
            "service {} BinaryPathName: {}",
            opts.service_name,
            binary_path
        );
        set_preshutdown_timeout(opts)
    }

    /// Gives the service the shared shutdown grant as its preshutdown
    /// timeout on every install and upgrade (0.21.3 and earlier left
    /// Windows' default), and reads it back: inside it the Pier records a
    /// session Windows ends under a live Deck, and its own stop.
    fn set_preshutdown_timeout(opts: &Options) -> Result<(), String> {
        let timeout_ms = u32::try_from(arcen_session::host_shutdown::SHUTDOWN_GRANT.as_millis())
            .unwrap_or(u32::MAX);
        if opts.dry_run {
            println!(
                "dry-run: set service {} preshutdown timeout to {timeout_ms} ms",
                opts.service_name
            );
            return Ok(());
        }
        crate::scm_state::native::Service::set_preshutdown_timeout(&opts.service_name, timeout_ms)?;
        let applied = crate::scm_state::native::Service::preshutdown_timeout(&opts.service_name)?;
        if applied != timeout_ms {
            return Err(format!(
                "service {} preshutdown timeout reads {applied} ms after setting {timeout_ms} ms",
                opts.service_name
            ));
        }
        detail!(
            "service {} preshutdown timeout: {applied} ms",
            opts.service_name
        );
        Ok(())
    }

    fn register_credential_provider(opts: &Options) -> Result<(), String> {
        if opts.staging() && !opts.force {
            println!(
                "staging mode: skipped live Credential Provider registry; rerun with --force on production paths to register HKLM"
            );
            return Ok(());
        }
        let dll = opts.prefix.join(CP_DLL).display().to_string();
        let clsid = format!(r"HKLM\SOFTWARE\Classes\CLSID\{}", CLSID);
        let inproc = format!(r"HKLM\SOFTWARE\Classes\CLSID\{}\InprocServer32", CLSID);
        let provider = format!(
            r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Authentication\Credential Providers\{}",
            CLSID
        );
        run_or_print(
            opts,
            Command::new("reg.exe").args(["add", &clsid, "/ve", "/d", PROVIDER_NAME, "/f"]),
        )?;
        // Register only a provider that can actually load. A CLSID pointing at
        // a DLL that is not on disk produces a registered credential provider
        // Windows cannot instantiate, and the visible symptom is a sign-in
        // failure telling the operator to install the provider that the
        // registry already claims is installed. Observed in the field.
        if !opts.dry_run && !Path::new(&dll).is_file() {
            return Err(format!(
                "refusing to register the credential provider: {dll} is not present"
            ));
        }
        run_or_print(
            opts,
            Command::new("reg.exe").args(["add", &inproc, "/ve", "/d", &dll, "/f"]),
        )?;
        run_or_print(
            opts,
            Command::new("reg.exe").args([
                "add",
                &inproc,
                "/v",
                "ThreadingModel",
                "/t",
                "REG_SZ",
                "/d",
                THREADING_MODEL,
                "/f",
            ]),
        )?;
        run_or_print(
            opts,
            Command::new("reg.exe").args(["add", &provider, "/ve", "/d", PROVIDER_NAME, "/f"]),
        )?;
        Ok(())
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum EventLogSourceAction {
        Install,
        Uninstall,
    }

    impl EventLogSourceAction {
        const fn switch(self) -> &'static str {
            match self {
                Self::Install => "-Install",
                Self::Uninstall => "-Uninstall",
            }
        }
    }

    /// The pinned usbip-win2 installer, embedded when the build had it
    /// (`packaging/windows/usbip-win2/pin.toml`, checked by `build.rs`).
    #[cfg(usbip_win2_embedded)]
    const USBIP_WIN2_SETUP: Option<&[u8]> = Some(include_bytes!(env!("ARCEN_EMBED_USBIP_WIN2")));
    #[cfg(not(usbip_win2_embedded))]
    const USBIP_WIN2_SETUP: Option<&[u8]> = None;
    const USBIP_WIN2_VERSION: &str = env!("ARCEN_USBIP_WIN2_VERSION");
    const USBIP_WIN2_ASSET: &str = env!("ARCEN_USBIP_WIN2_ASSET");
    const USBIP_WIN2_SHA256: &str = env!("ARCEN_USBIP_WIN2_SHA256");
    const USBIP_WIN2_SCRIPT: &str = include_str!("../../usbip-win2/usbip-win2.ps1");
    const USBIP_WIN2_SCRIPT_NAME: &str = "usbip-win2.ps1";
    /// Written by `usbip-win2.ps1` when it installed usbip-win2.
    const USBIP_WIN2_MARKER: &str = "usbip-win2.installed-by-arcen.json";

    /// Installs usbip-win2 (ADR 0030 decision 5) from the embedded, pinned
    /// upstream installer: written beside the configuration, verified and
    /// run by `usbip-win2.ps1`, then deleted. A newer or equal usbip-win2
    /// already installed is kept.
    fn install_usbip_win2(opts: &Options) -> Result<(), String> {
        if !opts.usbip_win2 {
            println!(
                "usbip-win2: not installed (--without-usbip-win2); this Pier forwards no USB device"
            );
            return Ok(());
        }
        let Some(setup_bytes) = USBIP_WIN2_SETUP else {
            return Err(
                "this installer was built without usbip-win2 (ARCEN_INSTALLER_USBIP_WIN2=none)"
                    .to_owned(),
            );
        };
        if opts.staging() && !opts.force {
            println!("staging mode: skipped installing usbip-win2");
            return Ok(());
        }
        let script = opts.programdata.join(USBIP_WIN2_SCRIPT_NAME);
        atomic_write(opts, &script, USBIP_WIN2_SCRIPT.as_bytes(), false)?;
        let setup = opts.programdata.join(USBIP_WIN2_ASSET);
        atomic_write(opts, &setup, setup_bytes, true)?;
        let result = run_usbip_win2_script(
            opts,
            &script,
            &[
                "-Install".as_ref(),
                "-Setup".as_ref(),
                setup.as_os_str(),
                "-Sha256".as_ref(),
                USBIP_WIN2_SHA256.as_ref(),
                "-Version".as_ref(),
                USBIP_WIN2_VERSION.as_ref(),
            ],
        );
        let cleanup = remove_file(opts, &setup);
        result.and(cleanup)
    }

    /// Removes usbip-win2 when Arcen installed it (its marker), unless
    /// `--without-usbip-win2` keeps it.
    fn uninstall_usbip_win2(opts: &Options) -> Result<(), String> {
        if !opts.usbip_win2 {
            println!("usbip-win2: kept (--without-usbip-win2)");
            return Ok(());
        }
        if opts.staging() && !opts.force {
            println!("staging mode: skipped removing usbip-win2");
            return Ok(());
        }
        // The marker says whether Arcen installed it; an install from before
        // this script existed has none and installed no usbip-win2.
        if !opts.dry_run && !opts.programdata.join(USBIP_WIN2_MARKER).is_file() {
            println!("usbip-win2: not installed by Arcen; left as it is");
            return Ok(());
        }
        // This installer's script, not the one an earlier install left (its
        // removal steps are the current ones), written to a new file of its
        // own: the data folder is not held or judged on uninstall.
        if opts.dry_run {
            let script = std::env::temp_dir().join("arcen-usbip-win2.ps1");
            return run_usbip_win2_script(opts, &script, &["-Uninstall".as_ref()]);
        }
        let script = write_temporary_script("arcen-usbip-win2", USBIP_WIN2_SCRIPT)?;
        let result = run_usbip_win2_script(opts, &script, &["-Uninstall".as_ref()]);
        let cleanup = fs::remove_file(&script).map_err(|error| {
            format!(
                "remove temporary usbip-win2 script {}: {error}",
                script.display()
            )
        });
        result.and(cleanup)
    }

    fn run_usbip_win2_script(
        opts: &Options,
        script: &Path,
        arguments: &[&std::ffi::OsStr],
    ) -> Result<(), String> {
        let mut command = Command::new("powershell.exe");
        command
            .env_remove("PSModulePath")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(script)
            .args(arguments)
            .arg("-StateDirectory")
            .arg(&opts.programdata);
        if opts.dry_run {
            println!("dry-run: {command:?}");
            return Ok(());
        }
        let output = command
            .output()
            .map_err(|error| format!("run {}: {error}", script.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
            println!("{line}");
        }
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{} failed: {}",
                script.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }

    fn register_eventlog_source(opts: &Options, script: &Path) -> Result<(), String> {
        run_eventlog_source_script(opts, script, EventLogSourceAction::Install)
    }

    fn unregister_eventlog_source(opts: &Options) -> Result<(), String> {
        if opts.staging() && !opts.force {
            println!("staging mode: skipped live ArcenPier Event Log source registry removal");
            return Ok(());
        }
        let installed_script = opts.programdata.join(EVENTLOG_SOURCE_SCRIPT_NAME);
        // A preview reads nothing below the data directory.
        if opts.dry_run || installed_script.is_file() {
            return run_eventlog_source_script(
                opts,
                &installed_script,
                EventLogSourceAction::Uninstall,
            );
        }

        let temporary_script = write_temporary_eventlog_source_script()?;
        let result =
            run_eventlog_source_script(opts, &temporary_script, EventLogSourceAction::Uninstall);
        let cleanup = fs::remove_file(&temporary_script).map_err(|error| {
            format!(
                "remove temporary Event Log source script {}: {error}",
                temporary_script.display()
            )
        });
        result.and(cleanup)
    }

    fn run_eventlog_source_script(
        opts: &Options,
        script: &Path,
        action: EventLogSourceAction,
    ) -> Result<(), String> {
        if opts.staging() && !opts.force {
            println!(
                "staging mode: skipped live ArcenPier Event Log source registry {}",
                action.switch()
            );
            return Ok(());
        }
        let mut command = Command::new("powershell.exe");
        command
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(script)
            .arg(action.switch());
        run_or_print(opts, &mut command)
    }

    fn write_temporary_eventlog_source_script() -> Result<PathBuf, String> {
        write_temporary_script("arcen-eventlog-source", EVENTLOG_SOURCE_SCRIPT)
    }

    /// `text` in a new file of the temporary folder (never an existing
    /// one), for a script run once.
    fn write_temporary_script(prefix: &str, text: &str) -> Result<PathBuf, String> {
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}.ps1",
            std::process::id(),
            timestamp()
        ));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| format!("create temporary script {}: {error}", path.display()))?;
        file.write_all(text.as_bytes())
            .map_err(|error| format!("write temporary script {}: {error}", path.display()))?;
        file.sync_all()
            .map_err(|error| format!("sync temporary script {}: {error}", path.display()))?;
        Ok(path)
    }

    fn unregister_credential_provider(opts: &Options) -> Result<(), String> {
        let clsid = format!(r"HKLM\SOFTWARE\Classes\CLSID\{}", CLSID);
        let provider = format!(
            r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Authentication\Credential Providers\{}",
            CLSID
        );
        if opts.dry_run || registry_key_exists(&provider)? {
            run_or_print(
                opts,
                Command::new("reg.exe").args(["delete", &provider, "/f"]),
            )?;
        }
        if opts.dry_run || registry_key_exists(&clsid)? {
            run_or_print(opts, Command::new("reg.exe").args(["delete", &clsid, "/f"]))?;
        }
        Ok(())
    }

    fn registry_key_exists(key: &str) -> Result<bool, String> {
        Ok(Command::new("reg.exe")
            .args(["query", key])
            .output()
            .map_err(|e| format!("query registry key {key}: {e}"))?
            .status
            .success())
    }

    fn service_exists(name: &str) -> Result<bool, String> {
        Ok(Command::new("sc.exe")
            .arg("query")
            .arg(name)
            .output()
            .map_err(|e| format!("query service {name}: {e}"))?
            .status
            .success())
    }

    fn service_running(name: &str) -> Result<bool, String> {
        let output = Command::new("sc.exe")
            .arg("query")
            .arg(name)
            .output()
            .map_err(|e| format!("query service {name}: {e}"))?;
        Ok(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("RUNNING"))
    }

    fn run_or_print(opts: &Options, cmd: &mut Command) -> Result<(), String> {
        if opts.dry_run {
            println!("dry-run: {:?}", cmd);
            return Ok(());
        }
        let output = cmd.output().map_err(|e| format!("run {:?}: {e}", cmd))?;
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if !stdout.trim().is_empty() {
                detail!("{}", stdout.trim_end());
            }
            Ok(())
        } else {
            Err(format!(
                "command {:?} failed: {}{}",
                cmd,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ))
        }
    }

    fn remove_file(opts: &Options, path: &Path) -> Result<(), String> {
        if opts.dry_run {
            println!("dry-run: remove file {}", path.display());
        } else if path.exists() {
            fs::remove_file(path).map_err(|e| format!("remove {}: {e}", path.display()))?;
        }
        Ok(())
    }

    fn remove_credential_provider_file(opts: &Options, path: &Path) -> Result<(), String> {
        if opts.dry_run {
            println!("dry-run: remove file {}", path.display());
            return Ok(());
        }
        if !path.exists() {
            return Ok(());
        }
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                // The sign-in screen keeps the DLL loaded until it restarts.
                // It is already unregistered, so after a reboot nothing loads
                // it; a loaded DLL can still be renamed, which frees its name
                // and lets the uninstall finish instead of demanding a reboot
                // and a second run. The next install or --purge removes it.
                let aside = path.with_extension(format!("dll.pending-delete-{}", timestamp()));
                match fs::rename(path, &aside) {
                    Ok(()) => {
                        println!(
                            "The sign-in screen still has the credential provider loaded; it is \
                             unregistered and set aside as {}. Restart Windows to unload it.",
                            aside.display()
                        );
                        Ok(())
                    }
                    Err(_) => Err(format!(
                        "Credential Provider is still loaded by LogonUI and cannot be removed \
                         yet: {}. Reboot Windows, then rerun this same --uninstall{} command",
                        path.display(),
                        if opts.purge { " --purge" } else { "" }
                    )),
                }
            }
            Err(error) => Err(format!("remove {}: {error}", path.display())),
        }
    }

    /// Deletes credential provider DLLs an earlier uninstall set aside while
    /// the sign-in screen still had them loaded. One that is still loaded
    /// stays until a later run.
    fn remove_set_aside_credential_providers(opts: &Options) {
        if opts.dry_run {
            return;
        }
        let Ok(entries) = fs::read_dir(&opts.prefix) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_str().is_some_and(|name| {
                name.starts_with("arcen_credential_provider.dll.pending-delete-")
            }) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn remove_dir_if_empty(opts: &Options, path: &Path) -> Result<(), String> {
        if opts.dry_run {
            println!("dry-run: remove dir if empty {}", path.display());
        } else if path.exists() {
            match fs::remove_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
                Err(error) => return Err(format!("remove {}: {error}", path.display())),
            }
        }
        Ok(())
    }

    /// Removes the emptied prefix, and then the `Arcen` vendor directory it
    /// sits in (`C:\Program Files\Arcen`) when nothing else is left there.
    /// A custom prefix's parent is not ours and is never touched.
    fn remove_prefix_if_empty(opts: &Options) -> Result<(), String> {
        remove_dir_if_empty(opts, &opts.prefix)?;
        if let Some(vendor) = vendor_dir(&opts.prefix) {
            if opts.dry_run || !opts.prefix.exists() {
                remove_dir_if_empty(opts, vendor)?;
            }
        }
        Ok(())
    }

    fn vendor_dir(prefix: &Path) -> Option<&Path> {
        let parent = prefix.parent()?;
        parent
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("Arcen"))
            .then_some(parent)
    }

    fn remove_dir_all(opts: &Options, path: &Path) -> Result<(), String> {
        if opts.dry_run {
            println!("dry-run: purge {}", path.display());
        } else if path.exists() {
            fs::remove_dir_all(path).map_err(|e| format!("purge {}: {e}", path.display()))?;
        }
        Ok(())
    }

    fn timestamp() -> String {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        secs.to_string()
    }

    #[cfg(test)]
    mod tests {
        use arcen_transport::cert_provisioning::MaterialOwnership;
        use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose};

        use super::*;

        const NOW: u64 = 1_800_000_000;

        #[test]
        fn the_installer_ships_the_whole_licence_set() {
            let names: Vec<&str> = LEGAL_FILES.iter().map(|(name, _)| *name).collect();
            assert_eq!(
                names,
                [
                    "LICENSE",
                    "LICENSE-EXCEPTION.md",
                    "NOTICE",
                    "TRADEMARKS.md",
                    "THIRD_PARTY_NOTICES.md"
                ]
            );
            assert!(LEGAL_FILES.iter().all(|(_, text)| !text.trim().is_empty()));
        }

        /// `--purge` deletes ProgramData outright, and the configuration is the
        /// one thing there the installer cannot rebuild: adapter exclusions,
        /// monitor layout and transport tuning are site facts.
        #[test]
        fn purge_preserves_a_copy_of_the_configuration() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-purge-{}-{unique}",
                std::process::id()
            ));
            let programdata = root.join("Arcen");
            fs::create_dir_all(&programdata).expect("create programdata");
            let tuned = br#"{"platform":{"desktop":{"adapter":"reserved-gpu","output":1}}}"#;
            fs::write(programdata.join("pier.json"), tuned).expect("write tuned config");

            let opts = Options {
                prefix: root.join("prefix"),
                programdata: programdata.clone(),
                dry_run: false,
                uninstall: true,
                purge: true,
                version: false,
                force: false,
                adopt_legacy: false,
                renew: false,
                tls_only: false,
                service_name: SERVICE_NAME.to_string(),
                extra_sans: Vec::new(),
                usbip_win2: true,
            };

            preserve_config_before_purge(&opts).expect("preserve config");
            purge_programdata(&opts).expect("purge programdata");

            assert!(
                !programdata.exists(),
                "purge must still remove ProgramData\\Arcen"
            );
            let preserved: Vec<_> = fs::read_dir(&root)
                .expect("read purge root")
                .filter_map(Result::ok)
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("arcen-pier.json.purged-")
                })
                .collect();
            assert_eq!(preserved.len(), 1, "expected exactly one preserved copy");
            assert_eq!(
                fs::read(preserved[0].path()).expect("read preserved"),
                tuned,
                "preserved copy must be byte-identical to the tuned config"
            );
            let _ = fs::remove_dir_all(&root);
        }

        /// A Windows Deck on the same machine keeps its USB component's state
        /// under `%ProgramData%\Arcen\USB`; `--purge` must not take it.
        #[test]
        fn purge_keeps_the_deck_usb_components_state() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-purge-usb-{}-{unique}",
                std::process::id()
            ));
            let programdata = root.join("Arcen");
            for directory in ["logs", "tls", "recovery", "USB\\packages"] {
                fs::create_dir_all(programdata.join(directory)).expect("create tree");
            }
            fs::write(programdata.join("pier.json"), b"{}").expect("write config");
            fs::write(programdata.join("USB").join("state.json"), b"{}").expect("write state");
            fs::write(programdata.join("usb-component-uninstall.txt"), b"x").expect("write report");
            let opts = Options {
                prefix: root.join("prefix"),
                programdata: programdata.clone(),
                dry_run: false,
                uninstall: true,
                purge: true,
                version: false,
                force: false,
                adopt_legacy: false,
                renew: false,
                tls_only: false,
                service_name: SERVICE_NAME.to_string(),
                extra_sans: Vec::new(),
                usbip_win2: true,
            };

            purge_programdata(&opts).expect("purge programdata");

            let mut left: Vec<_> = fs::read_dir(&programdata)
                .expect("ProgramData\\Arcen stays while the Deck's state is in it")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            left.sort();
            assert_eq!(left, ["USB", "usb-component-uninstall.txt"]);
            assert!(programdata.join("USB").join("state.json").exists());
            assert!(programdata.join("USB").join("packages").exists());
            let _ = fs::remove_dir_all(&root);
        }

        /// Purging left an empty `C:\Program Files\Arcen` behind.
        #[test]
        fn an_emptied_prefix_takes_an_empty_arcen_directory_with_it_and_nothing_else() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-vendor-{}-{unique}",
                std::process::id()
            ));
            let options = |prefix: PathBuf| Options {
                prefix,
                programdata: root.join("ProgramData"),
                dry_run: false,
                uninstall: true,
                purge: true,
                version: false,
                force: false,
                adopt_legacy: false,
                renew: false,
                tls_only: false,
                service_name: SERVICE_NAME.to_string(),
                extra_sans: Vec::new(),
                usbip_win2: true,
            };

            let alone = root.join("alone").join("Arcen");
            fs::create_dir_all(alone.join("Pier")).expect("create prefix");
            remove_prefix_if_empty(&options(alone.join("Pier"))).expect("remove prefix");
            assert!(!alone.exists(), "an empty Arcen directory must go");

            let shared = root.join("shared").join("Arcen");
            fs::create_dir_all(shared.join("Pier")).expect("create prefix");
            fs::create_dir_all(shared.join("Deck")).expect("create sibling");
            remove_prefix_if_empty(&options(shared.join("Pier"))).expect("remove prefix");
            assert!(!shared.join("Pier").exists());
            assert!(shared.join("Deck").exists(), "another product stays");

            let custom = root.join("Tools");
            fs::create_dir_all(custom.join("Pier")).expect("create custom prefix");
            remove_prefix_if_empty(&options(custom.join("Pier"))).expect("remove prefix");
            assert!(!custom.join("Pier").exists());
            assert!(custom.exists(), "a custom prefix's parent is not ours");

            let _ = fs::remove_dir_all(&root);
        }

        /// A machine with no configuration must still purge cleanly.
        #[test]
        fn purge_without_a_configuration_is_not_an_error() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-purge-empty-{}-{unique}",
                std::process::id()
            ));
            let programdata = root.join("Arcen");
            fs::create_dir_all(&programdata).expect("create programdata");

            let opts = Options {
                prefix: root.join("prefix"),
                programdata,
                dry_run: false,
                uninstall: true,
                purge: true,
                version: false,
                force: false,
                adopt_legacy: false,
                renew: false,
                tls_only: false,
                service_name: SERVICE_NAME.to_string(),
                extra_sans: Vec::new(),
                usbip_win2: true,
            };

            preserve_config_before_purge(&opts).expect("absent config must not fail the purge");

            let _ = fs::remove_dir_all(&root);
        }

        /// Launching the installer from PowerShell 7 exports a `PSModulePath`
        /// that Windows PowerShell 5.1 inherits and then cannot load its own
        /// modules from, so `Get-Acl` fails with "the module could not be
        /// loaded" and the install aborts. The host/IP query fails silently the
        /// same way, which would issue a certificate with no SANs.
        #[test]
        fn powershell_is_always_invoked_with_a_sanitized_module_path() {
            let command = powershell_command("'probe'");
            let removed = command
                .get_envs()
                .any(|(key, value)| key == "PSModulePath" && value.is_none());
            assert!(
                removed,
                "PSModulePath must be removed, or a pwsh 7 parent breaks module autoloading"
            );
            let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy()).collect();
            assert!(args.contains(&"-NoProfile".into()));
            assert!(args.contains(&"-NonInteractive".into()));
        }

        #[test]
        fn dry_run_does_not_query_the_live_service_before_simulating_a_write() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-dry-run-{}-{unique}",
                std::process::id()
            ));
            let path = root.join("payload.exe");
            let opts = Options {
                prefix: root.join("prefix"),
                programdata: root.join("programdata"),
                dry_run: true,
                uninstall: false,
                purge: false,
                version: false,
                force: false,
                adopt_legacy: false,
                renew: false,
                tls_only: false,
                service_name: "invalid\0service".to_string(),
                extra_sans: Vec::new(),
                usbip_win2: true,
            };

            atomic_write_with_acl(&opts, &path, b"replacement", true, AclClass::PublicFile)
                .expect("dry-run must not query or require stopping the live service");
            assert!(!path.exists(), "dry-run must not write the payload");
        }

        #[test]
        fn dry_run_prints_the_shutdown_grant_without_touching_the_service() {
            let opts = Options {
                prefix: PathBuf::from(r"C:\absent\prefix"),
                programdata: PathBuf::from(r"C:\absent\programdata"),
                dry_run: true,
                uninstall: false,
                purge: false,
                version: false,
                force: false,
                adopt_legacy: false,
                renew: false,
                tls_only: false,
                service_name: "invalid\0service".to_string(),
                extra_sans: Vec::new(),
                usbip_win2: true,
            };
            set_preshutdown_timeout(&opts).expect("dry-run must not open the service");
        }

        #[test]
        fn a_services_preshutdown_timeout_reads_back() {
            // Every service has one, Windows' default when nobody set it.
            let timeout = crate::scm_state::native::Service::preshutdown_timeout("EventLog")
                .expect("read the Event Log service's preshutdown timeout");
            assert!(timeout > 0);
            assert!(
                crate::scm_state::native::Service::preshutdown_timeout("arcen-no-such-service")
                    .is_err()
            );
        }

        #[test]
        fn a_lone_certificate_is_refused_rather_than_regenerated() {
            // The bug this migration fixes. `ensure_tls` previously returned
            // early only when both files existed, so a directory holding just
            // `host.crt` fell through and regenerated both, replacing a
            // certificate whose key had gone missing.
            let state = MaterialState {
                certificate_present: true,
                key_present: false,
                ..MaterialState::absent()
            };
            assert!(plan(ProvisioningRequest::Ensure, state).is_err());
            assert!(plan(ProvisioningRequest::Rekey, state).is_err());
        }

        #[test]
        fn material_the_installer_did_not_issue_is_not_replaced() {
            // Without an ownership marker the installer could overwrite an
            // enterprise certificate an operator placed deliberately.
            let foreign = MaterialState {
                ownership: Some(MaterialOwnership::Foreign),
                legacy_arcen_self_signed: false,
                ..MaterialState::owned_valid()
            };
            assert_eq!(
                plan(ProvisioningRequest::Ensure, foreign).map(|plan| plan.action),
                Ok(ProvisioningAction::KeepExisting)
            );
            assert!(plan(ProvisioningRequest::Rekey, foreign).is_err());
        }

        #[test]
        fn pre_marker_windows_pair_is_adopted_from_crt_and_key_only() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-legacy-cert-{}-{unique}",
                std::process::id()
            ));
            let tls = root.join("tls");
            fs::create_dir_all(&tls).expect("create tls dir");
            // What earlier installers issued: rcgen's default subject,
            // digitalSignature, serverAuth, an 825-day window.
            let key = KeyPair::generate().expect("key");
            let mut params = CertificateParams::new(subject_alt_names()).expect("params");
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
            let now = OffsetDateTime::now_utc();
            params.not_before = now - time::Duration::minutes(5);
            params.not_after = now + time::Duration::days(cert_store::VALIDITY_DAYS);
            let certificate = params.self_signed(&key).expect("cert");
            fs::write(tls.join("host.crt"), certificate.pem()).expect("write cert");
            fs::write(tls.join("host.key"), key.serialize_pem()).expect("write key");

            let Ok(state) = inspect_tls(&tls) else {
                panic!("inspect");
            };
            let decision = plan(ProvisioningRequest::Ensure, state).expect("adopt");

            assert_eq!(state.ownership, Some(MaterialOwnership::Foreign));
            assert!(
                state.legacy_arcen_self_signed,
                "crt+key-only Windows legacy material must still be recognised"
            );
            assert_eq!(decision.action, ProvisioningAction::AdoptAndRenew);
            assert!(!decision.invalidates_pins);
            let _ = fs::remove_dir_all(root);
        }

        #[test]
        fn force_replaces_the_key_and_plain_install_keeps_material() {
            let owned = MaterialState::owned_valid();
            let kept = plan(ProvisioningRequest::Ensure, owned).expect("keep");
            assert_eq!(kept.action, ProvisioningAction::KeepExisting);
            assert!(!kept.invalidates_pins);

            let forced = plan(ProvisioningRequest::Rekey, owned).expect("rekey");
            assert_eq!(forced.action, ProvisioningAction::ReplaceKeyAndCertificate);
            assert!(
                forced.invalidates_pins,
                "--force must be reported as breaking pins"
            );
        }

        /// The SEC1 file `openssl ecparam -genkey -noout` writes for a ring
        /// PKCS #8 P-256 key: the same key, as operator tooling holds it.
        fn sec1_from_ring_pkcs8(pkcs8_pem: &str) -> String {
            fn element(input: &[u8]) -> (&[u8], &[u8]) {
                let (length, header) = if input[1] < 0x80 {
                    (usize::from(input[1]), 2)
                } else {
                    let count = usize::from(input[1] & 0x7f);
                    let length = input[2..2 + count]
                        .iter()
                        .fold(0_usize, |length, byte| (length << 8) | usize::from(*byte));
                    (length, 2 + count)
                };
                (&input[header..header + length], &input[header + length..])
            }
            fn der(tag: u8, contents: &[u8]) -> Vec<u8> {
                let mut encoded = vec![tag, u8::try_from(contents.len()).expect("short")];
                encoded.extend_from_slice(contents);
                encoded
            }
            let body: String = pkcs8_pem
                .lines()
                .filter(|line| !line.starts_with("-----"))
                .collect();
            let pkcs8 = arcen_transport::cert_marker::base64_decode(&body).expect("base64");
            let (info, _) = element(&pkcs8);
            let (_, rest) = element(info);
            let (_, rest) = element(rest);
            let (inner, _) = element(rest);
            let (ec_private_key, _) = element(inner);
            let (version, rest) = element(ec_private_key);
            let (private, rest) = element(rest);
            let (public, _) = element(rest);
            let prime256v1 = [0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
            let mut sequence = der(0x02, version);
            sequence.extend(der(0x04, private));
            sequence.extend(der(0xa0, &prime256v1));
            sequence.extend(der(0xa1, public));
            let label = ["EC", "PRIVATE", "KEY"].join(" ");
            let encoded = arcen_transport::cert_marker::base64_encode(&der(0x30, &sequence));
            let lines: Vec<&str> = encoded
                .as_bytes()
                .chunks(64)
                .map(|line| std::str::from_utf8(line).expect("base64"))
                .collect();
            format!(
                "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
                lines.join("\n")
            )
        }

        #[test]
        fn generated_certificates_are_the_shared_profile_and_expire() {
            // rcgen's defaults are 1975-01-01 to 4096-01-01. Shipping those
            // produced a Pier certificate that never expired, and because the
            // trust anchor is a user-approved pin with no revocation channel,
            // nothing else would ever have forced re-verification.
            let issued = issue_tls(
                ProvisioningAction::CreateNew,
                &["pier.example.internal".to_string()],
                None,
                None,
                NOW,
            )
            .expect("issued");
            let key = HostKey::from_pem(issued.new_key_pem.as_ref().expect("key").as_bytes())
                .expect("key");
            let profile =
                IssuanceProfile::new(&["pier.example.internal".to_string()], NOW).expect("p");
            // CN=Arcen Pier, critical CA:FALSE and digitalSignature (the
            // Deck's leaf policy rejects a key usage without it), serverAuth.
            profile
                .verify_issued(issued.certificate_pem.as_bytes(), key.spki_sha256())
                .expect("shared profile");
            let validity =
                arcen_transport::cert_marker::validity_from_pem(issued.certificate_pem.as_bytes())
                    .expect("validity");
            assert_eq!(validity.not_before, profile.not_before_epoch_secs());
            assert_eq!(
                validity.not_after - validity.not_before,
                cert_store::VALIDITY_DAYS * 86_400 + 300
            );
        }

        fn tls_test_root(name: &str) -> PathBuf {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-tls-{name}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(root.join("tls")).expect("tls dir");
            root
        }

        fn tls_options(root: &Path) -> Options {
            Options {
                prefix: root.join("prefix"),
                programdata: root.to_path_buf(),
                dry_run: false,
                uninstall: false,
                purge: false,
                version: false,
                force: false,
                adopt_legacy: false,
                renew: false,
                tls_only: false,
                service_name: SERVICE_NAME.to_string(),
                extra_sans: Vec::new(),
                usbip_win2: true,
            }
        }

        fn unprotected<'a>(opts: &'a Options, tls: &Path) -> WindowsFiles<'a> {
            let mut files = WindowsFiles::new(opts, tls);
            files.protect = false;
            files
        }

        /// Every file in the TLS directory but the lock and inert staging.
        fn tls_snapshot(tls: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
            fs::read_dir(tls)
                .expect("read tls")
                .map(|entry| entry.expect("entry"))
                .filter(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name != LOCK_FILE && !name.ends_with(".staging")
                })
                .map(|entry| {
                    (
                        entry.file_name().to_string_lossy().into_owned(),
                        fs::read(entry.path()).expect("read"),
                    )
                })
                .collect()
        }

        /// An owned pair in `tls`, as an earlier install left it.
        fn deploy_pair(opts: &Options, tls: &Path) {
            let issued = issue_tls(
                ProvisioningAction::CreateNew,
                &["pier.example.internal".to_string()],
                None,
                None,
                NOW,
            )
            .expect("issued");
            publish_tls(&mut unprotected(opts, tls), &issued, NOW, usize::MAX).expect("deploy");
        }

        #[test]
        fn a_crash_at_any_step_recovers_to_the_old_or_the_new_pair_whole() {
            for rekey in [false, true] {
                let mut saw = (false, false);
                for limit in 0..=16 {
                    let root = tls_test_root(&format!("crash-{rekey}-{limit}"));
                    let tls = root.join("tls");
                    let opts = tls_options(&root);
                    deploy_pair(&opts, &tls);
                    let before = tls_snapshot(&tls);
                    let existing = fs::read(tls.join("host.crt")).expect("cert");
                    let key = fs::read(tls.join("host.key")).expect("key");
                    let issued = if rekey {
                        issue_tls(
                            ProvisioningAction::ReplaceKeyAndCertificate,
                            &["pier.example.internal".to_string()],
                            Some(&existing),
                            None,
                            NOW + 60,
                        )
                    } else {
                        issue_tls(
                            ProvisioningAction::RenewPreservingKey,
                            &[],
                            Some(&existing),
                            Some(&key),
                            NOW + 60,
                        )
                    }
                    .expect("issued");
                    publish_tls(&mut unprotected(&opts, &tls), &issued, NOW + 60, limit)
                        .expect("stopped run");
                    // The next run recovers first.
                    cert_publication::recover(&mut unprotected(&opts, &tls)).expect("recovery");
                    let after = tls_snapshot(&tls);
                    let _ = fs::remove_dir_all(&root);
                    if after == before {
                        saw.0 = true;
                    } else {
                        assert_eq!(
                            after.get("host.crt").map(Vec::as_slice),
                            Some(issued.certificate_pem.as_bytes()),
                            "rekey={rekey}: crash after {limit} steps left a mix"
                        );
                        assert_eq!(after.len(), 5, "{:?}", after.keys());
                        if !rekey {
                            assert_eq!(after.get("host.key"), before.get("host.key"));
                        }
                        saw.1 = true;
                    }
                }
                assert!(saw.0 && saw.1, "rekey={rekey}");
            }
        }

        #[test]
        fn a_second_concurrent_run_refuses_and_changes_nothing() {
            let root = tls_test_root("locked");
            let tls = root.join("tls");
            let opts = tls_options(&root);
            deploy_pair(&opts, &tls);
            let before = tls_snapshot(&tls);
            let held = TlsLock::acquire(&tls).expect("first run's lock");
            let error = ensure_tls(&opts, &tls).expect_err("busy");
            assert!(
                error.contains("another host-certificate transaction is active"),
                "{error}"
            );
            assert_eq!(tls_snapshot(&tls), before);
            drop(held);
            assert!(TlsLock::acquire(&tls).is_ok());
            let _ = fs::remove_dir_all(&root);
        }

        /// Plants what a run leaves when it dies after moving the old files
        /// aside: a prepared journal, two backups, a half-published
        /// certificate.
        fn plant_interrupted_transaction(tls: &Path) {
            let id = "4242-1800000000";
            fs::write(
                tls.join(".arcen-cert.transaction"),
                arcen_transport::cert_transaction::TransactionJournal::new(
                    id,
                    arcen_transport::cert_transaction::TransactionPhase::Prepared,
                    [true; 5],
                )
                .render(),
            )
            .expect("journal");
            for name in ["host.crt", "host.cert-sha256"] {
                fs::rename(
                    tls.join(name),
                    tls.join(arcen_transport::cert_transaction::backup_file_name(
                        id, name,
                    )),
                )
                .expect("back up");
            }
            fs::write(tls.join("host.crt"), b"half written").expect("half");
        }

        #[test]
        fn a_forced_preview_says_the_key_is_replaced_and_pins_break() {
            let tls = Path::new(r"C:\ProgramData\Arcen\tls");
            let mut opts = tls_options(Path::new(r"C:\ProgramData\Arcen"));
            opts.dry_run = true;
            opts.tls_only = true;
            assert_eq!(
                tls_preview(&opts, tls),
                r"dry-run: create, keep or renew the TLS material in C:\ProgramData\Arcen\tls"
            );
            opts.force = true;
            assert_eq!(
                tls_preview(&opts, tls),
                "dry-run: would replace the TLS key in C:\\ProgramData\\Arcen\\tls if \
                 installer-owned material exists, which invalidates every paired Deck's pin; \
                 otherwise refused"
            );
        }

        #[test]
        fn tls_only_restricts_an_operator_directory_but_not_its_parent() {
            let custom = tls_options(Path::new(r"D:\certs"));
            assert_eq!(
                tls_only_restricted_dirs(&custom),
                vec![PathBuf::from(r"D:\certs\tls")]
            );
            let mut own = custom;
            own.programdata = default_programdata();
            assert_eq!(
                tls_only_restricted_dirs(&own),
                vec![own.programdata.clone(), own.programdata.join("tls")]
            );
        }

        fn run_ok(command: &mut Command) {
            let output = command.output().expect("start");
            assert!(
                output.status.success(),
                "{command:?}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        fn junction(link: &Path, target: &Path) {
            run_ok(
                Command::new("cmd")
                    .arg("/C")
                    .arg("mklink")
                    .arg("/J")
                    .arg(link)
                    .arg(target),
            );
        }

        /// A folder on the system drive, shaped like `C:\`: administrator-
        /// owned, its own DACL SYSTEM and Administrators only, and handing
        /// every folder made in it "Authenticated Users: Modify", as the
        /// root of a Windows system drive does.
        fn prefix_test_root(name: &str) -> PathBuf {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = PathBuf::from(format!(
                r"C:\arcen-installer-prefix-{name}-{}-{unique}",
                std::process::id()
            ));
            crate::secure_fs::create_protected_dir(
                &root,
                "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICIIO;0x1301bf;;;AU)",
            )
            .expect("create the test root");
            root
        }

        fn prefix_options(root: &Path, prefix: &Path) -> Options {
            Options {
                prefix: prefix.to_path_buf(),
                programdata: root.join("programdata"),
                ..tls_options(root)
            }
        }

        #[test]
        fn a_nested_prefix_under_a_folder_users_can_replace_is_refused() {
            let root = prefix_test_root("replaceable");
            // `C:\Tools`, made earlier by an administrator: it inherits
            // "Authenticated Users: Modify", so any user can rename it and
            // put a folder of their own in its place.
            let tools = root.join("Tools");
            fs::create_dir(&tools).expect("create Tools");
            // An administrator-only folder that a user owns: its owner can
            // change its DACL whenever they like.
            let owned = root.join("Owned");
            crate::secure_fs::create_protected_dir(&owned, AclClass::PublicDirectory.sddl())
                .expect("create Owned");
            run_ok(
                Command::new("icacls")
                    .arg(&owned)
                    .args(["/setowner", "*S-1-5-32-545"]),
            );
            let cases = [
                (
                    tools.join("Arcen").join("Pier"),
                    AclClass::PublicDirectory,
                    &tools,
                    "S-1-5-11",
                ),
                (
                    tools.join("Data").join("Arcen"),
                    AclClass::SecretDirectory,
                    &tools,
                    "S-1-5-11",
                ),
                (
                    owned.join("Arcen").join("Pier"),
                    AclClass::PublicDirectory,
                    &owned,
                    "S-1-5-32-545",
                ),
            ];
            let outcomes: Vec<_> = cases
                .iter()
                .map(|(dir, class, _, _)| {
                    let place = if *class == AclClass::SecretDirectory {
                        Place::Data
                    } else {
                        Place::Program
                    };
                    let outcome =
                        secure_directory(&prefix_options(&root, dir), dir, *class, place).map(drop);
                    (outcome, dir.parent().expect("parent").exists())
                })
                .collect();
            let _ = fs::remove_dir_all(&root);
            for ((dir, _, culprit, trustee), (outcome, made)) in cases.iter().zip(outcomes) {
                let error = outcome.expect_err(&format!("{} is refused", dir.display()));
                assert!(
                    error.contains(&culprit.display().to_string()) && error.contains(trustee),
                    "{error}"
                );
                // Never "delete it": it may be a system or shared folder.
                assert!(!error.contains("delete it (after"), "{error}");
                assert!(error.contains("separate location"), "{error}");
                assert!(
                    !made,
                    "{} was created below a replaceable folder",
                    dir.display()
                );
            }
        }

        #[test]
        fn a_folder_still_held_open_to_be_renamed_is_refused_after_it_is_fixed() {
            use std::os::windows::fs::OpenOptionsExt as _;
            let root = prefix_test_root("held");
            // A user opened `C:\Tools` for DELETE while it inherited Modify;
            // access is checked at open, so fixing its ACL afterwards leaves
            // them able to rename it.
            let tools = root.join("Tools");
            fs::create_dir(&tools).expect("create Tools");
            let held = fs::OpenOptions::new()
                .access_mode(0x0001_0000)
                .share_mode(0x7)
                .custom_flags(0x0200_0000)
                .open(&tools)
                .expect("open Tools for DELETE");
            run_ok(Command::new("icacls").arg(&tools).args([
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
            ]));
            let prefix = tools.join("Arcen").join("Pier");
            let outcome = secure_directory(
                &prefix_options(&root, &prefix),
                &prefix,
                AclClass::PublicDirectory,
                Place::Program,
            )
            .map(drop);
            let made = tools.join("Arcen").exists();
            drop(held);
            let _ = fs::remove_dir_all(&root);
            let error = outcome.expect_err("a folder held open for DELETE is refused");
            assert!(error.contains(&tools.display().to_string()), "{error}");
            assert!(!error.contains("delete it (after"), "{error}");
            assert!(error.contains("separate location"), "{error}");
            assert!(!made, "created below a folder held open for DELETE");
        }

        #[test]
        fn a_widened_grant_to_an_allowed_account_stops_the_next_write() {
            let root = prefix_test_root("widened");
            let prefix = root.join("Arcen").join("Pier");
            let hold = secure_directory(
                &prefix_options(&root, &prefix),
                &prefix,
                AclClass::PublicDirectory,
                Place::Program,
            )
            .expect("installed");
            let before = hold.recheck();
            // Authenticated Users already reads the prefix; widening that
            // same grant to full control adds no trustee.
            run_ok(
                Command::new("icacls")
                    .arg(&prefix)
                    .args(["/grant", "*S-1-5-11:(OI)(CI)F"]),
            );
            let after = hold.recheck();
            drop(hold);
            let _ = fs::remove_dir_all(&root);
            before.expect("the installed ACL passes");
            assert!(after.is_err(), "a widened grant passed the recheck");
        }

        #[test]
        fn a_short_name_is_refused_as_such_not_as_a_share() {
            let outcome = crate::secure_fs::refuse_network_location(
                "--prefix",
                Path::new(r"C:\PROGRA~1\Arcen\Pier"),
            );
            // Only where the system drive keeps short names.
            if let Err(error) = outcome {
                assert!(error.contains("short-name"), "{error}");
                assert!(!error.contains("network share"), "{error}");
            }
        }

        #[test]
        fn a_link_to_a_share_in_the_path_is_refused_without_following_it() {
            let root = prefix_test_root("link");
            let name = root
                .file_name()
                .expect("name")
                .to_string_lossy()
                .into_owned();
            let target = root.join("target");
            fs::create_dir(&target).expect("create target");
            // A directory symbolic link in the chain to the same folder
            // through the administrative share.
            let link = root.join("link");
            run_ok(
                Command::new("cmd")
                    .arg("/C")
                    .arg("mklink")
                    .arg("/D")
                    .arg(&link)
                    .arg(format!(r"\\localhost\C$\{name}\target")),
            );
            let prefix = link.join("Arcen").join("Pier");
            let outcome = secure_directory(
                &prefix_options(&root, &prefix),
                &prefix,
                AclClass::PublicDirectory,
                Place::Program,
            )
            .map(drop);
            let followed = target.join("Arcen").exists();
            let _ = fs::remove_dir(&link);
            let _ = fs::remove_dir_all(&root);
            let error = outcome.expect_err("a link in the path is refused");
            // Refused as a link, before it is followed to the share.
            assert!(error.contains("reparse point"), "{error}");
            assert!(!followed, "a folder was made through the link");
        }

        #[test]
        fn a_held_chain_cannot_be_renamed_until_it_is_released() {
            let root = prefix_test_root("held-chain");
            let prefix = root.join("Tools").join("Arcen").join("Pier");
            let hold = secure_directory(
                &prefix_options(&root, &prefix),
                &prefix,
                AclClass::PublicDirectory,
                Place::Program,
            )
            .expect("installed");
            // Nobody, an administrator included, can rename a held folder
            // (or put a link in its place) while the installer works.
            let renamed = [
                (root.join("Tools"), root.join("Tools-moved")),
                (
                    root.join("Tools").join("Arcen"),
                    root.join("Tools").join("Arcen-moved"),
                ),
                (
                    prefix.clone(),
                    root.join("Tools").join("Arcen").join("Pier-moved"),
                ),
            ]
            .map(|(from, to)| fs::rename(&from, &to).is_ok());
            drop(hold);
            let released = fs::rename(root.join("Tools"), root.join("Tools-moved")).is_ok();
            let _ = fs::remove_dir_all(&root);
            assert_eq!(renamed, [false; 3], "a held folder was renamed");
            assert!(released, "the folders stay held after the hold is dropped");
        }

        #[test]
        fn a_link_swapped_in_during_the_walk_is_never_followed() {
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            let root = prefix_test_root("swap");
            // `a` flips between a real folder and a link to `elsewhere`,
            // both holding `b`, while the walk runs again and again.
            let real = root.join("a");
            let parked = root.join("a-parked");
            let elsewhere = root.join("elsewhere");
            let link = root.join("a-link");
            for dir in [real.join("b"), elsewhere.join("b")] {
                fs::create_dir_all(&dir).expect("create");
            }
            std::os::windows::fs::symlink_dir(&elsewhere, &link).expect("symlink");
            let prefix = real.join("b").join("Pier");
            let stop = AtomicBool::new(false);
            let swaps = AtomicUsize::new(0);
            let mut outcomes = Vec::new();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        // a -> parked, link -> a, then back; a held `a`
                        // cannot be moved.
                        if fs::rename(&real, &parked).is_err() {
                            continue;
                        }
                        if fs::rename(&link, &real).is_ok() {
                            swaps.fetch_add(1, Ordering::Relaxed);
                            std::thread::yield_now();
                            let _ = fs::rename(&real, &link);
                        }
                        if fs::rename(&parked, &real).is_err() {
                            break;
                        }
                    }
                });
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while std::time::Instant::now() < deadline {
                    let walked = crate::secure_fs::walk_to(
                        "--prefix",
                        &prefix,
                        crate::secure_fs::Above::Installer {
                            sddl: AclClass::PublicDirectory.sddl(),
                            instead: Place::Program.instead(),
                        },
                        false,
                    );
                    outcomes.push(walked.map(|(hold, _)| hold.held_paths()));
                }
                stop.store(true, Ordering::Relaxed);
            });
            let swapped = swaps.load(Ordering::Relaxed);
            let _ = fs::remove_dir(&link);
            let _ = fs::remove_dir(&real);
            let _ = fs::remove_dir_all(&root);
            assert!(swapped > 0, "the link was never swapped in");
            let comparable = |path: &Path| path.display().to_string().to_lowercase();
            let elsewhere = comparable(&elsewhere);
            for outcome in &outcomes {
                match outcome {
                    Ok(paths) => assert!(
                        paths
                            .iter()
                            .all(|path| !comparable(path).contains(&elsewhere)),
                        "the walk followed the link: {paths:?}"
                    ),
                    Err(error) => assert!(
                        !error.contains("opened as") && !error.contains("elsewhere"),
                        "the walk followed the link: {error}"
                    ),
                }
            }
        }

        #[test]
        fn a_folder_that_changes_after_it_is_checked_stops_the_next_write() {
            let root = prefix_test_root("recheck");
            let prefix = root.join("Tools").join("Arcen").join("Pier");
            let hold = secure_directory(
                &prefix_options(&root, &prefix),
                &prefix,
                AclClass::PublicDirectory,
                Place::Program,
            )
            .expect("installed");
            let before = hold.recheck();
            // An administrator, or a process acting for one, widens a
            // folder above the prefix while the installer works.
            run_ok(
                Command::new("icacls")
                    .arg(root.join("Tools"))
                    .args(["/grant", "*S-1-5-11:(D)"]),
            );
            let after = hold.recheck();
            drop(hold);
            let _ = fs::remove_dir_all(&root);
            before.expect("unchanged folders pass");
            let error = after.expect_err("a widened folder stops the next write");
            assert!(error.contains("S-1-5-11"), "{error}");
        }

        #[test]
        fn a_location_is_judged_as_typed_and_used_absolute() {
            let error = checked_location("--prefix", Path::new(r"\??\UNC\server\share\Pier"))
                .expect_err("an NT path is refused as typed");
            assert!(error.contains("network share"), "{error}");
            let absolute = checked_location("--prefix", Path::new(r"Arcen\Pier")).expect("local");
            assert!(absolute.is_absolute(), "{}", absolute.display());
        }

        #[test]
        fn an_install_folder_on_a_network_share_is_refused() {
            let root = prefix_test_root("unc");
            let name = root
                .file_name()
                .expect("name")
                .to_string_lossy()
                .into_owned();
            // The test root, reached through the administrative share.
            let shares = [
                PathBuf::from(format!(r"\\localhost\C$\{name}\Arcen\Pier")),
                PathBuf::from(format!(r"\\?\UNC\localhost\C$\{name}\Arcen\Pier")),
            ];
            let mut outcomes = Vec::new();
            for dir in &shares {
                for (class, place) in [
                    (AclClass::PublicDirectory, Place::Program),
                    (AclClass::SecretDirectory, Place::Data),
                ] {
                    let outcome =
                        secure_directory(&prefix_options(&root, dir), dir, class, place).map(drop);
                    outcomes.push((dir.display().to_string(), outcome));
                }
            }
            let made = root.join("Arcen").exists();
            let _ = fs::remove_dir_all(&root);
            for (dir, outcome) in outcomes {
                let error = outcome.expect_err(&format!("{dir} is refused"));
                assert!(error.contains("network share"), "{dir}: {error}");
            }
            assert!(!made, "a folder was created through the share");
        }

        #[test]
        fn the_installers_own_folder_held_open_is_never_to_be_deleted() {
            use std::os::windows::fs::OpenOptionsExt as _;
            let root = prefix_test_root("own");
            // The install directory itself (`C:\ProgramData\Arcen\tls`, say),
            // administrator-only, held open by another program.
            let tls = root.join("tls");
            crate::secure_fs::create_protected_dir(&tls, AclClass::SecretDirectory.sddl())
                .expect("create tls");
            let held = fs::OpenOptions::new()
                .access_mode(0x0001_0000)
                .share_mode(0x7)
                .custom_flags(0x0200_0000)
                .open(&tls)
                .expect("open tls for DELETE");
            let outcome = secure_directory(
                &prefix_options(&root, &tls),
                &tls,
                AclClass::SecretDirectory,
                Place::Data,
            )
            .map(drop);
            drop(held);
            let _ = fs::remove_dir_all(&root);
            let error = outcome.expect_err("a held folder is refused");
            assert!(error.contains("close it and run again"), "{error}");
            assert!(!error.contains("delete it (after"), "{error}");
        }

        #[test]
        fn a_preview_reads_nothing_below_an_install_directory() {
            let root = prefix_test_root("preview");
            // The prefix is a junction to someone else's folder, already
            // holding the payload's bytes: a preview must not look inside.
            let elsewhere = root.join("elsewhere");
            fs::create_dir(&elsewhere).expect("create elsewhere");
            fs::write(elsewhere.join("arcen-pier.exe"), b"same").expect("write");
            let prefix = root.join("Pier");
            junction(&prefix, &elsewhere);
            let preview = Options {
                dry_run: true,
                ..prefix_options(&root, &prefix)
            };
            let planned = atomic_write(&preview, &prefix.join("arcen-pier.exe"), b"same", false);
            let kept = fs::read(elsewhere.join("arcen-pier.exe")).expect("read");
            let _ = fs::remove_dir(&prefix);
            let _ = fs::remove_dir_all(&root);
            // An identical file found there would have been "unchanged".
            assert_eq!(planned, Ok(Payload::Previewed));
            assert_eq!(kept, b"same");
        }

        #[test]
        fn pins_are_read_only_from_the_tls_directory_itself() {
            let root = prefix_test_root("pins");
            let tls = root.join("tls");
            crate::secure_fs::create_protected_dir(&tls, AclClass::SecretDirectory.sddl())
                .expect("create tls");
            fs::write(tls.join("host.crt.sha256"), "AA:BB\n").expect("write pin");
            let elsewhere = root.join("elsewhere");
            fs::create_dir(&elsewhere).expect("create elsewhere");
            fs::write(elsewhere.join("planted"), "CC:DD\n").expect("write planted");
            std::os::windows::fs::symlink_file(elsewhere.join("planted"), tls.join("spki.sha256"))
                .expect("symlink");
            let canonical = canonical_tls_directory(&tls).expect("canonical");
            let own = crate::secure_fs::read_in_directory(&tls.join("host.crt.sha256"), &canonical);
            let planted = crate::secure_fs::read_in_directory(&tls.join("spki.sha256"), &canonical);
            let _ = fs::remove_file(tls.join("spki.sha256"));
            let _ = fs::remove_dir_all(&root);
            assert_eq!(own.expect("the directory's own pin"), "AA:BB\n");
            assert!(planted.is_err(), "a pin read through a link: {planted:?}");
        }

        #[test]
        fn a_payload_is_never_written_into_a_folder_it_would_have_to_create() {
            let root = prefix_test_root("payload");
            let missing = root.join("missing");
            let options = prefix_options(&root, &missing);
            let outcome = atomic_write(&options, &missing.join("arcen-pier.exe"), b"MZ", false);
            let made = missing.exists();
            let _ = fs::remove_dir_all(&root);
            assert!(
                outcome.is_err(),
                "a missing folder is never made by a payload write"
            );
            assert!(
                !made,
                "the payload write created its folder with an inherited ACL"
            );
        }

        #[test]
        fn a_refused_data_folder_names_the_default_data_folder() {
            let root = prefix_test_root("hint");
            let tools = root.join("Tools");
            fs::create_dir(&tools).expect("create Tools");
            let data = tools.join("Arcen");
            let outcome = secure_directory(
                &prefix_options(&root, &data),
                &data,
                AclClass::SecretDirectory,
                Place::Data,
            )
            .map(drop);
            let _ = fs::remove_dir_all(&root);
            let error = outcome.expect_err("refused");
            assert!(error.contains(r"C:\ProgramData\Arcen"), "{error}");
            assert!(!error.contains("Program Files"), "{error}");
        }

        #[test]
        fn the_folders_a_nested_prefix_needs_are_created_administrator_only() {
            let root = prefix_test_root("created");
            let prefix = root.join("Tools").join("Arcen").join("Pier");
            let outcome = secure_directory(
                &prefix_options(&root, &prefix),
                &prefix,
                AclClass::PublicDirectory,
                Place::Program,
            )
            .map(drop);
            let created: Vec<_> = [root.join("Tools"), root.join("Tools").join("Arcen")]
                .into_iter()
                .map(|dir| (dir.display().to_string(), read_sddl(&dir)))
                .collect();
            let _ = fs::remove_dir_all(&root);
            outcome.expect("the prefix is installed");
            for (dir, sddl) in created {
                let sddl = sddl.expect("read the created folder's ACL");
                assert!(sddl.starts_with("O:BA"), "{dir} owner: {sddl}");
                assert_acl_sddl(&dir, &sddl, AclClass::PublicDirectory)
                    .expect("protected at creation");
            }
        }

        #[test]
        fn the_default_install_folders_pass_and_are_left_as_they_are() {
            // Read only: this host's own install is never touched.
            for dir in [
                PathBuf::from(r"C:\Program Files\Arcen\Pier"),
                default_programdata(),
            ] {
                let above: Vec<_> = dir
                    .ancestors()
                    .skip(1)
                    .filter(|folder| folder.exists())
                    .map(|folder| (folder.to_path_buf(), read_sddl(folder).expect("read ACL")))
                    .collect();
                assert_eq!(
                    crate::secure_fs::ancestor_warning(&dir),
                    None,
                    "{}",
                    dir.display()
                );
                for (folder, before) in above {
                    assert_eq!(read_sddl(&folder).expect("read ACL"), before);
                }
            }
        }

        #[test]
        fn an_operators_tls_folder_is_warned_about_never_refused() {
            let root = prefix_test_root("operator");
            // `D:\certs`, the operator's own, inheriting "Modify" for users.
            let certs = root.join("certs");
            fs::create_dir_all(certs.join("tls")).expect("create certs");
            let before = read_sddl(&certs).expect("their ACL");
            let warning = crate::secure_fs::ancestor_warning(&certs.join("tls"));
            let outcome = install_tls_only(&tls_options(&certs));
            let after = read_sddl(&certs).expect("their ACL");
            let _ = fs::remove_dir_all(&root);
            outcome.expect("an operator's folder is not refused");
            let warning = warning.expect("a replaceable folder is named");
            assert!(
                warning.contains(&certs.display().to_string()) && warning.contains("S-1-5-11"),
                "{warning}"
            );
            assert_eq!(after, before, "the operator's folder was changed");
        }

        #[test]
        fn a_planted_junction_for_the_tls_directory_is_refused() {
            // A user made `tls` a junction to a folder they own, so the ACL
            // and the key would land there.
            let root = tls_test_root("junction");
            fs::remove_dir(root.join("tls")).expect("remove tls");
            let theirs = root.join("theirs");
            fs::create_dir(&theirs).expect("their folder");
            let before = read_sddl(&theirs).expect("their ACL");
            junction(&root.join("tls"), &theirs);
            let outcome = install_tls_only(&tls_options(&root));
            let planted: Vec<_> = fs::read_dir(&theirs)
                .expect("read their folder")
                .map(|entry| entry.expect("entry").file_name())
                .collect();
            let after = read_sddl(&theirs).expect("their ACL");
            let _ = fs::remove_dir(root.join("tls"));
            let _ = fs::remove_dir_all(&root);
            let error = outcome.expect_err("a junction is refused");
            assert!(error.contains("reparse point"), "{error}");
            assert!(
                planted.is_empty(),
                "written through the junction: {planted:?}"
            );
            assert_eq!(after, before, "their folder's ACL was changed");
        }

        #[test]
        fn a_tls_directory_owned_by_another_account_is_refused() {
            // Whoever owns the folder can change its ACL afterwards.
            let root = tls_test_root("foreign-owner");
            let tls = root.join("tls");
            run_ok(
                Command::new("icacls")
                    .arg(&tls)
                    .args(["/setowner", "*S-1-5-32-545"]),
            );
            let outcome = install_tls_only(&tls_options(&root));
            let key_written = tls.join("host.key").exists();
            let _ = fs::remove_dir_all(&root);
            let error = outcome.expect_err("a foreign-owned folder is refused");
            assert!(error.contains("is owned by S-1-5-32-545"), "{error}");
            assert!(!key_written);
        }

        #[test]
        fn a_staged_key_has_its_protected_dacl_from_creation() {
            // The folder hands Everyone read access to what is created in it;
            // the ACL step after creation is off, so only the creating call
            // can have protected the key.
            let root = tls_test_root("staged-dacl");
            let tls = root.join("tls");
            run_ok(
                Command::new("icacls")
                    .arg(&tls)
                    .args(["/grant", "*S-1-1-0:(OI)(CI)(R)"]),
            );
            let opts = tls_options(&root);
            let mut files = unprotected(&opts, &tls);
            files
                .stage("host.key", b"test key bytes", true)
                .expect("staged");
            let staged = tls.join(".host.key.staging");
            let sddl = read_sddl(&staged).expect("staged ACL");
            let _ = fs::remove_dir_all(&root);
            assert_acl_sddl(&staged.to_string_lossy(), &sddl, AclClass::SecretFile)
                .expect("SYSTEM and Administrators only, protected, from creation");
        }

        #[test]
        fn a_key_left_with_an_empty_dacl_is_still_repaired() {
            // What an interrupted earlier run can leave: a file nobody is
            // granted anything on. Its ACL is still set, as icacls did.
            let root = tls_test_root("empty-dacl");
            let key = root.join("tls").join("host.key");
            fs::write(&key, b"key").expect("key");
            run_ok(Command::new("icacls").arg(&key).arg("/inheritance:r"));
            let outcome = apply_acl(&tls_options(&root), &key, AclClass::SecretFile);
            let readable = fs::read(&key).is_ok();
            let _ = fs::remove_dir_all(&root);
            outcome.expect("repaired");
            assert!(readable);
        }

        #[test]
        fn a_junction_swapped_in_after_the_check_does_not_receive_the_key() {
            let root = tls_test_root("swap");
            let tls = root.join("tls");
            let opts = tls_options(&root);
            let mut files = unprotected(&opts, &tls);
            // Swapped once the directory has been checked.
            let theirs = root.join("theirs");
            fs::create_dir(&theirs).expect("their folder");
            fs::rename(&tls, root.join("tls-moved")).expect("move tls");
            junction(&tls, &theirs);
            let outcome = files.stage("host.key", b"test key bytes", true);
            let planted: Vec<_> = fs::read_dir(&theirs)
                .expect("read their folder")
                .map(|entry| entry.expect("entry").file_name())
                .collect();
            let _ = fs::remove_dir(&tls);
            let _ = fs::remove_dir_all(&root);
            let error = outcome.expect_err("a redirected stage is refused");
            assert!(error.contains("redirected"), "{error}");
            assert!(
                planted.is_empty(),
                "staged through the junction: {planted:?}"
            );
        }

        #[test]
        fn the_earlier_helpers_interrupted_run_is_refused_not_replaced() {
            // Its run died with the pinned pair moved aside: nothing in
            // place, so deciding now would make a new key.
            let root = tls_test_root("legacy-journal");
            let tls = root.join("tls");
            fs::write(tls.join(LEGACY_HELPER_JOURNAL), b"{}").expect("journal");
            fs::write(tls.join(".host.key.0123.backup"), b"pinned key").expect("backup");
            let error = ensure_tls(&tls_options(&root), &tls).expect_err("refused");
            assert!(error.contains("host-cert.transaction.json"), "{error}");
            assert!(!tls.join("host.key").exists());
            assert!(!tls.join("host.crt").exists());
            let _ = fs::remove_dir_all(&root);
        }

        #[test]
        fn the_installer_recovers_an_interrupted_transaction_before_it_decides() {
            // Through the installer itself (elevated: it applies ACLs).
            let root = tls_test_root("installer-recovers");
            let tls = root.join("tls");
            let opts = tls_options(&root);
            // Current and covering this machine, so the installer keeps it.
            let now = u64::try_from(OffsetDateTime::now_utc().unix_timestamp()).expect("now");
            let issued = issue_tls(
                ProvisioningAction::CreateNew,
                &subject_alt_names(),
                None,
                None,
                now,
            )
            .expect("issued");
            publish_tls(&mut unprotected(&opts, &tls), &issued, now, usize::MAX).expect("deploy");
            let before = tls_snapshot(&tls);
            plant_interrupted_transaction(&tls);
            ensure_tls(&opts, &tls).expect("recovers, then keeps the current pair");
            assert_eq!(tls_snapshot(&tls), before);
            let _ = fs::remove_dir_all(&root);
        }

        #[test]
        fn an_interrupted_transaction_is_recovered_before_the_install_decides() {
            // What a run leaves when it dies after moving the old files aside:
            // a prepared journal, the backups, a half-published certificate.
            // The next install puts the old pair back before deciding anything.
            let root = tls_test_root("interrupted");
            let tls = root.join("tls");
            let opts = tls_options(&root);
            deploy_pair(&opts, &tls);
            let before = tls_snapshot(&tls);
            let id = "4242-1800000000";
            fs::write(
                tls.join(".arcen-cert.transaction"),
                arcen_transport::cert_transaction::TransactionJournal::new(
                    id,
                    arcen_transport::cert_transaction::TransactionPhase::Prepared,
                    [true; 5],
                )
                .render(),
            )
            .expect("journal");
            for name in ["host.crt", "host.cert-sha256"] {
                fs::rename(
                    tls.join(name),
                    tls.join(arcen_transport::cert_transaction::backup_file_name(
                        id, name,
                    )),
                )
                .expect("back up");
            }
            fs::write(tls.join("host.crt"), b"half written").expect("half");

            cert_publication::recover(&mut unprotected(&opts, &tls)).expect("recovery");
            assert_eq!(tls_snapshot(&tls), before);
            let _ = fs::remove_dir_all(&root);
        }

        #[test]
        fn renewal_over_a_sec1_key_keeps_the_key_its_pin_and_every_name() {
            // rcgen over ring reads only PKCS #8: before the shared issuer,
            // reissuing over a key written by openssl failed with "reuse
            // existing TLS key", and a renewal dropped any name discovery no
            // longer found.
            let first = issue_tls(
                ProvisioningAction::CreateNew,
                &[
                    "pier.example.internal".to_string(),
                    "203.0.113.7".to_string(),
                ],
                None,
                None,
                NOW,
            )
            .expect("first");
            let sec1 = sec1_from_ring_pkcs8(first.new_key_pem.as_ref().expect("key"));
            for action in [
                ProvisioningAction::RenewPreservingKey,
                ProvisioningAction::AdoptAndRenew,
            ] {
                let renewed = issue_tls(
                    action,
                    &["pier.example.internal".to_string()],
                    Some(first.certificate_pem.as_bytes()),
                    Some(sec1.as_bytes()),
                    NOW + 86_400,
                )
                .expect("renewal over SEC1");
                assert!(
                    renewed.new_key_pem.is_none(),
                    "{action:?} keeps the key file"
                );
                assert_eq!(
                    arcen_transport::cert_marker::pins_from_pem(renewed.certificate_pem.as_bytes())
                        .expect("pins")
                        .spki,
                    arcen_transport::cert_marker::pins_from_pem(first.certificate_pem.as_bytes())
                        .expect("pins")
                        .spki,
                    "{action:?} keeps the SPKI pin"
                );
                assert!(arcen_transport::cert_marker::subject_alt_names_match_pem(
                    renewed.certificate_pem.as_bytes(),
                    &[
                        "DNS:pier.example.internal".to_string(),
                        "IP:203.0.113.7".to_string()
                    ]
                ));
            }
        }

        #[test]
        fn embedded_eventlog_source_contract_matches_installer_actions() {
            assert!(EVENTLOG_SOURCE_SCRIPT.contains("$script:EventSourceName = 'ArcenPier'"));
            assert!(EVENTLOG_SOURCE_SCRIPT.contains("$script:OwnershipMarkerName = 'ArcenOwned'"));
            assert!(
                EVENTLOG_SOURCE_SCRIPT
                    .contains("$script:OwnershipMarkerValue = 'arcen-pier-windows'")
            );
            assert!(EVENTLOG_SOURCE_SCRIPT.contains("$script:TypesSupportedValue = 7"));
            assert_eq!(EventLogSourceAction::Install.switch(), "-Install");
            assert_eq!(EventLogSourceAction::Uninstall.switch(), "-Uninstall");
        }

        #[test]
        fn embedded_usbip_win2_script_takes_what_the_installer_passes() {
            for parameter in [
                "[switch]$Install",
                "[switch]$Uninstall",
                "[string]$Setup",
                "[string]$Sha256",
                "[string]$Version",
                "[string]$StateDirectory",
            ] {
                assert!(USBIP_WIN2_SCRIPT.contains(parameter), "{parameter}");
            }
            assert!(USBIP_WIN2_SCRIPT.contains(&format!("'{USBIP_WIN2_MARKER}'")));
            assert_eq!(USBIP_WIN2_SHA256.len(), 64);
            assert!(USBIP_WIN2_ASSET.contains(USBIP_WIN2_VERSION));
        }

        /// A domain-joined host must answer to both names a person might type.
        ///
        /// This shipped broken: the FQDN was built from `USERDNSDOMAIN`, which
        /// is empty when the installer runs elevated without a domain user
        /// token. A domain-joined host's certificate then carried only its short
        /// name, so dialling the FQDN failed with
        /// `Verify return code: 62 (hostname mismatch)`.
        #[test]
        fn a_domain_joined_host_gets_both_the_short_name_and_the_fqdn() {
            let names = assemble_names(
                Some("PIER-WINDOWS"),
                Some("ad.example.internal"),
                Some("pier-windows.ad.example.internal"),
                &["127.0.0.1".to_string(), "203.0.113.12".to_string()],
            );
            assert!(names.contains(&"pier-windows".to_string()));
            assert!(names.contains(&"pier-windows.ad.example.internal".to_string()));
            assert!(names.contains(&"203.0.113.12".to_string()));
        }

        /// Either source alone is enough. If DNS cannot answer, the domain
        /// membership still yields the FQDN; if the machine reports no domain,
        /// the DNS answer still yields both forms.
        #[test]
        fn the_fqdn_survives_losing_either_discovery_source() {
            let domain_only = assemble_names(
                Some("PIER-WINDOWS"),
                Some("ad.example.internal"),
                None,
                &["127.0.0.1".to_string()],
            );
            assert!(domain_only.contains(&"pier-windows.ad.example.internal".to_string()));

            let dns_only = assemble_names(
                None,
                None,
                Some("pier-windows.ad.example.internal"),
                &["127.0.0.1".to_string()],
            );
            assert!(dns_only.contains(&"pier-windows.ad.example.internal".to_string()));
            assert!(dns_only.contains(&"pier-windows".to_string()));
        }

        /// A workgroup machine must not be given a name that resolves nowhere.
        ///
        /// `Win32_ComputerSystem.Domain` reads "WORKGROUP" when the machine is
        /// not domain-joined, so appending it blindly would mint
        /// `examplehost.workgroup`.
        #[test]
        fn a_workgroup_host_is_never_given_a_synthetic_domain_name() {
            let names = assemble_names(
                Some("EXAMPLEHOST"),
                Some("WORKGROUP"),
                Some("pier-windows.example.internal"),
                &["127.0.0.1".to_string(), "203.0.113.11".to_string()],
            );
            assert!(names.contains(&"pier-windows.example.internal".to_string()));
            assert!(
                !names.iter().any(|name| name.contains("workgroup")),
                "a workgroup name must never enter the certificate: {names:?}"
            );
        }

        /// Names are lowercased and de-duplicated, and localhost stays first.
        #[test]
        fn names_are_normalised_and_never_repeated() {
            let names = assemble_names(
                Some("Host"),
                Some("Example.Com"),
                Some("host.example.com."),
                &["127.0.0.1".to_string(), "127.0.0.1".to_string()],
            );
            let mut seen = names.clone();
            seen.sort();
            seen.dedup();
            assert_eq!(seen.len(), names.len(), "duplicate SAN entry: {names:?}");
            assert_eq!(names[0], "localhost");
            assert!(names.contains(&"host.example.com".to_string()));
            assert!(names.iter().all(|name| name == &name.to_ascii_lowercase()));
        }
    }
}

#[cfg(windows)]
fn windows_main() -> Result<(), String> {
    imp::run()
}
