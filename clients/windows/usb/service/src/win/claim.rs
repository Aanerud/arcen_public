// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Carries out the shared claim journal (`arcen_usb_bridge::winusb_package`):
//! trust, stage, distrust and bind at claim; restore, unstage and distrust at
//! release; every step recorded before it runs, and whatever a crash left
//! undone at service start.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use arcen_usb_bridge::winusb_package::{
    ClaimJournal, PriorDriver, ReleaseStep, TabletModel, is_arcen_package, is_plain_inf_name,
    is_published_oem_inf,
};

use super::{devices, trust};

/// A prepared, signed package for one tablet model, as `arcen-usb-prepare`
/// left it under the component's directory.
#[derive(Debug, Clone)]
pub(crate) struct Package {
    pub(crate) model: TabletModel,
    pub(crate) inf: PathBuf,
    pub(crate) certificate: Vec<u8>,
    pub(crate) thumbprint: String,
}

impl Package {
    /// Loads the package for `model` from `packages`.
    pub(crate) fn load(packages: &Path, model: TabletModel) -> Result<Self, String> {
        let name = model.package_name();
        let dir = packages.join(&name);
        let inf = dir.join(format!("{name}.inf"));
        let cat = dir.join(format!("{name}.cat"));
        if !inf.is_file() || !cat.is_file() {
            return Err(format!("{name} is not prepared"));
        }
        let cer = dir.join(format!("{name}.cer"));
        // Everything that leads to machine trust or a driver install must
        // come from an administrator (`arcen-usb-prepare`), not a user.
        for path in [
            packages,
            dir.as_path(),
            inf.as_path(),
            cat.as_path(),
            cer.as_path(),
        ] {
            super::common::require_trusted(path)?;
        }
        // The INF may only ever bind the in-box WinUSB to this model.
        let text = read_utf16(&inf)?;
        let expected = arcen_usb_bridge::winusb_package::winusb_inf(
            model,
            arcen_usb_bridge::winusb_package::InfDate {
                year: 2000,
                month: 1,
                day: 1,
            },
        );
        if without_driver_ver(&text) != without_driver_ver(&expected) {
            return Err(format!(
                "{name}.inf is not the Arcen WinUSB INF for this model"
            ));
        }
        let certificate =
            std::fs::read(&cer).map_err(|error| format!("{name} certificate: {error}"))?;
        let thumbprint = trust::thumbprint(&certificate)?;
        Ok(Self {
            model,
            inf,
            certificate,
            thumbprint,
        })
    }

    /// Every model with a prepared package.
    pub(crate) fn prepared_models(packages: &Path) -> Vec<TabletModel> {
        let Ok(entries) = std::fs::read_dir(packages) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                TabletModel::from_package_name(&entry.file_name().to_string_lossy())
            })
            .collect()
    }
}

fn read_utf16(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let body = bytes
        .strip_prefix(&[0xff, 0xfe])
        .ok_or("the INF is not UTF-16LE")?;
    let units: Vec<u16> = body
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16(&units).map_err(|_| "the INF is not valid UTF-16".to_owned())
}

fn without_driver_ver(inf: &str) -> String {
    inf.lines()
        .filter(|line| !line.trim_start().starts_with("DriverVer"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The instances live sessions hold, behind the one lock every journal
/// change takes: sessions run on their own threads, and a claim, a release
/// and a recovery each load, change and save the journal (and act on the
/// drivers it records), so they never interleave.
static JOURNAL_LOCK: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Exclusive use of the claim journal, and the instances live sessions
/// hold (`claim` adds one, `release_held` drops it).
pub(crate) struct Exclusive(MutexGuard<'static, Vec<String>>);

/// Waits for exclusive use of the claim journal.
pub(crate) fn exclusive() -> Exclusive {
    Exclusive(JOURNAL_LOCK.lock().unwrap_or_else(PoisonError::into_inner))
}

impl Exclusive {
    #[cfg(test)]
    fn is_live(&self, instance: &str) -> bool {
        self.0
            .iter()
            .any(|live| live.eq_ignore_ascii_case(instance))
    }
}

/// The journalled claims no live session holds: a crashed session's.
fn stale_instances(state: &ClaimJournal, live: &[String]) -> Vec<String> {
    state
        .claims
        .iter()
        .filter(|claim| {
            !live
                .iter()
                .any(|instance| instance.eq_ignore_ascii_case(&claim.instance_id))
        })
        .map(|claim| claim.instance_id.clone())
        .collect()
}

/// The journal file and its write-ahead discipline.
#[derive(Debug, Clone)]
pub(crate) struct Journal {
    path: PathBuf,
    /// Off only in tests, whose journal lives in a temporary directory.
    check_trust: bool,
}

impl Journal {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            check_trust: true,
        }
    }

    /// The recorded claims. Only a journal that does not exist is empty
    /// (#715, R6-03): one that cannot be read, or that does not parse, is
    /// refused and left exactly as it is, so no recovery or release treats
    /// it as one that recorded nothing (and then overwrites the only record
    /// of the drivers to put back), and no new claim is made until it is
    /// repaired or removed.
    ///
    /// # Errors
    ///
    /// The journal cannot be read or does not parse.
    pub(crate) fn load(&self) -> Result<ClaimJournal, String> {
        // A journal a user could have written is not acted on.
        if self.check_trust
            && self.path.exists()
            && super::common::require_trusted(&self.path).is_err()
        {
            let _ = std::fs::rename(&self.path, self.path.with_extension("json.untrusted"));
            return Ok(ClaimJournal::default());
        }
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                format!(
                    "the claim journal {} does not parse ({error}); it is kept as it is and \
                     not acted on, and no device is claimed until it is repaired or removed",
                    self.path.display()
                )
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(ClaimJournal::default())
            }
            Err(error) => Err(format!(
                "the claim journal {} cannot be read ({error}); it is not acted on",
                self.path.display()
            )),
        }
    }

    /// Writes the journal so that a crash never leaves a half-written file,
    /// and durably before the driver change it records runs: the new file's
    /// contents are flushed, then it replaces the old one write-through.
    pub(crate) fn save(&self, journal: &ClaimJournal) -> Result<(), String> {
        use std::io::Write as _;
        let text = serde_json::to_vec_pretty(journal).map_err(|error| error.to_string())?;
        let temporary = self.path.with_extension("json.new");
        std::fs::File::create(&temporary)
            .and_then(|mut file| {
                file.write_all(&text)?;
                file.sync_all()
            })
            .and_then(|()| replace_durably(&temporary, &self.path))
            .map_err(|error| format!("write claim journal {}: {error}", self.path.display()))
    }
}

/// Moves `from` over `to` and returns only once the move is on disk.
fn replace_durably(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both paths are NUL-terminated wide strings that outlive the
    // call.
    unsafe {
        MoveFileExW(
            windows::core::PCWSTR(from.as_ptr()),
            windows::core::PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|error| std::io::Error::other(error.to_string()))
}

/// How long Windows may take to restart the device on `WinUSB`.
const BIND_WAIT: Duration = Duration::from_secs(10);

/// Swaps one device instance to `WinUSB` and returns its `WinUSB` device
/// path; the instance is then live until it is released. On any failure the
/// claim is released again before returning.
pub(crate) fn claim(
    held: &mut Exclusive,
    journal: &Journal,
    package: &Package,
    instance: &str,
) -> Result<String, String> {
    if let Some(reason) = super::common::system_refusal() {
        return Err(reason);
    }
    let prior = devices::driver_inf(instance)?;
    let prior_is_arcen = prior
        .as_deref()
        .and_then(devices::store_folder)
        .is_some_and(|folder| is_arcen_package(&folder));
    let hardware_ids = devices::hardware_ids(instance)?;
    let mut state = journal.load()?;
    state
        .begin(
            instance,
            &hardware_ids,
            package.model,
            prior.map(|inf| PriorDriver { inf }),
            prior_is_arcen,
            &package.thumbprint,
        )
        .map_err(|refusal| refusal.to_string())?;
    journal.save(&state)?;
    let outcome = bind(journal, &mut state, package, instance);
    if let Err(error) = outcome {
        let undo = release_held(held, journal, instance);
        return Err(match undo {
            Ok(()) => error,
            Err(undo) => format!("{error}; and putting the device back failed: {undo}"),
        });
    }
    let started = Instant::now();
    loop {
        if let Some(path) = devices::interface_path(&super::winusb::INTERFACE_GUID, instance) {
            held.0.push(instance.to_owned());
            return Ok(path);
        }
        if started.elapsed() > BIND_WAIT {
            let _ = release_held(held, journal, instance);
            // Windows restarts a device on its new driver only when no
            // application holds it open.
            return Err(format!(
                "{} the device did not restart on WinUSB; an application on this PC may hold it",
                arcen_usb_bridge::component_ipc::IN_USE_PREFIX
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn bind(
    journal: &Journal,
    state: &mut ClaimJournal,
    package: &Package,
    instance: &str,
) -> Result<(), String> {
    let record =
        |state: &mut ClaimJournal,
         change: &dyn Fn(&mut arcen_usb_bridge::winusb_package::ClaimRecord)| {
            if let Some(claim) = state.record_mut(instance) {
                change(claim);
            }
            journal.save(state)
        };
    record(state, &|claim| claim.trust_added = true)?;
    trust::add(&package.certificate)?;
    record(state, &|claim| claim.staging = true)?;
    let staged = devices::stage(&package.inf);
    let removed = trust::remove(&package.thumbprint);
    let published = staged?;
    if !is_published_oem_inf(&published) {
        return Err(format!("staging returned an unexpected name {published}"));
    }
    record(state, &|claim| {
        claim.published_inf = Some(published.clone());
    })?;
    removed?;
    record(state, &|claim| claim.trust_added = false)?;
    record(state, &|claim| claim.bound = true)?;
    let inf = super::system_root()
        .ok_or("no Windows directory")?
        .join("INF")
        .join(&published);
    let installed = devices::install_on(instance, &inf)?;
    if installed.ends_with("(reboot requested)") {
        // The device could not be restarted: an application holds it.
        return Err(format!(
            "{} Windows could not restart the device on WinUSB; an application on this PC holds it",
            arcen_usb_bridge::component_ipc::IN_USE_PREFIX
        ));
    }
    Ok(())
}

/// Puts one instance back as the journal says. Each step that succeeds is
/// recorded; the instance is forgotten only when nothing is left, so a
/// failed step is retried by the next recovery.
pub(crate) fn release(journal: &Journal, instance: &str) -> Result<(), String> {
    release_held(&mut exclusive(), journal, instance)
}

/// [`release`] for a caller that holds the journal already.
pub(crate) fn release_held(
    held: &mut Exclusive,
    journal: &Journal,
    instance: &str,
) -> Result<(), String> {
    // No session holds it any more, whatever the outcome: a step that
    // fails is the next recovery's.
    held.0.retain(|live| !live.eq_ignore_ascii_case(instance));
    let mut state = journal.load()?;
    let plan = state.release_plan(instance);
    let errors = run(journal, &mut state, &plan);
    if errors.is_empty() {
        state.finish(instance);
    } else {
        state.prune();
    }
    journal.save(&state)?;
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Undoes whatever a previous run left: journalled claims first, then any
/// staged Arcen package and any Arcen certificate the journal does not know
/// about (a crash between a step and its record).
pub(crate) fn recover(journal: &Journal) -> Vec<String> {
    recover_held(&mut exclusive(), journal)
}

/// Whether the journal records a claim no live session holds.
pub(crate) fn has_stale_claims(held: &Exclusive, journal: &Journal) -> bool {
    // A journal that cannot be read is a recovery still to do: recovery
    // reports it.
    journal
        .load()
        .map_or(true, |state| !stale_instances(&state, &held.0).is_empty())
}

/// [`recover`] for a caller that holds the journal: with no live session it
/// is the whole recovery; otherwise only the claims no live session holds
/// are released (a live session's claim, package and trust stay).
pub(crate) fn recover_held(held: &mut Exclusive, journal: &Journal) -> Vec<String> {
    if !held.0.is_empty() {
        let state = match journal.load() {
            Ok(state) => state,
            Err(error) => return vec![error],
        };
        return stale_instances(&state, &held.0)
            .into_iter()
            .map(|instance| match release_held(held, journal, &instance) {
                Ok(()) => format!("recovered {instance} from the claim journal"),
                Err(error) => format!("recovering {instance}: {error}"),
            })
            .collect();
    }
    // Nothing is released, saved or swept on a journal that cannot be read:
    // which packages and drivers it records is unknown.
    let mut state = match journal.load() {
        Ok(state) => state,
        Err(error) => return vec![error],
    };
    let mut log = Vec::new();
    let plan = state.recovery_plan();
    if !plan.is_empty() {
        log.push(format!(
            "recovering {} step(s) from the claim journal",
            plan.len()
        ));
        log.extend(run(journal, &mut state, &plan));
    }
    state.prune();
    if let Err(error) = journal.save(&state) {
        log.push(error);
    }
    let in_use: Vec<String> = state
        .claims
        .iter()
        .filter_map(|claim| claim.published_inf.clone())
        .collect();
    for published in
        devices::published_with_prefix(arcen_usb_bridge::winusb_package::PACKAGE_PREFIX)
    {
        if in_use
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&published))
        {
            continue;
        }
        log.push(match unstage(&published) {
            Ok(()) => format!("removed a leftover staged package {published}"),
            Err(error) => error,
        });
    }
    for thumbprint in trust::arcen_leftovers() {
        log.push(match trust::remove(&thumbprint) {
            Ok(()) => format!("removed a leftover Arcen certificate {thumbprint}"),
            Err(error) => format!("could not remove leftover certificate {thumbprint}: {error}"),
        });
    }
    log
}

/// Removes everything the component ever put on this PC — for the
/// installer's uninstall step, after the service has stopped: the journal's
/// recovery, every staged Arcen package (`/uninstall`, so instances get their
/// own driver back), every Arcen certificate in `Root` and
/// `TrustedPublisher` (the caller removes the component directory through
/// its held parent). Returns the log and the leftovers found by re-checking
/// each kind afterwards (empty = clean).
pub(crate) fn uninstall(journal: Option<&Journal>) -> (Vec<String>, Vec<String>) {
    // A folder the component never used (no journal: it, or the Arcen above
    // it, is not trusted) is not gone through at all.
    let mut log = journal.map(recover).unwrap_or_default();
    for published in
        devices::published_with_prefix(arcen_usb_bridge::winusb_package::PACKAGE_PREFIX)
    {
        log.push(match unstage(&published) {
            Ok(()) => format!("removed staged package {published}"),
            Err(error) => error,
        });
    }
    for thumbprint in trust::arcen_leftovers() {
        if let Err(error) = trust::remove(&thumbprint) {
            log.push(error);
        }
    }
    let mut leftovers: Vec<String> =
        devices::published_with_prefix(arcen_usb_bridge::winusb_package::PACKAGE_PREFIX)
            .into_iter()
            .map(|published| format!("staged package {published}"))
            .collect();
    leftovers.extend(
        trust::arcen_leftovers()
            .into_iter()
            .map(|thumbprint| format!("trusted certificate {thumbprint}")),
    );
    (log, leftovers)
}

/// Runs release steps in order, recording each success in the journal and
/// continuing past failures so that the trust entries are always removed;
/// returns the failures.
fn run(journal: &Journal, state: &mut ClaimJournal, steps: &[ReleaseStep]) -> Vec<String> {
    let mut errors = Vec::new();
    for step in steps {
        let outcome = match step {
            ReleaseStep::RestoreDriver { instance_id, inf } => restore(instance_id, inf),
            ReleaseStep::UnstagePackage { published_inf } => unstage(published_inf),
            ReleaseStep::UnstageModel { model } => {
                let mut failures = Vec::new();
                for published in devices::published_with_prefix(&model.package_name()) {
                    if let Err(error) = unstage(&published) {
                        failures.push(error);
                    }
                }
                if failures.is_empty() {
                    Ok(())
                } else {
                    Err(failures.join("; "))
                }
            }
            ReleaseStep::Distrust { thumbprint } => trust::remove(thumbprint),
        };
        match outcome {
            Ok(()) => {
                state.mark_done(step);
                if let Err(error) = journal.save(state) {
                    errors.push(error);
                }
            }
            Err(error) => errors.push(error),
        }
    }
    errors
}

fn restore(instance: &str, inf: &str) -> Result<(), String> {
    if !is_plain_inf_name(inf) {
        return Err(format!("refusing to restore from {inf:?}"));
    }
    let path = super::system_root()
        .ok_or("no Windows directory")?
        .join("INF")
        .join(inf);
    match devices::install_on(instance, &path) {
        Ok(_) => Ok(()),
        // An unplugged tablet gets its own driver when it returns, because
        // the package is about to leave the store.
        Err(error) if error.contains("open device") => Ok(()),
        Err(error) => Err(error),
    }
}

/// `pnputil /delete-driver <oemN.inf> /uninstall`: removes the package and
/// reinstalls the next-best driver on any instance still using it.
fn unstage(published: &str) -> Result<(), String> {
    if !is_published_oem_inf(published) {
        return Err(format!("refusing to delete {published:?}"));
    }
    if !devices::store_folder(published).is_some_and(|folder| is_arcen_package(&folder)) {
        // Gone already, or not ours: never delete another vendor's package.
        return Ok(());
    }
    let pnputil = super::system_root()
        .ok_or("no Windows directory")?
        .join("System32")
        .join("pnputil.exe");
    let status = std::process::Command::new(pnputil)
        .args(["/delete-driver", published, "/uninstall"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|error| format!("run pnputil: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "pnputil /delete-driver {published} failed ({status})"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal_of(instances: &[&str]) -> ClaimJournal {
        let mut journal = ClaimJournal::default();
        let model = TabletModel {
            vendor_id: 0xffff,
            product_id: 0xa2d1,
        };
        for instance in instances {
            journal
                .begin(
                    instance,
                    &[r"USB\VID_FFFF&PID_A2D1&REV_0100".to_owned()],
                    model,
                    None,
                    false,
                    "00",
                )
                .expect("a claim record");
        }
        journal
    }

    /// #715 R6-03: a journal that does not parse is not the empty journal.
    /// Releasing a device against it fails and leaves the file exactly as it
    /// was (on main the release found nothing to undo, reported success and
    /// overwrote the only record of the driver to put back); recovery
    /// reports it instead of acting; and only a journal that does not exist
    /// is empty.
    #[test]
    fn a_journal_that_does_not_parse_is_kept_and_never_acted_on() {
        let dir =
            std::env::temp_dir().join(format!("arcen-claim-malformed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temporary directory");
        let path = dir.join("claims.json");
        let journal = Journal {
            path: path.clone(),
            check_trust: false,
        };
        assert!(journal.load().expect("an absent journal").claims.is_empty());
        let damaged = br#"{"claims": [{"instance_id": "USB\VID_FFFF&PID_A2D1\1", "pri"#;
        std::fs::write(&path, damaged).expect("damaged journal");
        assert!(journal.load().is_err());
        let mut held = exclusive();
        assert!(release_held(&mut held, &journal, r"USB\VID_FFFF&PID_A2D1\1").is_err());
        assert!(has_stale_claims(&held, &journal));
        let log = recover_held(&mut held, &journal);
        assert!(
            log.len() == 1 && log[0].contains("does not parse"),
            "{log:?}"
        );
        drop(held);
        assert_eq!(std::fs::read(&path).expect("kept"), damaged);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Sessions on their own threads claim and give back devices at once
    /// (a tick, an untick, a disconnect): under the journal's lock no
    /// record is lost or brought back, and the live set follows them.
    #[test]
    fn concurrent_claims_and_releases_lose_no_journal_record() {
        const SESSIONS: usize = 8;
        const ROUNDS: usize = 25;
        let dir = std::env::temp_dir().join(format!("arcen-claim-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temporary directory");
        let journal = Journal {
            path: dir.join("claims.json"),
            check_trust: false,
        };
        let model = TabletModel {
            vendor_id: 0xffff,
            product_id: 0xa2d1,
        };
        let instance =
            |session: usize, round: usize| format!(r"USB\VID_FFFF&PID_A2D1\S{session}R{round}");
        std::thread::scope(|scope| {
            for session in 0..SESSIONS {
                let journal = &journal;
                scope.spawn(move || {
                    for round in 0..ROUNDS {
                        let id = instance(session, round);
                        {
                            // What `claim` records, under the lock.
                            let mut held = exclusive();
                            let mut state = journal.load().expect("journal");
                            state
                                .begin(
                                    &id,
                                    &[r"USB\VID_FFFF&PID_A2D1&REV_0100".to_owned()],
                                    model,
                                    None,
                                    false,
                                    "00",
                                )
                                .expect("a new claim");
                            journal.save(&state).expect("saved");
                            held.0.push(id.clone());
                        }
                        // Every other device is unticked (or its Deck left)
                        // while the other sessions claim theirs.
                        if round % 2 == 0 {
                            release(journal, &id).expect("released");
                        }
                    }
                });
            }
        });
        let kept: Vec<String> = (0..SESSIONS)
            .flat_map(|session| {
                (0..ROUNDS)
                    .filter(|round| round % 2 == 1)
                    .map(move |round| instance(session, round))
            })
            .collect();
        let mut recorded: Vec<String> = journal
            .load()
            .expect("journal")
            .claims
            .into_iter()
            .map(|claim| claim.instance_id)
            .collect();
        recorded.sort();
        let mut expected = kept.clone();
        expected.sort();
        assert_eq!(recorded, expected);
        {
            let held = exclusive();
            assert!(kept.iter().all(|id| held.is_live(id)));
            assert!(stale_instances(&journal.load().expect("journal"), &held.0).is_empty());
        }
        for id in &kept {
            release(&journal, id).expect("released");
        }
        assert!(journal.load().expect("journal").claims.is_empty());
        assert!(exclusive().0.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Recovery while sessions hold devices releases only a crashed
    /// session's claim, never a live one (instance ids compare without case).
    #[test]
    fn only_claims_no_live_session_holds_are_stale() {
        let state = journal_of(&[r"USB\VID_FFFF&PID_A2D1\A", r"USB\VID_FFFF&PID_A2D1\B"]);
        assert_eq!(
            stale_instances(&state, &[r"usb\vid_ffff&pid_a2d1\a".to_owned()]),
            vec![r"USB\VID_FFFF&PID_A2D1\B".to_owned()]
        );
        assert!(
            stale_instances(
                &state,
                &[
                    r"USB\VID_FFFF&PID_A2D1\A".to_owned(),
                    r"USB\VID_FFFF&PID_A2D1\B".to_owned()
                ]
            )
            .is_empty()
        );
        assert_eq!(stale_instances(&state, &[]).len(), 2);
    }
}
