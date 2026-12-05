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
import shutil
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


if __name__ == "__main__":
    unittest.main()
