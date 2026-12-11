# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS
"""The Pier's install scripts against a stubbed launchd (#518).

`common.sh` is sourced into bash with `launchctl`, `ps`, `pgrep`, `stat`,
`kill` and `sleep` replaced by shell functions, so this needs only bash, runs
on Linux as well as macOS, and touches no real process or launchd job.

Run with `python3 -m unittest discover -s packaging/macos/tests` from the
repository root (a dotted module path would resolve `packaging` to the Python
package of that name).
"""

import os
import pathlib
import hashlib
import shutil
import stat
import sys
import subprocess
import tempfile
import unittest


COMMON = pathlib.Path(__file__).resolve().parents[1] / "pier" / "common.sh"

# LW_UIDS: the uid of each running loginwindow (0 is root's).
# CONSOLE_SEQ: the console owner `stat` reports, call by call; the last repeats.
# GUI0=1: root is signed in, so launchd has a gui/0 domain.
# ROOT_LW_PIDS: root's loginwindow, which `pgrep [-U 0] -x loginwindow` finds.
# LOADED: targets `launchctl print` finds. DUMP: `launchctl dumpstate` output.
STUBS = r"""
note() { echo "$*" >> "$STATE/calls"; }
ps() { local uid; for uid in $LW_UIDS; do
  echo "$uid /System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow"; done; }
stat() {
  local n; n=$(cat "$STATE/stat_calls" 2>/dev/null || echo 0); echo $((n + 1)) > "$STATE/stat_calls"
  set -- $CONSOLE_SEQ; [ "$n" -lt "$#" ] || n=$(($# - 1)); shift "$n"; echo "$1"; }
pgrep() { note "pgrep $*"; case "$*" in "-U 0 -x loginwindow"|"-x loginwindow") ;; *) return 1 ;; esac
  [ -n "$ROOT_LW_PIDS" ] || return 1; printf '%s\n' $ROOT_LW_PIDS; }
kill() { note "kill $*"; [ "$1" != "-0" ]; }
sleep() { :; }
launchctl() {
  note "launchctl $*"
  case "$1" in
    print) [ "$2" = "gui/0" ] && [ "$GUI0" = 1 ] && return 0
      case " $LOADED " in *" $2 "*) return 0 ;; esac; return 1 ;;
    dumpstate) printf '%b\n' "$DUMP" ;;
  esac
}
"""

NOBODY = {"LW_UIDS": "0", "CONSOLE_SEQ": "root", "GUI0": "0", "ROOT_LW_PIDS": "1490"}


@unittest.skipUnless(shutil.which("bash"), "needs bash")
class PierScriptTests(unittest.TestCase):
    def run_common(self, body, **env):
        state = tempfile.TemporaryDirectory()
        self.addCleanup(state.cleanup)
        values = {"LW_UIDS": "", "CONSOLE_SEQ": "root", "GUI0": "0",
                  "ROOT_LW_PIDS": "", "LOADED": "", "DUMP": "", **env}
        result = subprocess.run(
            ["bash", "-c", f'. "{COMMON}"\n{STUBS}\n{body}\n'],
            capture_output=True, text=True, check=True,
            env={"PATH": os.environ.get("PATH", ""), "STATE": state.name, **values},
        )
        calls = pathlib.Path(state.name, "calls")
        return result.stdout, calls.read_text().splitlines() if calls.exists() else []

    def restart(self, **env):
        out, calls = self.run_common('arcen_restart_login_window; echo "rc=$?"', **env)
        return out.split()[-1], [c for c in calls if c.startswith("kill ")]

    def test_the_agent_is_booted_out_of_the_login_windows_session(self):
        _, calls = self.run_common("arcen_stop_service_and_agents", LW_UIDS="0 501")
        self.assertIn("launchctl bootout loginwindow/pier.arcen.tech.agent", calls)
        self.assertIn("launchctl bootout loginwindow/pier.arcen.tech", calls)
        self.assertIn("launchctl bootout gui/501/pier.arcen.tech.agent", calls)
        self.assertFalse([c for c in calls if "bootout gui/0/" in c], calls)

    def test_a_signed_in_root_is_booted_out_of_gui_0(self):
        _, calls = self.run_common("arcen_stop_service_and_agents", LW_UIDS="0", GUI0="1")
        self.assertIn("launchctl bootout gui/0/pier.arcen.tech.agent", calls)

    def test_a_job_left_in_any_domain_is_reported(self):
        dump = "\\n".join([
            "loginwindow/1490 = {",
            "loginwindow/1490/pier.arcen.tech.agent = {",
            "\\tpath = /Library/LaunchAgents/pier.arcen.tech.agent.plist",
            "system/com.apple.example = {",
            "gui/501/pier.arcen.tech.agent.other = {",
        ])
        out, _ = self.run_common(
            "arcen_loaded_jobs", LW_UIDS="0 501",
            LOADED="loginwindow/pier.arcen.tech.agent", DUMP=dump,
        )
        self.assertEqual(
            out.split(),
            ["loginwindow/1490/pier.arcen.tech.agent", "loginwindow/pier.arcen.tech.agent"],
        )

    def test_the_login_window_is_restarted_only_through_roots_loginwindow(self):
        out, calls = self.run_common('arcen_restart_login_window; echo "rc=$?"', **NOBODY)
        kills = [c for c in calls if c.startswith("kill ")]
        self.assertEqual(out.split()[-1], "rc=0")
        self.assertIn("pgrep -U 0 -x loginwindow", calls)
        self.assertEqual(kills[0], "kill 1490")
        self.assertFalse([k for k in kills if k not in ("kill 1490", "kill -0 1490")], kills)

    def test_no_restart_while_a_user_is_signed_in(self):
        self.assertEqual(self.restart(**{**NOBODY, "LW_UIDS": "0 501"}), ("rc=1", []))

    def test_no_restart_when_the_console_is_not_the_login_window(self):
        self.assertEqual(self.restart(**{**NOBODY, "CONSOLE_SEQ": "alice"}), ("rc=1", []))

    def test_no_restart_while_root_is_signed_in(self):
        self.assertEqual(self.restart(**{**NOBODY, "GUI0": "1"}), ("rc=1", []))

    def test_no_restart_when_someone_signs_in_before_the_signal(self):
        self.assertEqual(self.restart(**{**NOBODY, "CONSOLE_SEQ": "root alice"}), ("rc=1", []))


@unittest.skipUnless(shutil.which("bash") and shutil.which("shasum"), "needs bash and shasum")
class PayloadManifestTests(unittest.TestCase):
    """postinstall fails when Installer kept files other than the package's (#544)."""

    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = pathlib.Path(scratch.name, "root")
        app = self.root / "Applications" / "Arcen Pier.app" / "Contents"
        (app / "MacOS").mkdir(parents=True)
        (app / "MacOS" / "arcen-pier-macos").write_bytes(b"pier 0.23.1")
        (app / "Info.plist").write_text("0.23.1")
        self.manifest = pathlib.Path(scratch.name, "payload.sha256")
        # As build-pier-pkg.sh writes it.
        listed = subprocess.run(
            ["bash", "-c", "find . -type f -print0 | LC_ALL=C sort -z | xargs -0 shasum -a 256"],
            cwd=self.root, capture_output=True, text=True, check=True,
        ).stdout
        self.manifest.write_text(listed)

    def check(self, manifest=None):
        result = subprocess.run(
            ["bash", "-c", f'. "{COMMON}"\narcen_payload_mismatches "$1" "$2"\necho "rc=$?"',
             "_", str(manifest or self.manifest), str(self.root)],
            capture_output=True, text=True, check=True,
            env={"PATH": os.environ.get("PATH", "")},
        )
        lines = result.stdout.splitlines()
        return lines[-1], lines[:-1]

    def test_the_files_the_package_carries(self):
        self.assertEqual(self.check(), ("rc=0", []))

    def test_a_kept_newer_binary_is_named(self):
        binary = self.root / "Applications" / "Arcen Pier.app" / "Contents" / "MacOS" / "arcen-pier-macos"
        binary.write_bytes(b"pier 0.23.2")
        self.assertEqual(
            self.check(),
            ("rc=1", ["/Applications/Arcen Pier.app/Contents/MacOS/arcen-pier-macos"]),
        )

    def test_a_missing_file_is_named(self):
        (self.root / "Applications" / "Arcen Pier.app" / "Contents" / "Info.plist").unlink()
        self.assertEqual(self.check(), ("rc=1", ["/Applications/Arcen Pier.app/Contents/Info.plist"]))

    def test_no_manifest_is_a_failure(self):
        rc, lines = self.check(self.manifest.with_name("absent"))
        self.assertEqual(rc, "rc=1")
        self.assertIn("missing", lines[0])


POSTINSTALL = COMMON.with_name("postinstall")

# Sourced in place of common.sh beside a copy of postinstall: the real names,
# then every path moved under $T and every system command stubbed, so the
# script runs unprivileged and touches nothing outside $T. $T/calls records
# what it ran.
POSTINSTALL_COMMON = r"""
. "$REAL_COMMON"
ARCEN_SUPPORT="$T/support"
ARCEN_TLS="$ARCEN_SUPPORT/tls"
ARCEN_RUN="$ARCEN_SUPPORT/run"
ARCEN_RECOVERY="$ARCEN_SUPPORT/recovery"
ARCEN_LEGACY_TZ_JOURNAL="$ARCEN_RECOVERY/timezone-recovery.json"
ARCEN_TZ_SOCKET_DIR="$ARCEN_SUPPORT/timezone"
ARCEN_CONFIG="$ARCEN_SUPPORT/pier.json"
ARCEN_LOGS="$T/logs/Arcen/Pier"
ARCEN_PAM="$T/pam"
ARCEN_NEWSYSLOG="$T/newsyslog"
ARCEN_MICROPHONE_DRIVER="$T/ArcenMicrophone.driver"
ARCEN_SERVICE_PLIST="$T/LaunchDaemons/service.plist"
ARCEN_AGENT_PLIST="$T/LaunchAgents/agent.plist"
ARCEN_LEGACY_AGENT_PLIST="$T/legacy-agent.plist"
ARCEN_LEGACY_SERVICE_PLIST="$T/legacy-service.plist"
ARCEN_LEGACY_OUT_LOG="$T/out.log"
ARCEN_LEGACY_ERR_LOG="$T/err.log"
ARCEN_LEGACY_TZ_HELPER_PLIST="$T/legacy-tz.plist"
ARCEN_PIER_APP="$T/Pier.app"
ARCEN_PIER_BIN="$ARCEN_PIER_APP/Contents/MacOS/arcen-pier-macos"
ARCEN_AGENT_APP="$T/Agent.app"
ARCEN_LEGACY_AGENT_APP="$T/LegacyAgent.app"
ARCEN_SOCKETFILTERFW="$T/socketfilterfw"
ARCEN_SUDO="$T/sudo"
ARCEN_IDENTITY_RECORD="$ARCEN_SUPPORT/identity.spki-sha256"
ARCEN_REKEY_REQUIRED="$ARCEN_SUPPORT/identity.rekey-required"
ARCEN_ROOT_UID="$ROOT_UID"
note() { echo "$*" >> "$T/calls"; }
arcen_account_uid() { echo "$MACHINE_UID"; }
scutil() { echo testmac; }
ipconfig() { return 1; }
# GNU stat off macOS: the same fields by their GNU names (a key's birth is
# its modification time here, which the tests set).
if ! "${ARCEN_STAT:-/usr/bin/stat}" -f %u / >/dev/null 2>&1; then
  arcen_lstat() {
    local field
    case "$1" in %u) field=%u ;; %l) field=%h ;; %Lp) field=%a ;; %B|%m) field=%Y ;; %z) field=%s ;; esac
    command stat -c "$field" "$2"
  }
  # GNU chmod has neither -h nor -N; nothing here is a link by then, and
  # these tests set no ACL off macOS.
  arcen_set_mode() { chmod "$1" "$2"; }
  arcen_rename_over() { mv -fT "$1" "$2"; }
  arcen_strip_acl() { :; }
  arcen_has_acl() { return 1; }
  # GNU cp's -c is not BSD cp's clone: as on a volume that cannot clone.
  cp() { [ "$1" != -c ] || return 1; command cp "$@"; }
fi
chown() { note "chown $*"; }
launchctl() {
  note "launchctl $*"
  [ "$1" = print ] && case " $LOADED " in *" $2 "*) return 0 ;; esac
  return 1
}
arcen_restart_login_window() { note "restart login window"; [ -n "$NOBODY" ]; }
ps() { echo "501 /System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow"; }
stat() { echo "artist"; }
pgrep() { return 1; }
sleep() { :; }
# SLOW: the legacy timezone helper's wait, which can take seconds.
# SWAP: a key the former owner renames over host.key in that window.
arcen_stop_legacy_timezone_helper() {
  [ -z "$SLOW" ] || command sleep 1.2
  [ -z "$SWAP" ] || command cp "$SWAP" "$ARCEN_TLS/host.key"
}
arcen_restore_legacy_timezone_journal() { :; }
arcen_restart_coreaudiod() { note "coreaudiod $*"; }
arcen_payload_mismatches() { [ -z "$MISMATCH" ] || { printf '%s\n' "$MISMATCH"; return 1; }; }
"""


PIER_STUB = r"""#!/bin/bash
echo "pier $*" >> "$T/calls"
case " $* " in
  *" --new-key "*|*" --adopt-legacy "*)
    [ -z "$PIER_FAIL" ] || exit 1
    # A new key, as new-host-cert --new-key makes one.
    openssl ecparam -genkey -name prime256v1 -noout -out "$T/support/tls/host.key" 2>/dev/null
    echo "certificate sha256: 0123abcd" ;;
  *" new-host-cert "*)
    tls="$T/support/tls"
    # Every run first recovers an interrupted transaction: backups back in
    # place, files that did not exist before removed, journal gone.
    if [ -e "$tls/.arcen-cert.transaction" ]; then
      for backup in "$tls"/.arcen-cert.backup.*; do
        [ -e "$backup" ] || continue
        name="${backup##*.backup.}"
        mv -f "$backup" "$tls/${name#*.}"
      done
      for name in $(sed -n 's/^existed\.\(.*\)=0$/\1/p' "$tls/.arcen-cert.transaction"); do
        rm -f "$tls/$name"
      done
      rm -f "$tls/.arcen-cert.transaction"
      echo "recovered" >> "$T/calls"
    fi
    # The ordinary run creates a pair where there is none.
    if [ ! -e "$T/support/tls/host.key" ]; then
      openssl ecparam -genkey -name prime256v1 -noout -out "$T/support/tls/host.key" 2>/dev/null
      echo certificate > "$T/support/tls/host.crt"
      echo "certificate sha256: 4567cdef"
    fi ;;
esac
"""

SUDO_STUB = r"""#!/bin/bash
echo "sudo $1 $2" >> "$T/calls"
shift 2
exec "$@"
"""


class PostinstallHarness(unittest.TestCase):
    """A scratch Mac for postinstall: every path under self.t."""

    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.t = pathlib.Path(scratch.name)
        scripts = self.t / "scripts"
        scripts.mkdir()
        shutil.copy(POSTINSTALL, scripts / "postinstall")
        (scripts / "common.sh").write_text(POSTINSTALL_COMMON)
        recorder = '#!/bin/bash\necho "socketfilterfw $*" >> "$T/calls"\n'
        for path, text in [
            (self.t / "Pier.app" / "Contents" / "MacOS" / "arcen-pier-macos", PIER_STUB),
            (self.t / "socketfilterfw", recorder),
            (self.t / "sudo", SUDO_STUB),
        ]:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
            path.chmod(0o755)
        resources = self.t / "Pier.app" / "Contents" / "Resources"
        resources.mkdir()
        (resources / "pier.json").write_text("{}")
        (self.t / "support" / "tls").mkdir(parents=True)
        (self.t / "support" / "tls" / "host.crt").write_text("certificate")
        for plist in ("LaunchDaemons/service.plist", "LaunchAgents/agent.plist"):
            (self.t / plist).parent.mkdir()
            (self.t / plist).write_text("<plist/>")
        for name in ("pam", "newsyslog", "legacy-service.plist", "legacy-agent.plist"):
            (self.t / name).write_text("")
        (self.t / "ArcenMicrophone.driver" / "Contents").mkdir(parents=True)
        (self.t / "logs").mkdir()  # /Library/Logs

    def postinstall(self, mismatch="", loaded="", nobody="", machine_uid=None, pier_fail="",
                    root_uid=None, slow="", swap=""):
        """`machine_uid` is the service account's uid; files the test made
        belong to it unless another is given, and are a person's then."""
        result = subprocess.run(
            ["bash", str(self.t / "scripts" / "postinstall")],
            capture_output=True, text=True,
            env={"PATH": os.environ.get("PATH", ""), "T": str(self.t),
                 "REAL_COMMON": str(COMMON), "MISMATCH": mismatch,
                 "LOADED": loaded, "NOBODY": nobody,
                 "MACHINE_UID": str(os.getuid() if machine_uid is None else machine_uid),
                 "ROOT_UID": str(os.getuid() if root_uid is None else root_uid),
                 "PIER_FAIL": pier_fail, "SLOW": slow, "SWAP": swap},
        )
        self.stdout = result.stdout
        calls = self.t / "calls"
        return result.returncode, result.stderr, calls.read_text().splitlines() if calls.exists() else []


@unittest.skipUnless(shutil.which("bash"), "needs bash")
class PostinstallTests(PostinstallHarness):
    """postinstall runs nothing the package laid down until its files verify (R5-01, #712)."""

    def test_files_that_verify_are_started(self):
        rc, _, calls = self.postinstall()
        self.assertEqual(rc, 0)
        self.assertIn("pier activate --port 18444 --agent-uid 501", calls)
        self.assertIn("coreaudiod --expect-driver", calls)
        self.assertTrue((self.t / "LaunchDaemons" / "service.plist").exists())

    def test_files_that_do_not_verify_are_never_run(self):
        kept = "/Applications/Arcen Pier.app/Contents/MacOS/arcen-pier-macos"
        rc, stderr, calls = self.postinstall(mismatch=kept)
        # Nothing the package carries ran and no file was reowned: launchd
        # was only asked to stop jobs, and Core Audio was restarted without
        # the driver, never asked for it.
        self.assertEqual(
            [c for c in calls if not c.startswith(("launchctl bootout ", "launchctl print ",
                                                    "launchctl dumpstate"))],
            ["coreaudiod "], calls,
        )
        self.assertIn("launchctl bootout system/pier.arcen.tech.service", calls)
        self.assertEqual(rc, 1)
        self.assertIn(kept, stderr)
        self.assertIn("nothing was started", stderr)
        # Nothing unverified can run after a reboot: no job definition,
        # current or earlier, no driver for coreaudiod, no PAM policy or log
        # rotation for root to read.
        for gone in ("LaunchDaemons/service.plist", "LaunchAgents/agent.plist",
                     "legacy-service.plist", "legacy-agent.plist",
                     "ArcenMicrophone.driver", "pam", "newsyslog"):
            self.assertFalse((self.t / gone).exists(), gone)
        # The operator's evidence stays: the applications and the identity.
        self.assertTrue((self.t / "Pier.app").exists())
        self.assertTrue((self.t / "support" / "tls" / "host.crt").exists())
        self.assertIn("uninstall.sh", stderr)

    def test_a_job_launchctl_could_not_stop_ends_with_the_login_window(self):
        # The login window's agent stays loaded: with nobody signed in the
        # login window is restarted (as uninstall.sh does), and what is still
        # loaded is reported.
        job = "loginwindow/pier.arcen.tech.agent"
        rc, stderr, calls = self.postinstall(mismatch="/x", loaded=job, nobody="1")
        self.assertEqual(rc, 1)
        self.assertIn("restart login window", calls)
        self.assertIn("restarted the login window", self.stdout)
        self.assertIn("still loaded", stderr)
        self.assertIn(job, stderr)
        # Someone is signed in: the restart declines, and the job is reported.
        (self.t / "calls").unlink()
        rc, stderr, calls = self.postinstall(mismatch="/x", loaded=job)
        self.assertEqual(rc, 1)
        self.assertIn("restart login window", calls)
        self.assertNotIn("restarted the login window", self.stdout)
        self.assertIn(job, stderr)

    def test_an_uninstaller_that_does_not_verify_is_not_advised(self):
        kept = "/Applications/Arcen Pier.app/Contents/Resources/uninstall.sh"
        rc, stderr, _ = self.postinstall(mismatch=kept)
        self.assertEqual(rc, 1)
        self.assertIn("do not run it", stderr)
        self.assertNotIn("sudo", stderr)


@unittest.skipUnless(shutil.which("bash"), "needs bash")
class MigrationTests(PostinstallHarness):
    """Root repairs a support tree a person once owned without following
    anything they left in it (R5-02), and replaces a host key they could have
    copied (R5-04), #712."""

    # The service account, when the files the test made are a person's.
    SERVICE = os.getuid() + 4242

    def outside(self, mode=0o600, directory=False):
        """Something outside the tree that root must never touch."""
        path = self.t / "outside" / ("dir" if directory else "file")
        path.parent.mkdir(exist_ok=True)
        if directory:
            path.mkdir()
        else:
            path.write_text("system file")
        path.chmod(mode)
        return path

    def mode(self, path):
        return stat.S_IMODE(os.lstat(path).st_mode)

    def assert_refused(self, rc, calls):
        self.assertEqual(rc, 1)
        self.assertFalse([c for c in calls if c.startswith("pier activate")], calls)
        # Every refusal leaves nothing that can start at the next boot or
        # login (arcen_keep_stopped).
        self.assertFalse((self.t / "LaunchDaemons" / "service.plist").exists())
        self.assertFalse((self.t / "LaunchAgents" / "agent.plist").exists())
        self.assertIn("coreaudiod ", calls)

    def test_a_config_link_is_refused_not_followed(self):
        target = self.outside()
        (self.t / "support" / "pier.json").symlink_to(target)
        rc, stderr, calls = self.postinstall()
        self.assertEqual(self.mode(target), 0o600)
        self.assert_refused(rc, calls)
        self.assertIn("pier.json", stderr)

    def test_a_config_with_a_second_name_is_refused(self):
        target = self.outside()
        os.link(target, self.t / "support" / "pier.json")
        rc, _, calls = self.postinstall()
        self.assertEqual(self.mode(target), 0o600)
        self.assert_refused(rc, calls)

    def test_an_identity_directory_link_is_refused(self):
        target = self.outside(0o700, directory=True)
        shutil.rmtree(self.t / "support" / "tls")
        (self.t / "support" / "tls").symlink_to(target)
        rc, _, calls = self.postinstall()
        self.assertEqual(self.mode(target), 0o700)
        self.assert_refused(rc, calls)

    def test_a_run_link_is_replaced_by_a_directory(self):
        target = self.outside(0o700, directory=True)
        (self.t / "support" / "run").symlink_to(target)
        rc, _, _ = self.postinstall()
        self.assertEqual(self.mode(target), 0o700)
        self.assertEqual(rc, 0)
        run = self.t / "support" / "run"
        self.assertTrue(run.is_dir() and not run.is_symlink())

    def test_a_recovery_journal_with_a_second_name_is_refused(self):
        target = self.outside(0o644)
        (self.t / "support" / "recovery").mkdir()
        os.link(target, self.t / "support" / "recovery" / "journal.json")
        rc, _, calls = self.postinstall()
        self.assertEqual(self.mode(target), 0o644)
        self.assert_refused(rc, calls)

    def test_a_log_with_a_second_name_is_refused(self):
        target = self.outside()
        logs = self.t / "logs" / "Arcen" / "Pier"
        logs.mkdir(parents=True)
        os.link(target, logs / "service.log")
        rc, _, calls = self.postinstall()
        self.assertEqual(self.mode(target), 0o600)
        self.assert_refused(rc, calls)

    def test_a_persons_file_held_open_is_not_the_one_in_use(self):
        config = self.t / "support" / "pier.json"
        config.write_text('{"edited": true}')
        with open(config, "a") as held:
            rc, _, _ = self.postinstall(machine_uid=self.SERVICE)
            held.write("injected")
        self.assertEqual(rc, 0)
        self.assertEqual(config.read_text(), '{"edited": true}')

    def identity(self, mode=0o600, made=None):
        key = self.t / "support" / "tls" / "host.key"
        subprocess.run(
            ["openssl", "ecparam", "-genkey", "-name", "prime256v1", "-noout", "-out", str(key)],
            check=True, capture_output=True,
        )
        key.chmod(mode)
        if made is not None:
            os.utime(key, (made, made))
        return key

    def spki(self, key):
        der = subprocess.run(
            ["openssl", "pkey", "-in", str(key), "-pubout", "-outform", "DER"],
            check=True, capture_output=True,
        ).stdout
        return hashlib.sha256(der).hexdigest()

    @property
    def record(self):
        return self.t / "support" / "identity.spki-sha256"

    def rekeyed(self, calls):
        return [c for c in calls if c.startswith("pier new-host-cert") and "--new-key" in c]

    # Before 0.13.0, the first released package (2026-09-28).
    BEFORE_RELEASE = 1790000000

    def test_a_private_key_is_kept_and_recorded(self):
        key = self.identity()
        rc, _, calls = self.postinstall()
        self.assertEqual(rc, 0)
        self.assertEqual(self.rekeyed(calls), [])
        self.assertNotIn("was replaced", self.stdout)
        self.assertEqual(self.record.read_text().strip(), self.spki(key))

    def test_a_key_a_person_owned_is_replaced_and_its_fingerprint_shown(self):
        old = self.spki(self.identity())
        rc, _, calls = self.postinstall(machine_uid=self.SERVICE)
        self.assertEqual(rc, 0)
        self.assertEqual(len(self.rekeyed(calls)), 1, calls)
        self.assertIn("sudo -u _arcen", calls)
        self.assertIn("so it was replaced", self.stdout)
        self.assertIn("0123abcd", self.stdout)
        # The record is the new key's.
        new = self.spki(self.t / "support" / "tls" / "host.key")
        self.assertNotEqual(new, old)
        self.assertEqual(self.record.read_text().strip(), new)

    def test_a_key_every_account_could_read_is_replaced(self):
        self.identity(0o644)
        rc, _, calls = self.postinstall()
        self.assertEqual((rc, len(self.rekeyed(calls))), (0, 1))

    def test_without_a_record_a_key_older_than_the_first_release_is_replaced(self):
        self.identity(made=self.BEFORE_RELEASE)
        rc, _, calls = self.postinstall()
        self.assertEqual((rc, len(self.rekeyed(calls))), (0, 1))

    def test_a_recorded_key_is_kept_whatever_its_birth_time(self):
        key = self.identity(made=self.BEFORE_RELEASE)
        self.record.write_text(self.spki(key) + "\n")
        rc, _, calls = self.postinstall()
        self.assertEqual((rc, self.rekeyed(calls)), (0, []))

    def test_a_key_that_is_not_the_recorded_one_is_replaced(self):
        # A key older than the record, which names another key: not made by
        # the machine after the installer recorded it.
        self.identity(made=self.BEFORE_RELEASE + 3600 * 24 * 30)
        self.record.write_text("0" * 64 + "\n")
        rc, stderr, calls = self.postinstall()
        self.assertEqual((rc, len(self.rekeyed(calls))), (0, 1), stderr)
        self.assertIn("not the key this installer recorded", self.stdout)

    def test_a_record_root_does_not_own_is_ignored(self):
        # A record a former owner could have written proves nothing: the
        # birth-time heuristic decides instead.
        key = self.identity(made=self.BEFORE_RELEASE)
        self.record.write_text(self.spki(key) + "\n")
        rc, _, calls = self.postinstall(root_uid=os.getuid() + 1)
        self.assertEqual((rc, len(self.rekeyed(calls))), (0, 1))

    def test_a_key_that_cannot_be_replaced_is_never_served(self):
        self.identity()
        rc, stderr, calls = self.postinstall(machine_uid=self.SERVICE, pier_fail="1")
        self.assert_refused(rc, calls)
        self.assertIn("nothing was started", stderr)
        # An operator's own pair is never re-issued as Arcen's: only the
        # ordinary run, which adopts only an earlier Arcen's own pair, is
        # tried before the second refusal.
        self.assertFalse([c for c in calls if "--adopt-legacy" in c], calls)

    def test_a_refused_rekey_is_still_required_by_the_next_install(self):
        old = self.spki(self.identity())
        # Run 1: the key is a person's, and its replacement fails. The repair
        # still makes the tree look clean.
        rc, _, calls = self.postinstall(machine_uid=self.SERVICE, pier_fail="1")
        self.assert_refused(rc, calls)
        self.assertTrue((self.t / "support" / "identity.rekey-required").exists())
        self.assertFalse(self.record.exists())
        # Run 2: nothing but the remembered verdict says the key is exposed.
        (self.t / "calls").unlink()
        rc, _, calls = self.postinstall()
        self.assertEqual((rc, len(self.rekeyed(calls))), (0, 1), calls)
        new = self.spki(self.t / "support" / "tls" / "host.key")
        self.assertNotEqual(new, old)
        self.assertEqual(self.record.read_text().strip(), new)
        self.assertFalse((self.t / "support" / "identity.rekey-required").exists())
        # Run 3: replaced and recorded, so kept.
        (self.t / "calls").unlink()
        rc, _, calls = self.postinstall()
        self.assertEqual((rc, self.rekeyed(calls)), (0, []))

    def test_an_exposed_tree_is_never_recovered_into_a_known_key(self):
        # A former owner planted a "prepared" transaction whose backups hold
        # a key they know, and removed the certificate so provisioning runs.
        tls = self.t / "support" / "tls"
        self.identity()
        (tls / "host.crt").unlink()
        planted = tls / ".arcen-cert.backup.1-1.host.key"
        subprocess.run(["openssl", "ecparam", "-genkey", "-name", "prime256v1", "-noout",
                        "-out", str(planted)], check=True, capture_output=True)
        known = self.spki(planted)
        (tls / ".arcen-cert.transaction").write_text("phase=prepared\nexisted.host.key=1\n")
        (tls / ".arcen-cert.backup.1-1.host.crt").write_text("certificate")
        rc, _, calls = self.postinstall(machine_uid=self.SERVICE)
        self.assertEqual(rc, 0)
        for name in (".arcen-cert.transaction", planted.name, ".arcen-cert.backup.1-1.host.crt"):
            self.assertFalse((tls / name).exists(), name)
        new = self.spki(tls / "host.key")
        self.assertNotEqual(new, known)
        self.assertEqual(self.record.read_text().strip(), new)
        self.assertIn("4567cdef", self.stdout)

    def test_a_persons_tree_without_a_key_is_exposed_and_never_recovered(self):
        # No host.key at all: the tree is still a person's, and the journal
        # and backups they left name a key they know.
        tls = self.t / "support" / "tls"
        (tls / "host.crt").unlink()
        planted = tls / ".arcen-cert.backup.1-1.host.key"
        subprocess.run(["openssl", "ecparam", "-genkey", "-name", "prime256v1", "-noout",
                        "-out", str(planted)], check=True, capture_output=True)
        known = self.spki(planted)
        (tls / ".arcen-cert.transaction").write_text(
            "phase=prepared\nexisted.host.key=1\nexisted.host.crt=1\n")
        (tls / ".arcen-cert.backup.1-1.host.crt").write_text("certificate")
        rc, _, _ = self.postinstall(machine_uid=self.SERVICE)
        self.assertEqual(rc, 0)
        self.assertIn("belonged to the account", self.stdout)
        for name in (".arcen-cert.transaction", planted.name, ".arcen-cert.backup.1-1.host.crt"):
            self.assertFalse((tls / name).exists(), name)
        new = self.spki(tls / "host.key")
        self.assertNotEqual(new, known)
        self.assertEqual(self.record.read_text().strip(), new)

    # A transaction preinstall's stop cut short on a tree only root and the
    # service ever wrote: provisioning recovers it before anything is
    # decided, and nothing of it is discarded.

    def test_an_interrupted_rekey_is_recovered_to_the_old_pair(self):
        # Cut after the new host.key was published: old certificate, the old
        # key only in its backup.
        tls = self.t / "support" / "tls"
        old = self.spki(self.identity())
        os.rename(tls / "host.key", tls / ".arcen-cert.backup.1-1.host.key")
        self.identity()  # the new key, published
        (tls / ".arcen-cert.transaction").write_text("phase=prepared\nexisted.host.key=1\n")
        rc, _, calls = self.postinstall()
        self.assertEqual((rc, self.rekeyed(calls)), (0, []))
        self.assertIn("recovered", calls)
        self.assertEqual(self.spki(tls / "host.key"), old)
        self.assertEqual(self.record.read_text().strip(), old)
        self.assertFalse((tls / ".arcen-cert.transaction").exists())

    def test_an_interrupted_first_creation_is_recovered_and_made_again(self):
        # Cut after host.key, before host.crt, on a first creation.
        tls = self.t / "support" / "tls"
        (tls / "host.crt").unlink()
        self.identity()
        (tls / ".arcen-cert.transaction").write_text(
            "phase=prepared\nexisted.host.key=0\nexisted.host.crt=0\n")
        rc, _, calls = self.postinstall()
        self.assertEqual(rc, 0)
        self.assertIn("recovered", calls)
        self.assertTrue((tls / "host.crt").exists())
        self.assertEqual(self.record.read_text().strip(), self.spki(tls / "host.key"))

    def test_an_interrupted_renewal_is_recovered_to_the_old_certificate(self):
        # Cut after host.crt, before the ownership marker.
        tls = self.t / "support" / "tls"
        key = self.spki(self.identity())
        (tls / ".arcen-cert.backup.1-1.host.crt").write_text("old certificate")
        (tls / ".arcen-cert.backup.1-1.host.generated-by-arcen").write_text("old marker")
        (tls / "host.crt").write_text("new certificate")
        (tls / ".arcen-cert.transaction").write_text(
            "phase=prepared\nexisted.host.crt=1\nexisted.host.generated-by-arcen=1\n")
        rc, _, calls = self.postinstall()
        self.assertEqual((rc, self.rekeyed(calls)), (0, []))
        self.assertEqual((tls / "host.crt").read_text(), "old certificate")
        self.assertEqual((tls / "host.generated-by-arcen").read_text(), "old marker")
        self.assertEqual(self.record.read_text().strip(), key)

    def test_a_refused_rekey_stays_required_across_a_second_boundary(self):
        # The helper's wait puts the repair's copy of the exposed key in a
        # later second than the marker: still the exposed key.
        self.identity()
        rc, _, calls = self.postinstall(machine_uid=self.SERVICE, pier_fail="1", slow="1")
        self.assert_refused(rc, calls)
        (self.t / "calls").unlink()
        rc, _, calls = self.postinstall(pier_fail="1")
        self.assert_refused(rc, calls)
        self.assertTrue((self.t / "support" / "identity.rekey-required").exists())
        self.assertFalse(self.record.exists())

    def test_a_key_swapped_in_before_the_claim_is_the_exposed_one(self):
        # Run 1: the former owner, who still owns tls, sees the marker appear
        # and renames a key of their own over host.key before the claim; the
        # rekey then fails.
        self.identity()
        theirs = self.t / "theirs.key"
        subprocess.run(["openssl", "ecparam", "-genkey", "-name", "prime256v1", "-noout",
                        "-out", str(theirs)], check=True, capture_output=True)
        rc, _, calls = self.postinstall(machine_uid=self.SERVICE, pier_fail="1",
                                        swap=str(theirs))
        self.assert_refused(rc, calls)
        # Run 2: their key is machine-owned and 600 now, but no install
        # replaced it: still refused, never recorded.
        (self.t / "calls").unlink()
        rc, _, calls = self.postinstall(pier_fail="1")
        self.assert_refused(rc, calls)
        self.assertFalse(self.record.exists())

    def test_an_interrupted_installer_rekey_is_not_a_met_requirement(self):
        # An installer rekey cut short: the marker names the exposed key, the
        # new key is half-published, the exposed one is in a backup.
        tls = self.t / "support" / "tls"
        exposed_key = self.identity()
        exposed = self.spki(exposed_key)
        os.rename(exposed_key, tls / ".arcen-cert.backup.1-1.host.key")
        self.identity()
        (tls / ".arcen-cert.transaction").write_text("phase=prepared\nexisted.host.key=1\n")
        (self.t / "support" / "identity.rekey-required").write_text("spki=" + exposed + "\n")
        rc, _, calls = self.postinstall()
        self.assertEqual((rc, len(self.rekeyed(calls))), (0, 1), calls)
        self.assertNotIn("recovered", calls)
        served = self.spki(tls / "host.key")
        self.assertNotEqual(served, exposed)
        self.assertEqual(self.record.read_text().strip(), served)
        self.assertFalse((self.t / "support" / "identity.rekey-required").exists())

    def test_a_copy_of_the_exposed_key_never_meets_the_required_rekey(self):
        # Run 1: a person's key; the rekey is refused. The repair copies the
        # key to a new inode, which is newer than the marker.
        key = self.identity()
        exposed = self.spki(key)
        rc, _, calls = self.postinstall(machine_uid=self.SERVICE, pier_fail="1")
        self.assert_refused(rc, calls)
        marker = self.t / "support" / "identity.rekey-required"
        self.assertTrue(marker.exists())
        os.utime(marker, (1790000000, 1790000000))
        # Run 2: the same key, machine-owned, 600, newer than the marker: still
        # the exposed key, so still refused and never recorded.
        (self.t / "calls").unlink()
        rc, _, calls = self.postinstall(pier_fail="1")
        self.assert_refused(rc, calls)
        self.assertFalse(self.record.exists())
        self.assertTrue(marker.exists())
        # Run 3: the rekey succeeds.
        (self.t / "calls").unlink()
        for plist in ("LaunchDaemons/service.plist", "LaunchAgents/agent.plist"):
            (self.t / plist).write_text("<plist/>")
        rc, _, calls = self.postinstall()
        self.assertEqual((rc, len(self.rekeyed(calls))), (0, 1))
        self.assertNotEqual(self.record.read_text().strip(), exposed)
        self.assertFalse(marker.exists())

    def accept_identity(self):
        """The documented explicit acceptance, as root would run it."""
        return subprocess.run(
            ["bash", "-c", f'. "{self.t}/scripts/common.sh" && arcen_accept_identity'],
            capture_output=True, text=True,
            env={"PATH": os.environ.get("PATH", ""), "T": str(self.t),
                 "REAL_COMMON": str(COMMON), "MACHINE_UID": str(os.getuid()),
                 "ROOT_UID": str(os.getuid())},
        )

    def test_an_operators_replacement_pair_needs_their_explicit_acceptance(self):
        # Run 1: the pair is exposed and is not one Arcen made, so the rekey
        # is refused and the operator is told what to do.
        self.identity()
        rc, stderr, calls = self.postinstall(machine_uid=self.SERVICE, pier_fail="1")
        self.assert_refused(rc, calls)
        self.assertIn("sudo install -m 600", stderr)
        self.assertIn("arcen_accept_identity", stderr)
        marker = self.t / "support" / "identity.rekey-required"
        self.assertTrue(marker.exists())
        # The operator puts their own new pair in place, key private.
        (self.t / "support" / "tls" / "host.key").unlink()
        key = self.identity()
        # Run 2: a new key alone is not accepted implicitly.
        (self.t / "calls").unlink()
        rc, _, calls = self.postinstall(pier_fail="1")
        self.assert_refused(rc, calls)
        self.assertTrue(marker.exists())
        # The operator accepts it explicitly; run 3 keeps and records it.
        accepted = self.accept_identity()
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertFalse(marker.exists())
        (self.t / "calls").unlink()
        rc, _, calls = self.postinstall(pier_fail="1")
        self.assertEqual((rc, self.rekeyed(calls)), (0, []), calls)
        self.assertEqual(self.record.read_text().strip(), self.spki(key))

    def test_a_planted_sparse_file_never_costs_its_size(self):
        # An exposed tree with a terabyte-sized sparse leftover in tls: it is
        # purged before anything is copied, and the install goes on.
        tls = self.t / "support" / "tls"
        self.identity()
        junk = tls / ".arcen-cert.backup.1-1.host.crt"
        with open(junk, "wb") as handle:
            handle.truncate(1 << 40)
        rc, _, calls = self.postinstall(machine_uid=self.SERVICE)
        self.assertEqual((rc, len(self.rekeyed(calls))), (0, 1))
        self.assertFalse(junk.exists())
        # A person's sparse configuration: cloned on APFS (no data copied),
        # refused above the copy cap elsewhere.
        config = self.t / "support" / "pier.json"
        with open(config, "wb") as handle:
            handle.truncate(256 << 20)
        (self.t / "calls").unlink()
        rc, stderr, calls = self.postinstall(machine_uid=self.SERVICE)
        if sys.platform == "darwin":
            self.assertEqual(rc, 0, stderr)
            self.assertEqual(config.stat().st_size, 256 << 20)
            self.assertLess(config.stat().st_blocks * 512, 1 << 20)
        else:
            self.assert_refused(rc, calls)
            self.assertIn("more than the", stderr)

    def test_a_marker_naming_no_key_is_met_by_no_planted_key(self):
        # An older marker that named no key, and a key the former owner
        # knows, machine-owned and private by now: still exposed.
        self.identity()
        marker = self.t / "support" / "identity.rekey-required"
        marker.write_text("spki=none\n")
        rc, _, calls = self.postinstall(pier_fail="1")
        self.assert_refused(rc, calls)
        self.assertFalse(self.record.exists())
        self.assertTrue(marker.exists())

    @unittest.skipUnless(sys.platform == "darwin", "macOS ACLs")
    def test_a_descriptor_held_through_an_acl_writes_nothing_in_use(self):
        # Machine-owned files a person could write through an ACL, opened
        # for writing before the install; the rekey is then refused.
        tls = self.t / "support" / "tls"
        key = self.identity()
        config = self.t / "support" / "pier.json"
        config.write_text('{"edited": true}')
        for path in (key, config):
            subprocess.run(["chmod", "+a", "everyone allow write,append", str(path)], check=True)
        held = [open(key, "ab"), open(config, "a")]
        before = key.read_bytes()
        try:
            rc, _, calls = self.postinstall(pier_fail="1")
            self.assert_refused(rc, calls)
            held[0].write(b"KNOWN KEY")
            held[1].write("injected")
        finally:
            for handle in held:
                handle.close()
        self.assertEqual((tls / "host.key").read_bytes(), before)
        self.assertEqual(config.read_text(), '{"edited": true}')

    def test_a_record_path_planted_as_a_link_or_directory_is_replaced(self):
        target = self.outside(0o700, directory=True)
        for planted in ("link", "directory"):
            if self.record.is_symlink() or self.record.is_file():
                self.record.unlink()
            if planted == "link":
                self.record.symlink_to(target)
            else:
                self.record.mkdir()
                (self.record / "inside").write_text("x")
            key = self.identity()
            rc, _, _ = self.postinstall()
            self.assertEqual(rc, 0, planted)
            self.assertTrue(self.record.is_file() and not self.record.is_symlink(), planted)
            self.assertEqual(self.record.read_text().strip(), self.spki(key), planted)
            self.assertEqual(list(target.iterdir()), [], planted)

    @unittest.skipUnless(sys.platform == "darwin", "macOS ACLs")
    def test_an_inherited_acl_is_stripped_and_flags_the_key(self):
        tls = self.t / "support" / "tls"
        subprocess.run(
            ["chmod", "+a", "everyone allow read,add_file,delete_child,file_inherit", str(tls)],
            check=True,
        )
        key = self.identity()  # created after: inherits the entry
        listed = subprocess.run(["ls", "-le", str(key)], capture_output=True, text=True).stdout
        self.assertIn("everyone", listed)
        rc, _, calls = self.postinstall()
        self.assertEqual((rc, len(self.rekeyed(calls))), (0, 1))
        self.assertIn("access control list", self.stdout)
        for path in (tls, tls / "host.key", tls / "host.crt", self.t / "support"):
            listed = subprocess.run(["ls", "-lde", str(path)], capture_output=True, text=True)
            self.assertNotIn("everyone", listed.stdout, path)

if __name__ == "__main__":
    unittest.main()
