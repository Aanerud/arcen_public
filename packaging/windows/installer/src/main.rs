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

/// Not `#[cfg(windows)]` for the same reason as `acl`: `--purge` must not
/// delete what is not the Pier's.
#[cfg_attr(not(windows), allow(dead_code))]
mod purge_scope;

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
        std::process::exit(if error.starts_with(imp::AUTOSTART_NOT_CONFIGURED) {
            imp::EXIT_AUTOSTART_NOT_CONFIGURED
        } else {
            1
        });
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
    use crate::scm_state::{BeforeReplace, ServiceQuery};
    use crate::service_outcome::{ServiceOutcome, finish_install};
    use arcen_session::install_lifecycle::{
        InstallEvent, InstallTransaction, ReplacedFile, RestoreStep, ServiceStartFailure,
        ServiceStartPolicy, ServiceStartStanding, ServiceStartVerdict, ServiceStartWatch,
        ServiceStatusReading,
    };

    /// How a registration that did not read back as written starts its
    /// error, so the failed install does not start that service again.
    const REGISTRATION_NOT_AS_WRITTEN: &str = "registration did not read back as written:";

    /// How the failure of an otherwise successful install starts when the
    /// service could not be set to start automatically: the Pier is
    /// installed and running, but would not return at the next reboot. Not
    /// a plain success, and not rolled back: the service is healthy.
    pub(crate) const AUTOSTART_NOT_CONFIGURED: &str =
        "installed, but not configured to start at boot:";

    /// The process exit code of [`AUTOSTART_NOT_CONFIGURED`], apart from the
    /// `1` of an install that failed.
    pub(crate) const EXIT_AUTOSTART_NOT_CONFIGURED: i32 = 3;

    thread_local! {
        /// Every installed file this install replaced or created, in order,
        /// so a failed upgrade can put the previous version back (#711 R4-11).
        static REPLACED: std::cell::RefCell<Vec<ReplacedFile<PathBuf>>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Records that `live` was replaced (its file moved to `previous`) or
    /// created (`previous: None`).
    fn record_replaced(live: &Path, previous: Option<&Path>) {
        REPLACED.with_borrow_mut(|replaced| {
            replaced.push(ReplacedFile {
                live: live.to_path_buf(),
                previous: previous.map(Path::to_path_buf),
            });
        });
    }

    /// The files this install replaced or created so far, and forgets them.
    fn take_replaced() -> Vec<ReplacedFile<PathBuf>> {
        REPLACED.with_borrow_mut(std::mem::take)
    }

    /// What a failed install did about the version it replaced.
    #[derive(Debug, PartialEq, Eq)]
    enum UpgradeRecovery {
        /// It replaced nothing it had found (a first install, or one whose
        /// files were all unchanged): its files stay for a retry.
        NothingToRestore,
        /// The service could not be stopped, so nothing was swapped back:
        /// the replaced files are still in `rollback\`.
        NotStopped(String),
        /// The service was stopped and every restore step was tried: each
        /// step's description and outcome, in the order they ran.
        Restored(Vec<(String, Result<(), String>)>),
    }

    impl UpgradeRecovery {
        /// Whether the previous version is back whole, so it may be started.
        fn complete(&self) -> bool {
            matches!(self, Self::Restored(steps) if steps.iter().all(|(_, outcome)| outcome.is_ok()))
        }
    }

    /// The start type an install leaves the service with (#771 review).
    /// The install holds an existing service at demand start from before
    /// the first file is replaced (so a killed installer leaves nothing that
    /// starts at the next reboot), and decides at the end:
    ///
    /// - a successful install sets automatic start, and only it does;
    /// - a failure whose files could not be made one release (the service
    ///   would not stop, or the restore is incomplete) keeps demand start;
    /// - a registration that did not read back as written keeps demand
    ///   start: restoring files does not undo `sc config`;
    /// - any other failure puts back the start type the install found
    ///   (`found`), so a service an earlier failure held stays held even
    ///   when this run's own restore is complete.
    ///
    /// `None`: there was no service before, and the one this install
    /// created keeps the demand start it was created with.
    fn start_type_after(
        succeeded: bool,
        found: Option<crate::scm_state::StartType>,
        recovery: &UpgradeRecovery,
        registration_wrong: bool,
    ) -> Option<crate::scm_state::StartType> {
        use crate::scm_state::StartType;
        if succeeded {
            return Some(StartType::Auto);
        }
        if registration_wrong {
            return Some(StartType::Demand);
        }
        match recovery {
            UpgradeRecovery::NotStopped(_) => Some(StartType::Demand),
            UpgradeRecovery::Restored(_) if !recovery.complete() => Some(StartType::Demand),
            UpgradeRecovery::NothingToRestore | UpgradeRecovery::Restored(_) => found,
        }
    }

    /// Puts back the version a failed install replaced (shared
    /// `restore_previous_version`). The service is stopped first, whatever
    /// state it is in (a new version still starting holds its executable);
    /// if it cannot be stopped, nothing is swapped. Every step is then tried
    /// and reported (#711 R4-11). The start type is decided afterwards
    /// ([`start_type_after`]).
    fn recover_failed_upgrade(
        replaced: &[ReplacedFile<PathBuf>],
        stop: impl FnOnce() -> Result<(), String>,
        mut apply: impl FnMut(&RestoreStep<PathBuf>) -> Result<(), String>,
    ) -> UpgradeRecovery {
        let Some(steps) = arcen_session::install_lifecycle::restore_previous_version(replaced)
        else {
            return UpgradeRecovery::NothingToRestore;
        };
        if let Err(error) = stop() {
            return UpgradeRecovery::NotStopped(error);
        }
        let steps: Vec<(String, Result<(), String>)> = steps
            .iter()
            .map(|step| {
                let described = match step {
                    RestoreStep::PutBack { previous, live } => {
                        format!("put back {} from {}", live.display(), previous.display())
                    }
                    RestoreStep::Remove { live } => format!("remove {}", live.display()),
                };
                (described, apply(step))
            })
            .collect();
        UpgradeRecovery::Restored(steps)
    }

    /// Sets the service's start type (`sc config <name> start= <type>`).
    fn set_start_type(opts: &Options, start: crate::scm_state::StartType) -> Result<(), String> {
        run_or_print(
            opts,
            Command::new("sc.exe")
                .arg("config")
                .arg(&opts.service_name)
                .arg("start=")
                .arg(start.sc_value()),
        )
    }

    /// Says how a failed install left the service's start type.
    fn report_start_type(
        opts: &Options,
        start: crate::scm_state::StartType,
        applied: &Result<(), String>,
    ) {
        match (start, applied) {
            (crate::scm_state::StartType::Demand, Ok(())) => println!(
                "{} is set to start on demand, so it will not start at the next reboot; a \
                 successful run of the installer sets it back to start automatically.",
                opts.service_name
            ),
            (crate::scm_state::StartType::Demand, Err(error)) => println!(
                "warning: {} could not be set to start on demand ({error}); it may start at the \
                 next reboot. Set it with `sc config {} start= demand` until the installer has \
                 run again.",
                opts.service_name, opts.service_name
            ),
            (start, Ok(())) => {
                if verbose() {
                    println!(
                        "service {} start type put back to {}",
                        opts.service_name,
                        start.sc_value()
                    );
                }
            }
            (start, Err(error)) => println!(
                "warning: {} could not be set back to start {} ({error})",
                opts.service_name,
                start.sc_value()
            ),
        }
    }

    /// One restore step on the file system.
    fn apply_restore_step(step: &RestoreStep<PathBuf>) -> Result<(), String> {
        match step {
            RestoreStep::PutBack { previous, live } => {
                remove_if_present(live)?;
                fs::rename(previous, live).map_err(|error| {
                    format!(
                        "move {} back to {}: {error}",
                        previous.display(),
                        live.display()
                    )
                })
            }
            RestoreStep::Remove { live } => remove_if_present(live),
        }
    }

    /// Says what [`recover_failed_upgrade`] did, file by file.
    fn report_recovery(opts: &Options, recovery: &UpgradeRecovery) {
        match recovery {
            UpgradeRecovery::NothingToRestore => {}
            UpgradeRecovery::NotStopped(error) => {
                println!(
                    "install failed, and {} could not be stopped ({error}), so nothing was put \
                     back: the replaced files are in {}. Stop {} and run the installer again.",
                    opts.service_name,
                    opts.programdata.join("rollback").display(),
                    opts.service_name
                );
            }
            UpgradeRecovery::Restored(steps) => {
                if recovery.complete() {
                    println!("install failed; the previous version is back:");
                } else {
                    println!(
                        "install failed, and the previous version could not be put back whole; \
                         {} is not started rather than run a mix of two releases. Run the \
                         installer again:",
                        opts.service_name
                    );
                }
                for (step, outcome) in steps {
                    match outcome {
                        Ok(()) => println!("  {step}: done"),
                        Err(error) => println!("  {step}: FAILED ({error})"),
                    }
                }
            }
        }
    }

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
        // Before anything is stopped or replaced: a service under this name
        // that is not the Arcen Pier is never touched (#711 R4-20).
        let found_start = check_existing_service(opts)?;
        run_install(&mut LiveInstall { opts }, found_start)
    }

    /// The machine operations [`run_install`] orders, apart so the order
    /// itself is tested (#771 review).
    trait InstallSteps {
        fn service_name(&self) -> &str;
        fn dry_run(&self) -> bool;
        fn query(&mut self) -> ServiceQuery;
        fn stop(&mut self) -> Result<(), String>;
        fn set_start(&mut self, start: crate::scm_state::StartType) -> Result<(), String>;
        fn install_files(&mut self) -> Result<(), String>;
        fn take_replaced(&mut self) -> Vec<ReplacedFile<PathBuf>>;
        fn apply(&mut self, step: &RestoreStep<PathBuf>) -> Result<(), String>;
        fn coming_up(&mut self) -> bool;
        fn start(&mut self) -> Result<ServiceOutcome, String>;
        fn report_recovery(&mut self, recovery: &UpgradeRecovery);
        fn report_start_type(
            &mut self,
            start: crate::scm_state::StartType,
            applied: &Result<(), String>,
        );
    }

    /// [`InstallSteps`] on this machine.
    struct LiveInstall<'a> {
        opts: &'a Options,
    }

    impl InstallSteps for LiveInstall<'_> {
        fn service_name(&self) -> &str {
            &self.opts.service_name
        }
        fn dry_run(&self) -> bool {
            self.opts.dry_run
        }
        fn query(&mut self) -> ServiceQuery {
            query_service(&self.opts.service_name)
        }
        fn stop(&mut self) -> Result<(), String> {
            stop_service_and_wait(self.opts)
        }
        fn set_start(&mut self, start: crate::scm_state::StartType) -> Result<(), String> {
            set_start_type(self.opts, start)
        }
        fn install_files(&mut self) -> Result<(), String> {
            take_replaced();
            install_files(self.opts)
        }
        fn take_replaced(&mut self) -> Vec<ReplacedFile<PathBuf>> {
            take_replaced()
        }
        fn apply(&mut self, step: &RestoreStep<PathBuf>) -> Result<(), String> {
            apply_restore_step(step)
        }
        fn coming_up(&mut self) -> bool {
            service_coming_up(&self.opts.service_name)
        }
        fn start(&mut self) -> Result<ServiceOutcome, String> {
            start_service(self.opts)
        }
        fn report_recovery(&mut self, recovery: &UpgradeRecovery) {
            report_recovery(self.opts, recovery);
        }
        fn report_start_type(
            &mut self,
            start: crate::scm_state::StartType,
            applied: &Result<(), String>,
        ) {
            report_start_type(self.opts, start, applied);
        }
    }

    /// Stops a live service (any state but stopped or absent), replaces the
    /// files, and on failure puts the previous version back and decides how
    /// the service starts ([`start_type_after`]). `found`: the existing
    /// service's start type (`None`: no service, or a preview).
    ///
    /// Windows will not let anyone replace a running executable, so an
    /// upgrade stops the service first, here, once, and puts it back at the
    /// end as it was found. Deliberately before the first `create_dir`: the
    /// guard that produced "refusing to replace ... without stopping it
    /// first" fires deep inside the file writes, after directories and ACLs
    /// have already been changed.
    fn run_install(
        steps: &mut dyn InstallSteps,
        found: Option<crate::scm_state::StartType>,
    ) -> Result<(), String> {
        let dry_run = steps.dry_run();
        let name = steps.service_name().to_owned();
        // Nothing is replaced until the service reads stopped or absent:
        // a service starting, stopping or paused may hold its executable as
        // surely as a running one, and one whose state cannot be read may be
        // running. Whether it is started again after a failure is a separate
        // question (`restart`).
        let restart_service = if dry_run {
            if let Ok(BeforeReplace::Stop { restart, .. }) =
                crate::scm_state::before_replace(&steps.query())
            {
                println!(
                    "dry-run: stop service {name} for the upgrade{}",
                    if restart { ", then start it again" } else { "" }
                );
            }
            false
        } else {
            match crate::scm_state::before_replace(&steps.query()).map_err(|error| {
                format!("service {name}: {error}; stop it and retry. Nothing was replaced")
            })? {
                BeforeReplace::Replace => false,
                BeforeReplace::Stop { state, restart } => {
                    println!(
                        "service {name} is {state:?}; stopping it to replace the installed files"
                    );
                    println!("any connected session will be disconnected");
                    steps.stop()?;
                    restart
                }
            }
        };
        // From before the first file is replaced until the install has
        // succeeded, an existing service starts only on demand, so a killed
        // or failed install never leaves a reboot starting a mix of releases
        // (#771 review). Set only once the stop succeeded: a stop that fails
        // above has changed nothing, start type included.
        if found.is_some() && !dry_run {
            if let Err(error) = steps.set_start(crate::scm_state::StartType::Demand) {
                if restart_service {
                    let _ = steps.start();
                }
                return Err(format!(
                    "hold {name} at demand start for the install: {error}; nothing was replaced"
                ));
            }
        }
        let outcome = steps.install_files();
        let replaced = steps.take_replaced();
        // A failed upgrade puts the version it replaced back before anything
        // starts again, so the service that comes back is the Pier that was
        // serving, not a mix of two releases (#711 R4-11).
        let recovery = if outcome.is_err() && !dry_run {
            let steps = std::cell::RefCell::new(&mut *steps);
            recover_failed_upgrade(
                &replaced,
                || steps.borrow_mut().stop(),
                |step| steps.borrow_mut().apply(step),
            )
        } else {
            UpgradeRecovery::NothingToRestore
        };
        steps.report_recovery(&recovery);
        // A registration that did not read back as written is neither
        // started nor left to start at the next reboot: what it would run
        // is not what the installer wrote, and the file restore does not
        // undo `sc config`.
        let registration_wrong = outcome
            .as_ref()
            .is_err_and(|error| error.starts_with(REGISTRATION_NOT_AS_WRITTEN));
        if !dry_run {
            if let Some(start) =
                start_type_after(outcome.is_ok(), found, &recovery, registration_wrong)
            {
                let applied = steps.set_start(start);
                if outcome.is_err() {
                    steps.report_start_type(start, &applied);
                } else if let Err(error) = applied {
                    // The files and the running service are fine, so nothing
                    // is undone or stopped; the install just must not read
                    // as plain success while a reboot would not start it.
                    return Err(format!(
                        "{AUTOSTART_NOT_CONFIGURED} {name} is installed and running, but \
                         could not be set to start automatically ({error}); it will not start \
                         at the next reboot. Set it with `sc config {name} start= auto`"
                    ));
                }
            }
        }
        // A successful install starts the service itself, at the end of
        // `install_files`. This only has to repair the failure case: leaving a
        // machine that was serving sessions with a stopped service, because an
        // unrelated later step failed, is a worse outcome than the failure,
        // but starting a mix of two releases is worse still.
        let restart = restart_service
            && outcome.is_err()
            && !registration_wrong
            && match &recovery {
                UpgradeRecovery::NothingToRestore => !steps.coming_up(),
                UpgradeRecovery::Restored(_) => recovery.complete(),
                UpgradeRecovery::NotStopped(_) => false,
            };
        if restart {
            println!("install failed; restarting service {name} as it was found");
            match steps.start() {
                Ok(ServiceOutcome::Running) => println!("service {name} is running again"),
                Ok(ServiceOutcome::NotRequested) => {}
                Ok(ServiceOutcome::NotRunning(failure)) => println!(
                    "warning: {name} did not come back after the failed install ({failure})"
                ),
                Err(error) => println!("warning: could not restart {name}: {error}"),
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
        record_replaced(config, Some(&preserved));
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
        // A service that is still starting refuses a stop request (1052) and
        // does not read as RUNNING, so stopping it straight away deleted a
        // service whose binary was still in use. `stop_and_wait` waits out
        // the start first, for as long as the SCM itself allows a start to
        // take. Only a service read as stopped or absent counts as stopped: a
        // query that failed leaves its state unknown, and a failed upgrade
        // must not swap files under a Pier that may still run.
        crate::scm_state::stop_and_wait(
            || query_service(&opts.service_name),
            || {
                let _ = Command::new("sc.exe")
                    .arg("stop")
                    .arg(&opts.service_name)
                    .stdout(std::process::Stdio::null())
                    .status();
            },
            || std::thread::sleep(std::time::Duration::from_millis(500)),
            60,
        )
        .map_err(|state| match state {
            ServiceQuery::Failed(error) => format!(
                "{} is not known to have stopped: its state could not be read ({error}); \
                 stop it and retry",
                opts.service_name
            ),
            state => format!(
                "{} did not stop within 30 seconds (state: {state:?}); stop it and retry",
                opts.service_name
            ),
        })
    }

    fn uninstall(opts: &Options) -> Result<(), String> {
        // Before anything is stopped or deleted: a --purge whose data
        // directory is not recognisably the Pier's is refused (R3-10). The
        // directory judged is pinned here and held until purge ends, so the
        // one judged is the one whose configuration is preserved and whose
        // entries are purged (R6-04).
        let purge_root = if opts.purge {
            pin_purge_root(opts)
                .map_err(|error| format!("{error}. Nothing was stopped or removed"))?
        } else {
            None
        };
        // R7-06: a purge whose data directory was absent at preflight holds
        // no pin, so no step reads that path: one that appears meanwhile was
        // never judged.
        let unpinned_purge = opts.purge && !opts.dry_run && purge_root.is_none();
        // Uninstall must tolerate any partial prior state. A previous run that
        // stopped halfway leaves the service already deleted, and treating
        // "service does not exist" as fatal aborts before the files are
        // removed, so retrying can never converge.
        if opts.dry_run || service_exists(&opts.service_name)? {
            // Before the first stop or delete: a service under this name
            // that is not this prefix's Arcen Pier is never stopped or
            // deleted (R2-16, R3-04).
            if opts.dry_run {
                println!(
                    "dry-run: stop and delete {} only if it starts {}{}",
                    opts.service_name,
                    opts.prefix.join("arcen-pier.exe").display(),
                    if opts.purge {
                        format!(
                            " and the configuration it reads (its --config, or the default) is {}",
                            opts.programdata.join("pier.json").display()
                        )
                    } else {
                        String::new()
                    }
                );
            } else {
                refuse_foreign_service_on_uninstall(opts)?;
            }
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
        if let Err(error) = unregister_eventlog_source(opts, unpinned_purge) {
            eprintln!(
                "warning: ArcenPier Event Log source removal failed; preserving the registry \
                 entry and continuing uninstall: {error}"
            );
        }
        if unpinned_purge {
            println!(
                "usbip-win2: {} was absent before uninstall began, so it holds no Arcen install \
                 marker; left as it is",
                opts.programdata.display()
            );
        } else if let Err(error) = uninstall_usbip_win2(opts) {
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
        if credential_provider.is_ok() && opts.purge {
            remove_installer_leftovers(opts)?;
        }
        if opts.purge {
            // R7-06: a data directory absent at preflight is not pinned;
            // one that appeared since is neither read nor reported purged.
            // Nothing to preserve from a directory that was absent.
            if unpinned_purge {
                refuse_unpinned_purge_root(opts)?;
            } else {
                preserve_config_before_purge(opts)?;
            }
            purge_programdata(opts, credential_provider.is_err(), purge_root)?;
        }
        if credential_provider.is_ok() {
            remove_prefix_then_purged_root(opts)?;
        }
        credential_provider
    }

    /// Removes the emptied prefix and its `Arcen` folder
    /// ([`remove_prefix_if_empty`]) only once purge has let go of the data
    /// directory: a `--programdata` that is that folder (or above it)
    /// cannot be removed while its pin denies deletion (R7-05). After a
    /// purge it then retries the data directory, which a prefix inside it
    /// kept from being removed (R8-03); only an empty one goes.
    fn remove_prefix_then_purged_root(opts: &Options) -> Result<(), String> {
        remove_prefix_if_empty(opts)?;
        if opts.purge {
            remove_dir_if_empty(opts, &opts.programdata)?;
        }
        Ok(())
    }

    /// Refuses to go on when `--programdata`, absent when uninstall pinned
    /// nothing ([`pin_purge_root`]), now exists, or cannot be read as
    /// absent: it was never judged, so nothing in it is read or removed and
    /// the purge is not reported done (R7-06).
    fn refuse_unpinned_purge_root(opts: &Options) -> Result<(), String> {
        if opts.dry_run {
            return Ok(());
        }
        match fs::symlink_metadata(&opts.programdata) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(format!(
                "{} appeared during uninstall after --purge found it absent; nothing in it was \
                 read or removed. Rerun --uninstall --purge to purge it",
                opts.programdata.display()
            )),
        }
    }

    /// What other Arcen products keep in `%ProgramData%\Arcen`: the Windows
    /// Deck's USB component (its state and prepared packages in `USB`, and
    /// the leftover list its uninstall writes beside it). `--purge` removes
    /// the Pier's state, never theirs.
    const OTHER_PRODUCTS_PROGRAMDATA: [&str; 2] = ["USB", "usb-component-uninstall.txt"];

    /// Refuses a `--purge` whose `--programdata` is a drive root,
    /// `%ProgramData%` itself, or a directory neither named `Arcen` nor
    /// holding the Pier's configuration or guide
    /// ([`crate::purge_scope::purge_root_refusal`]), or one that is, or
    /// lies under, a junction or link (R4-04). A `--programdata` that no
    /// longer exists is already purged: a rerun after a restart goes on to
    /// the prefix and the credential provider (R4-09).
    fn refuse_ambiguous_purge_root(opts: &Options) -> Result<(), String> {
        crate::secure_fs::refuse_reparse_chain(&opts.programdata)
            .map_err(|error| format!("refusing --purge: {error}"))?;
        if fs::symlink_metadata(&opts.programdata)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(());
        }
        let system_programdata = default_programdata()
            .parent()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        // A marker is a plain file, never a link to one (R5-02).
        let marked = crate::purge_scope::PURGE_MARKERS.iter().any(|marker| {
            fs::symlink_metadata(opts.programdata.join(marker))
                .is_ok_and(|metadata| metadata.is_file())
        });
        match crate::purge_scope::purge_root_refusal(
            &opts.programdata.display().to_string(),
            &system_programdata,
            marked,
        ) {
            Some(reason) => Err(format!(
                "refusing --purge: {reason}; pass the --programdata the Pier was \
                 installed with"
            )),
            None => Ok(()),
        }
    }

    /// Pins `--programdata`, if it exists, and judges it while held
    /// ([`refuse_ambiguous_purge_root`]), before uninstall does anything
    /// irreversible (R6-04). The handle does not share deletion, so the
    /// folder judged, and every folder above it, stays in place until
    /// [`purge_programdata`] lets go. `None`: a dry run, or a data
    /// directory that is already gone (R4-09).
    fn pin_purge_root(opts: &Options) -> Result<Option<crate::secure_fs::Pinned>, String> {
        if opts.dry_run {
            refuse_ambiguous_purge_root(opts)?;
            return Ok(None);
        }
        crate::secure_fs::refuse_reparse_chain(&opts.programdata)
            .map_err(|error| format!("refusing --purge: {error}"))?;
        if fs::symlink_metadata(&opts.programdata)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(None);
        }
        let held = crate::secure_fs::Pinned::directory(&opts.programdata)
            .map_err(|error| format!("refusing --purge: {error}"))?;
        refuse_ambiguous_purge_root(opts)?;
        Ok(Some(held))
    }

    /// Deletes only the Pier's own entries under `--programdata`
    /// ([`crate::purge_scope::is_pier_owned`]), takes only the Pier's files
    /// from the folders an operator's directory may share (R4-03), keeps
    /// everything else, and removes the directory itself only once it is
    /// then empty (R3-10). The directory is opened as a plain folder at its
    /// own path and held, so neither it nor a folder above it can be
    /// swapped for a junction while it is judged and its entries are
    /// deleted (R4-04, R5-04). Every entry must be of the kind the Pier
    /// writes under its name (R5-02), and a link is never followed.
    /// `prefix_pending`: the credential provider is still in the prefix,
    /// so one marker stays for the rerun the restart calls for (R4-09).
    /// `held`: the directory as [`pin_purge_root`] pinned and judged it
    /// before uninstall began (R6-04); `None` when it was already gone.
    fn purge_programdata(
        opts: &Options,
        prefix_pending: bool,
        held: Option<crate::secure_fs::Pinned>,
    ) -> Result<(), String> {
        if opts.dry_run {
            refuse_ambiguous_purge_root(opts)?;
            println!(
                "dry-run: purge the Pier's own entries in {}, keep anything else there, and \
                 remove it only if it is then empty",
                opts.programdata.display()
            );
            return Ok(());
        }
        let Some(held) = held else {
            return refuse_unpinned_purge_root(opts);
        };
        // R5-04: judged again while held, so the folder judged is the one
        // purged.
        refuse_ambiguous_purge_root(opts)?;
        let entries = match fs::read_dir(&opts.programdata) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("read {}: {error}", opts.programdata.display())),
        };
        // The marker files go last: they are what lets a rerun of an
        // interrupted purge recognise a data directory not named `Arcen`.
        let mut markers = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("read {}: {e}", opts.programdata.display()))?;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let file_type = entry
                .file_type()
                .map_err(|e| format!("inspect {}: {e}", path.display()))?;
            if file_type.is_symlink() {
                println!("purge: kept {} (a link, not followed)", path.display());
                continue;
            }
            let is_dir = file_type.is_dir();
            if !is_dir
                && crate::purge_scope::PURGE_MARKERS
                    .iter()
                    .any(|marker| name.eq_ignore_ascii_case(marker))
            {
                markers.push(path);
                continue;
            }
            if !crate::purge_scope::is_pier_owned(&name, is_dir, &[USBIP_WIN2_ASSET]) {
                let owner = if OTHER_PRODUCTS_PROGRAMDATA
                    .iter()
                    .any(|other| name.eq_ignore_ascii_case(other))
                {
                    "another Arcen product"
                } else {
                    "not the Pier's"
                };
                println!("purge: kept {} ({owner})", path.display());
                continue;
            }
            if is_dir && crate::purge_scope::is_shared_folder(&name) {
                purge_shared_folder(opts, &path, &[&*name])?;
            } else if is_dir {
                remove_dir_all(opts, &path)?;
            } else {
                remove_file(opts, &path)?;
            }
        }
        // R4-09: while LogonUI still pins the credential provider, the
        // rerun after the restart must still recognise a data directory
        // not named `Arcen`. The guide stays in preference to the
        // configuration, which must not outlive the purge.
        let named_arcen = opts
            .programdata
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("Arcen"));
        if prefix_pending && !named_arcen {
            markers.sort_by_key(|marker| {
                marker
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case("pier-administration.md"))
            });
            if let Some(kept) = markers.pop() {
                println!(
                    "purge: kept {} until the credential provider is removed; rerun after the \
                     restart",
                    kept.display()
                );
            }
        }
        for marker in &markers {
            remove_file(opts, marker)?;
        }
        drop(held);
        remove_dir_if_empty(opts, &opts.programdata)
    }

    /// Takes the Pier's files from `path`, the shared folder `folder` below
    /// `--programdata`, and from its Pier subfolders
    /// ([`crate::purge_scope::in_shared_folder`]), keeps everything else and
    /// any link, and removes the folder only once it is then empty (R4-03).
    /// The folder is opened as itself, never through a link, and held until
    /// its entries are deleted, so neither it nor a folder above it can be
    /// swapped meanwhile (R5-04).
    fn purge_shared_folder(opts: &Options, path: &Path, folder: &[&str]) -> Result<(), String> {
        if fs::symlink_metadata(path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(());
        }
        let held = crate::secure_fs::Pinned::directory(path)
            .map_err(|error| format!("refusing --purge: {error}"))?;
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("read {}: {error}", path.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("read {}: {e}", path.display()))?;
            let child = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|e| format!("inspect {}: {e}", child.display()))?;
            if file_type.is_symlink() {
                println!("purge: kept {} (a link, not followed)", child.display());
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            match crate::purge_scope::in_shared_folder(
                folder,
                &name,
                file_type.is_dir(),
                &[USBIP_WIN2_ASSET],
            ) {
                crate::purge_scope::SharedEntry::Remove => remove_file(opts, &child)?,
                crate::purge_scope::SharedEntry::Descend => {
                    let mut below: Vec<&str> = folder.to_vec();
                    below.push(&*name);
                    purge_shared_folder(opts, &child, &below)?;
                }
                crate::purge_scope::SharedEntry::Keep => {
                    println!("purge: kept {} (not the Pier's)", child.display());
                }
            }
        }
        // The held handle does not share deletion: let go before removing.
        drop(held);
        remove_dir_if_empty(opts, path)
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
        // A plain file in the pinned root, never a link's target (R6-04).
        if !fs::symlink_metadata(&config).is_ok_and(|metadata| metadata.is_file()) {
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
        if executable {
            let state = query_service(&opts.service_name);
            if !state.stopped_or_absent() {
                return Err(format!(
                    "service {} is not known to be stopped ({state:?}); refusing to replace {} \
                     without stopping it first",
                    opts.service_name,
                    path.display()
                ));
            }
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
            record_replaced(path, Some(&backup));
        } else {
            record_replaced(path, None);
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

    /// `%ProgramData%\Arcen`, the installer's own data root and the one the
    /// Pier reads when its command line names none: resolved from HKLM as
    /// the Pier resolves it (`hosts/windows/src/paths.rs`), never from the
    /// installer's environment (R5-05).
    fn default_programdata() -> PathBuf {
        crate::secure_fs::program_data().join("Arcen")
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

    /// Refuses a service under the Pier's name that is not the Arcen Pier,
    /// before the install stops or replaces anything, and names a Pier set
    /// to run as another account, which `register_service` repairs. Returns
    /// the existing Pier's start type (`None`: no service, or a preview).
    fn check_existing_service(
        opts: &Options,
    ) -> Result<Option<crate::scm_state::StartType>, String> {
        if opts.dry_run || !service_exists(&opts.service_name)? {
            return Ok(None);
        }
        let identity = crate::scm_state::native::Service::identity(&opts.service_name)?;
        match crate::scm_state::existing_service(&identity) {
            crate::scm_state::ExistingService::Pier => Ok(Some(identity.start_type)),
            crate::scm_state::ExistingService::PierUnderAccount { account } => {
                println!(
                    "service {} runs as {account}; the Pier must run as LocalSystem to read \
                     the signed-in users' sessions, so this install sets it back",
                    opts.service_name
                );
                Ok(Some(identity.start_type))
            }
            crate::scm_state::ExistingService::Foreign { image } => Err(format!(
                "a service named {} already exists and starts {image}, not the Arcen Pier; \
                 this installer will not change it. Remove that service, or install the Pier \
                 under another name with --service-name",
                opts.service_name
            )),
        }
    }

    /// Refuses to uninstall a service under the Pier's name that is not this
    /// uninstall's Pier: something else, or a Pier whose executable is not
    /// `<prefix>\arcen-pier.exe` (another prefix's Pier, R3-04), or, with
    /// `--purge`, one whose configuration is not `<programdata>\pier.json`
    /// ([`crate::scm_state::uninstall_target`]). A Pier set to run as another
    /// account is still the Pier and is removed.
    fn refuse_foreign_service_on_uninstall(opts: &Options) -> Result<(), String> {
        let identity = crate::scm_state::native::Service::identity(&opts.service_name)?;
        let image = opts.prefix.join("arcen-pier.exe").display().to_string();
        let config = opts
            .purge
            .then(|| opts.programdata.join("pier.json").display().to_string());
        // R4-05: the file the Pier reads when its command line names none
        // (`hosts/windows/src/paths.rs`).
        let default_config = default_programdata()
            .join("pier.json")
            .display()
            .to_string();
        crate::scm_state::uninstall_target(&identity, &image, config.as_deref(), &default_config)
            .map_err(|reason| {
                format!(
                    "the service {} {reason}; uninstall will not stop or delete it, and removed \
                     nothing. Pass the --prefix and --programdata that Pier was installed with, \
                     or its own --service-name, or remove that service yourself",
                    opts.service_name
                )
            })
    }

    fn register_service(opts: &Options, config: &Path) -> Result<(), String> {
        let binary_path = format!(
            "\"{}\" service --config \"{}\"",
            opts.prefix.join("arcen-pier.exe").display(),
            config.display()
        );
        if service_exists(&opts.service_name)? {
            // `check_existing_service` refused anything but the Pier. A
            // repair also sets its account back to LocalSystem: an existing
            // service kept whatever account it was given (#711 R4-20).
            run_or_print(
                opts,
                Command::new("sc.exe")
                    .arg("config")
                    .arg(&opts.service_name)
                    .arg("binPath=")
                    .arg(&binary_path)
                    .arg("obj=")
                    .arg("LocalSystem"),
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
                    .arg("demand")
                    .arg("obj=")
                    .arg("LocalSystem"),
            )?;
        }
        detail!(
            "service {} BinaryPathName: {}",
            opts.service_name,
            binary_path
        );
        if !opts.dry_run {
            registration_read_back(
                &opts.service_name,
                crate::scm_state::native::Service::identity(&opts.service_name),
                &binary_path,
            )?;
        }
        set_preshutdown_timeout(opts)
    }

    /// Checks the registration this install just wrote against what the
    /// service control manager reads back. A readback that failed is as
    /// unverified as one that read back wrong: both start with
    /// [`REGISTRATION_NOT_AS_WRITTEN`], so a failed upgrade keeps the
    /// service at demand start and does not start it again.
    fn registration_read_back(
        service_name: &str,
        registered: Result<crate::scm_state::ServiceIdentity, String>,
        binary_path: &str,
    ) -> Result<(), String> {
        registered
            .map_err(|error| format!("it could not be read back: {error}"))
            .and_then(|identity| crate::scm_state::verify_registered(&identity, binary_path))
            .map_err(|error| {
                format!("{REGISTRATION_NOT_AS_WRITTEN} service {service_name}: {error}")
            })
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

    /// `unpinned_purge`: the data directory was absent when a purge began,
    /// so its installed script is never run; this installer's own is
    /// (R7-06).
    fn unregister_eventlog_source(opts: &Options, unpinned_purge: bool) -> Result<(), String> {
        if opts.staging() && !opts.force {
            println!("staging mode: skipped live ArcenPier Event Log source registry removal");
            return Ok(());
        }
        let installed_script = opts.programdata.join(EVENTLOG_SOURCE_SCRIPT_NAME);
        // A preview reads nothing below the data directory.
        if !unpinned_purge && (opts.dry_run || installed_script.is_file()) {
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

    /// One `sc.exe query` of `name` ([`crate::scm_state::classify_query`]).
    fn query_service(name: &str) -> ServiceQuery {
        match Command::new("sc.exe").arg("query").arg(name).output() {
            Ok(output) => crate::scm_state::classify_query(
                output.status.code(),
                &String::from_utf8_lossy(&output.stdout),
            ),
            Err(error) => ServiceQuery::Failed(format!("run sc.exe query: {error}")),
        }
    }

    /// Whether a service named `name` exists. Only
    /// `ERROR_SERVICE_DOES_NOT_EXIST` is "no": any other failed query is an
    /// error, so an unreadable service is never mistaken for a free name and
    /// the foreign-service check is never skipped.
    fn service_exists(name: &str) -> Result<bool, String> {
        match query_service(name) {
            ServiceQuery::Present(_) => Ok(true),
            ServiceQuery::Absent => Ok(false),
            ServiceQuery::Failed(error) => Err(format!("query service {name}: {error}")),
        }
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

        /// `--purge` deletes the Pier's state in ProgramData, and the configuration is the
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

            let held = pin_purge_root(&opts).expect("pin");
            preserve_config_before_purge(&opts).expect("preserve config");
            purge_programdata(&opts, false, held).expect("purge programdata");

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

            let held = pin_purge_root(&opts).expect("pin");
            purge_programdata(&opts, false, held).expect("purge programdata");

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

        /// R3-10: purge takes only the Pier's entries, keeps an operator's
        /// file and the directory it is in, and refuses a data directory
        /// that is not recognisably the Pier's before it deletes anything.
        #[test]
        fn purge_takes_only_the_piers_entries_from_a_recognised_root() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-purge-scope-{}-{unique}",
                std::process::id()
            ));
            let options = |programdata: PathBuf| Options {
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

            let shared = root.join("Shared");
            fs::create_dir_all(shared.join("logs")).expect("create shared");
            fs::write(shared.join("notes.txt"), b"x").expect("write notes");
            assert!(
                pin_purge_root(&options(shared.clone()))
                    .is_err_and(|error| error.contains("not named Arcen"))
            );
            assert!(
                shared.join("logs").exists(),
                "a refused purge deletes nothing"
            );

            fs::write(shared.join("pier.json"), b"{}").expect("write config");
            fs::write(shared.join(".pier.json.new-77"), b"{}").expect("write stray");
            let marked = options(shared.clone());
            let held = pin_purge_root(&marked).expect("pin");
            purge_programdata(&marked, false, held).expect("purge a marked root");
            let left: Vec<_> = fs::read_dir(&shared)
                .expect("the directory stays while it holds another file")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(left, ["notes.txt"]);

            let _ = fs::remove_dir_all(&root);
        }

        /// R4-03, R4-09: a shared `logs` gives up only the Pier's logs; a
        /// purge whose credential provider is still pinned keeps the guide
        /// for the rerun, and that rerun, and one after the directory is
        /// gone, completes.
        #[test]
        fn purge_keeps_an_operators_logs_and_a_marker_for_the_rerun() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-purge-rerun-{}-{unique}",
                std::process::id()
            ));
            let shared = root.join("Shared");
            fs::create_dir_all(shared.join("logs").join("sessions")).expect("create logs");
            fs::write(shared.join("logs").join("backup.log"), b"x").expect("write own log");
            fs::write(shared.join("logs").join("arcen-pier.log"), b"x").expect("write pier log");
            fs::write(
                shared
                    .join("logs")
                    .join("sessions")
                    .join("arcen-session-agent-01234567-89ab-cdef-8123-456789abcdef.log"),
                b"x",
            )
            .expect("write agent log");
            fs::write(shared.join("pier.json"), b"{}").expect("write config");
            fs::write(shared.join("pier-administration.md"), b"x").expect("write guide");
            let opts = Options {
                prefix: root.join("prefix"),
                programdata: shared.clone(),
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

            let held = pin_purge_root(&opts).expect("pin");
            purge_programdata(&opts, true, held).expect("purge with the provider pinned");
            let mut left: Vec<_> = fs::read_dir(&shared)
                .expect("read shared")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            left.sort();
            assert_eq!(left, ["logs", "pier-administration.md"]);
            let logs: Vec<_> = fs::read_dir(shared.join("logs"))
                .expect("read logs")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(logs, ["backup.log"]);

            let held = pin_purge_root(&opts).expect("pin the rerun");
            purge_programdata(&opts, false, held).expect("the rerun after the restart");
            assert!(!shared.join("pier-administration.md").exists());
            assert!(shared.join("logs").join("backup.log").exists());

            let gone = Options {
                programdata: root.join("Gone"),
                ..opts
            };
            refuse_ambiguous_purge_root(&gone).expect("an absent directory is already purged");
            let held = pin_purge_root(&gone).expect("an absent directory pins nothing");
            assert!(held.is_none());
            purge_programdata(&gone, false, held).expect("nothing left to purge");
            // R7-06: one that appears after the absent preflight is never
            // reported purged.
            fs::create_dir_all(gone.programdata.join("logs")).expect("reappear");
            assert!(
                purge_programdata(&gone, false, None).is_err_and(|error| error.contains("Rerun"))
            );
            assert!(gone.programdata.join("logs").exists());

            let _ = fs::remove_dir_all(&root);
        }

        /// R7-05: a `--programdata` that is the prefix's `Arcen` folder is
        /// removed with the prefix once purge has let go of its pin, in
        /// the order `uninstall` runs them.
        #[test]
        fn a_data_directory_that_holds_the_prefix_goes_after_purge() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-purge-vendor-{}-{unique}",
                std::process::id()
            ));
            let programdata = root.join("Arcen");
            fs::create_dir_all(programdata.join("Pier")).expect("create prefix");
            fs::write(programdata.join("pier.json"), b"{}").expect("write config");
            let opts = Options {
                prefix: programdata.join("Pier"),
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

            let held = pin_purge_root(&opts).expect("pin");
            purge_programdata(&opts, false, held).expect("purge");
            remove_prefix_if_empty(&opts).expect("remove the prefix and its Arcen folder");
            assert!(!programdata.exists());

            let _ = fs::remove_dir_all(&root);
        }

        /// R8-03: a marked data directory not named `Arcen` that holds the
        /// prefix goes once the prefix has; a rerun would refuse it,
        /// emptied of its markers.
        #[test]
        fn a_marked_data_directory_that_holds_the_prefix_goes_after_it() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-purge-tail-{}-{unique}",
                std::process::id()
            ));
            let programdata = root.join("PierData");
            fs::create_dir_all(programdata.join("Pier")).expect("create prefix");
            fs::write(programdata.join("pier.json"), b"{}").expect("write config");
            let opts = Options {
                prefix: programdata.join("Pier"),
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

            let held = pin_purge_root(&opts).expect("pin");
            purge_programdata(&opts, false, held).expect("purge");
            assert!(programdata.exists(), "the prefix keeps it until it goes");
            remove_prefix_then_purged_root(&opts).expect("remove the prefix, then the root");
            assert!(!programdata.exists());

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

        /// #711 R4-11: a failed upgrade puts the files it replaced back, and
        /// removes the ones it added, before anything starts again. Before,
        /// the replaced files stayed in `rollback\` and the half-installed
        /// version was restarted.
        #[test]
        fn a_failed_upgrade_puts_the_previous_files_back() -> Result<(), Box<dyn std::error::Error>>
        {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let root = std::env::temp_dir().join(format!(
                "arcen-windows-installer-restore-{}-{unique}",
                std::process::id()
            ));
            let prefix = root.join("prefix");
            let programdata = root.join("programdata");
            fs::create_dir_all(&prefix)?;
            fs::create_dir_all(programdata.join("rollback"))?;
            let opts = Options {
                prefix: prefix.clone(),
                programdata: programdata.clone(),
                dry_run: false,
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
            let kept = prefix.join("pier-administration.md");
            let added = prefix.join("NOTICE");
            fs::write(&kept, b"previous guide")?;

            take_replaced();
            atomic_write_with_acl(&opts, &kept, b"new guide", false, AclClass::PublicFile)?;
            atomic_write_with_acl(&opts, &added, b"new notice", false, AclClass::PublicFile)?;
            let replaced = take_replaced();
            assert_eq!(replaced.len(), 2, "{replaced:?}");
            assert_eq!(fs::read(&kept)?, b"new guide");

            let recovery = recover_failed_upgrade(&replaced, || Ok(()), apply_restore_step);
            assert!(recovery.complete(), "{recovery:?}");
            assert_eq!(fs::read(&kept)?, b"previous guide");
            assert!(!added.exists(), "a file the upgrade added is removed");
            assert_eq!(
                fs::read_dir(programdata.join("rollback"))?.count(),
                0,
                "the moved-aside file went back"
            );
            // A first install found nothing to put back.
            assert_eq!(
                recover_failed_upgrade(
                    &[ReplacedFile {
                        live: added.clone(),
                        previous: None,
                    }],
                    || Ok(()),
                    apply_restore_step,
                ),
                UpgradeRecovery::NothingToRestore
            );
            let _ = fs::remove_dir_all(&root);
            Ok(())
        }

        /// #771 review: only a successful install sets automatic start. A
        /// failure whose files are not one release keeps demand start; any
        /// other failure puts back the start type it found, so a service an
        /// earlier failure held at demand start stays held when this run's
        /// own restore is complete (its unchanged files were never recorded).
        #[test]
        fn only_a_successful_install_sets_automatic_start() {
            use crate::scm_state::StartType;
            let complete = UpgradeRecovery::Restored(vec![("remove NOTICE".to_owned(), Ok(()))]);
            let partial = UpgradeRecovery::Restored(vec![(
                "put back arcen-pier.exe".to_owned(),
                Err("Access is denied.".to_owned()),
            )]);
            let not_stopped = UpgradeRecovery::NotStopped("still starting".to_owned());
            for found in [None, Some(StartType::Auto), Some(StartType::Demand)] {
                for recovery in [&UpgradeRecovery::NothingToRestore, &complete, &partial] {
                    assert_eq!(
                        start_type_after(true, found, recovery, false),
                        Some(StartType::Auto)
                    );
                }
                assert_eq!(
                    start_type_after(false, found, &not_stopped, false),
                    Some(StartType::Demand)
                );
                assert_eq!(
                    start_type_after(false, found, &partial, false),
                    Some(StartType::Demand)
                );
            }
            // The re-run case: an earlier failure held the service; this run
            // fails after registration with a complete restore of its own.
            assert_eq!(
                start_type_after(false, Some(StartType::Demand), &complete, false),
                Some(StartType::Demand)
            );
            assert_eq!(
                start_type_after(
                    false,
                    Some(StartType::Demand),
                    &UpgradeRecovery::NothingToRestore,
                    false
                ),
                Some(StartType::Demand)
            );
            assert_eq!(
                start_type_after(false, Some(StartType::Auto), &complete, false),
                Some(StartType::Auto),
                "a working Pier whose restore is complete starts as before"
            );
            assert_eq!(
                start_type_after(false, None, &complete, false),
                None,
                "a service this install created keeps its demand start"
            );
            // A registration that did not read back as written: the file
            // restore does not undo `sc config`, so it never starts again.
            for recovery in [&UpgradeRecovery::NothingToRestore, &complete] {
                assert_eq!(
                    start_type_after(false, Some(StartType::Auto), recovery, true),
                    Some(StartType::Demand)
                );
            }
        }

        /// A recorded [`InstallSteps`] for [`run_install`]: what each step
        /// answers, and the order the steps ran in.
        struct FakeInstall {
            name: String,
            state: ServiceQuery,
            stop: Result<(), String>,
            install: Result<(), String>,
            set_auto: Result<(), String>,
            replaced: Vec<ReplacedFile<PathBuf>>,
            calls: Vec<String>,
        }

        impl FakeInstall {
            fn new(install: Result<(), String>) -> Self {
                Self {
                    name: "ArcenPier".to_owned(),
                    state: ServiceQuery::Present(Some(crate::scm_state::ScmState::Running)),
                    stop: Ok(()),
                    install,
                    set_auto: Ok(()),
                    replaced: Vec::new(),
                    calls: Vec::new(),
                }
            }
        }

        impl InstallSteps for FakeInstall {
            fn service_name(&self) -> &str {
                &self.name
            }
            fn dry_run(&self) -> bool {
                false
            }
            fn query(&mut self) -> ServiceQuery {
                self.calls.push("query".to_owned());
                self.state.clone()
            }
            fn stop(&mut self) -> Result<(), String> {
                self.calls.push("stop".to_owned());
                self.stop.clone()
            }
            fn set_start(&mut self, start: crate::scm_state::StartType) -> Result<(), String> {
                self.calls.push(format!("start={}", start.sc_value()));
                match start {
                    crate::scm_state::StartType::Auto => self.set_auto.clone(),
                    _ => Ok(()),
                }
            }
            fn install_files(&mut self) -> Result<(), String> {
                self.calls.push("install".to_owned());
                self.install.clone()
            }
            fn take_replaced(&mut self) -> Vec<ReplacedFile<PathBuf>> {
                std::mem::take(&mut self.replaced)
            }
            fn apply(&mut self, _step: &RestoreStep<PathBuf>) -> Result<(), String> {
                self.calls.push("restore".to_owned());
                Ok(())
            }
            fn coming_up(&mut self) -> bool {
                false
            }
            fn start(&mut self) -> Result<ServiceOutcome, String> {
                self.calls.push("service-start".to_owned());
                Ok(ServiceOutcome::Running)
            }
            fn report_recovery(&mut self, _recovery: &UpgradeRecovery) {}
            fn report_start_type(
                &mut self,
                _start: crate::scm_state::StartType,
                _applied: &Result<(), String>,
            ) {
            }
        }

        /// #771 review: a stop that fails changes nothing, start type
        /// included; the hold comes only after the stop succeeded, before
        /// any file is replaced.
        #[test]
        fn a_failed_stop_leaves_the_start_type_alone() {
            use crate::scm_state::StartType;
            let mut install = FakeInstall::new(Ok(()));
            install.stop = Err("did not stop within 30 seconds".to_owned());
            assert!(run_install(&mut install, Some(StartType::Auto)).is_err());
            assert_eq!(install.calls, ["query", "stop"]);

            let mut install = FakeInstall::new(Ok(()));
            install.state = ServiceQuery::Failed("sc query failed".to_owned());
            assert!(run_install(&mut install, Some(StartType::Auto)).is_err());
            assert_eq!(install.calls, ["query"]);

            let mut install = FakeInstall::new(Ok(()));
            assert_eq!(run_install(&mut install, Some(StartType::Auto)), Ok(()));
            assert_eq!(
                install.calls,
                ["query", "stop", "start=demand", "install", "start=auto"],
                "held after the stop, automatic only after success"
            );
        }

        /// R2-03: a service starting, stopping or paused is stopped before
        /// any file is replaced, like a running one; one whose state cannot
        /// be read stops the install before anything changes. Only a service
        /// that was running or coming up is started again after a failure.
        #[test]
        fn every_live_state_is_stopped_before_files_are_replaced() {
            use crate::scm_state::{ScmState, StartType};
            for state in [
                ScmState::StartPending,
                ScmState::StopPending,
                ScmState::Paused,
            ] {
                let mut install = FakeInstall::new(Ok(()));
                install.state = ServiceQuery::Present(Some(state));
                assert_eq!(run_install(&mut install, Some(StartType::Auto)), Ok(()));
                assert_eq!(
                    install.calls,
                    ["query", "stop", "start=demand", "install", "start=auto"],
                    "{state:?}"
                );
            }

            let mut install = FakeInstall::new(Ok(()));
            install.state = ServiceQuery::Present(None);
            assert!(run_install(&mut install, Some(StartType::Auto)).is_err());
            assert_eq!(install.calls, ["query"], "unreadable: nothing changed");

            let mut install = FakeInstall::new(Ok(()));
            install.state = ServiceQuery::Present(Some(ScmState::Stopped));
            assert_eq!(run_install(&mut install, Some(StartType::Auto)), Ok(()));
            assert_eq!(
                install.calls,
                ["query", "start=demand", "install", "start=auto"],
                "a stopped service is not stopped again"
            );

            for (state, restarted) in [
                (ScmState::StartPending, true),
                (ScmState::StopPending, false),
            ] {
                let mut install = FakeInstall::new(Err("write failed".to_owned()));
                install.state = ServiceQuery::Present(Some(state));
                assert!(run_install(&mut install, Some(StartType::Auto)).is_err());
                assert_eq!(
                    install
                        .calls
                        .last()
                        .is_some_and(|call| call == "service-start"),
                    restarted,
                    "{state:?}: {:?}",
                    install.calls
                );
            }
        }

        /// A successful install whose final `start= auto` fails is a
        /// distinct failure, not success: the service is installed and
        /// running but would not start at the next reboot. Nothing is
        /// stopped, restored or started again afterwards.
        #[test]
        fn a_failed_automatic_start_is_a_distinct_failure_that_leaves_the_service_running() {
            use crate::scm_state::StartType;
            let mut install = FakeInstall::new(Ok(()));
            install.set_auto = Err("sc config failed: access denied".to_owned());
            let error = run_install(&mut install, Some(StartType::Auto))
                .err()
                .unwrap_or_default();
            assert!(error.starts_with(AUTOSTART_NOT_CONFIGURED), "{error}");
            assert!(error.contains("access denied"), "{error}");
            assert!(error.contains("sc config ArcenPier start= auto"), "{error}");
            assert_eq!(
                install.calls,
                ["query", "stop", "start=demand", "install", "start=auto"],
                "the healthy service is left as the install started it"
            );
        }

        /// #771 review: a registration that did not read back as written is
        /// not restarted and is left at demand start, though the files went
        /// back whole.
        #[test]
        fn a_registration_not_as_written_stays_at_demand_start() {
            use crate::scm_state::StartType;
            let mut install = FakeInstall::new(Err(format!(
                "{REGISTRATION_NOT_AS_WRITTEN} service ArcenPier: it runs as \".\\\\artist\""
            )));
            install.replaced = replaced_by_an_upgrade();
            assert!(run_install(&mut install, Some(StartType::Auto)).is_err());
            assert_eq!(
                install.calls,
                [
                    "query",
                    "stop",
                    "start=demand",
                    "install",
                    "stop",
                    "restore",
                    "restore",
                    "restore",
                    "start=demand"
                ],
                "restored, held, not started"
            );

            let mut install = FakeInstall::new(Err("validate kept config: invalid".to_owned()));
            install.replaced = replaced_by_an_upgrade();
            assert!(run_install(&mut install, Some(StartType::Auto)).is_err());
            assert_eq!(
                install.calls[install.calls.len() - 2..],
                ["start=auto", "service-start"],
                "any other failure with a complete restore runs as found"
            );
        }

        /// B3: a registration that could not be read back is unverified,
        /// like one that read back wrong: held at demand start, not started.
        #[test]
        fn a_registration_that_could_not_be_read_back_stays_at_demand_start() {
            use crate::scm_state::StartType;
            let error = registration_read_back(
                "ArcenPier",
                Err("QueryServiceConfigW failed: access denied".to_owned()),
                "\"C:\\Program Files\\Arcen\\arcen-pier.exe\" service",
            )
            .err()
            .unwrap_or_default();
            assert!(error.starts_with(REGISTRATION_NOT_AS_WRITTEN), "{error}");
            assert!(error.contains("could not be read back"), "{error}");
            assert!(error.contains("access denied"), "{error}");

            let mut install = FakeInstall::new(Err(error));
            install.replaced = replaced_by_an_upgrade();
            assert!(run_install(&mut install, Some(StartType::Auto)).is_err());
            assert_eq!(
                install.calls[install.calls.len() - 2..],
                ["restore", "start=demand"],
                "restored, held, not started"
            );
        }

        /// #771 review: no registration sets automatic start; a new service
        /// is created at demand start, and only `start_type_after` sets it.
        #[test]
        fn registration_never_sets_automatic_start() -> Result<(), String> {
            let source = include_str!("main.rs");
            let production =
                &source[..source.find("#[cfg(test)]\n    mod tests").ok_or("tests")?];
            let register = production
                .find("fn register_service(opts: &Options, config: &Path)")
                .ok_or("register_service")?;
            let body = &production[register..];
            let body = &body[..body.find("\n    }\n").ok_or("its end")?];
            assert!(!body.contains(".arg(\"auto\")"), "{body}");
            assert!(body.contains(".arg(\"demand\")"), "{body}");
            Ok(())
        }

        /// The files a failed upgrade replaced, as `install_files` records
        /// them: the Pier and its config moved aside, a document added.
        fn replaced_by_an_upgrade() -> Vec<ReplacedFile<PathBuf>> {
            vec![
                ReplacedFile {
                    live: PathBuf::from(r"C:\Arcen\arcen-pier.exe"),
                    previous: Some(PathBuf::from(r"C:\Data\rollback\arcen-pier.exe.pre-1")),
                },
                ReplacedFile {
                    live: PathBuf::from(r"C:\Data\pier.json"),
                    previous: Some(PathBuf::from(r"C:\Data\rollback\pier.json.pre-1")),
                },
                ReplacedFile {
                    live: PathBuf::from(r"C:\Data\NOTICE"),
                    previous: None,
                },
            ]
        }

        /// #771 review: a service that cannot be stopped (a new version
        /// stuck starting holds its executable) gets no file swapped back,
        /// and stays at demand start (`start_type_after`).
        #[test]
        fn an_upgrade_whose_service_cannot_be_stopped_swaps_nothing() {
            let mut applied = 0;
            let recovery = recover_failed_upgrade(
                &replaced_by_an_upgrade(),
                || Err("ArcenPier did not stop within 30 seconds".to_owned()),
                |_| {
                    applied += 1;
                    Ok(())
                },
            );
            assert_eq!(applied, 0, "nothing is swapped under a running service");
            assert_eq!(
                recovery,
                UpgradeRecovery::NotStopped("ArcenPier did not stop within 30 seconds".to_owned())
            );
            assert!(!recovery.complete());
            assert_eq!(
                start_type_after(
                    false,
                    Some(crate::scm_state::StartType::Auto),
                    &recovery,
                    false
                ),
                Some(crate::scm_state::StartType::Demand)
            );
        }

        /// #771 review: a new version still starting is stopped before any
        /// file is put back, every step is tried, and a step that fails is
        /// reported, leaving the restore incomplete: nothing restarts, and
        /// the service stays at demand start.
        #[test]
        fn a_pending_start_is_stopped_before_the_previous_version_goes_back() {
            let order = std::cell::RefCell::new(Vec::new());
            let recovery = recover_failed_upgrade(
                &replaced_by_an_upgrade(),
                || {
                    order.borrow_mut().push("stop".to_owned());
                    Ok(())
                },
                |step| {
                    order.borrow_mut().push(format!("{step:?}"));
                    Ok(())
                },
            );
            let order = order.into_inner();
            assert_eq!(order.len(), 4, "{order:?}");
            assert_eq!(order[0], "stop");
            assert!(
                order[1].starts_with("Remove"),
                "last change first: {order:?}"
            );
            assert!(recovery.complete());

            let mut calls = 0;
            let partial = recover_failed_upgrade(
                &replaced_by_an_upgrade(),
                || Ok(()),
                |step| {
                    calls += 1;
                    match step {
                        RestoreStep::PutBack { live, .. } if live.ends_with("arcen-pier.exe") => {
                            Err("Access is denied. (os error 5)".to_owned())
                        }
                        _ => Ok(()),
                    }
                },
            );
            assert_eq!(calls, 3, "every step is tried");
            let UpgradeRecovery::Restored(steps) = &partial else {
                panic!("{partial:?}");
            };
            assert_eq!(steps.len(), 3, "every step is tried");
            assert_eq!(
                steps.iter().filter(|(_, outcome)| outcome.is_err()).count(),
                1
            );
            assert!(steps[2].0.contains("arcen-pier.exe"), "{steps:?}");
            assert!(!partial.complete());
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
