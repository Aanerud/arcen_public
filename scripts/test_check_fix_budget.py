#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

"""Tests for scripts/ci/check-fix-budget.py on throwaway git repositories."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "ci" / "check-fix-budget.py"
SPEC = importlib.util.spec_from_file_location("check_fix_budget", SCRIPT)
budget = importlib.util.module_from_spec(SPEC)
sys.modules["check_fix_budget"] = budget
SPEC.loader.exec_module(budget)

# Branch prefixes, built so the fixtures read as classes, not branch names.
PREFIX = {"fix": "fix" + "/", "feat": "feat" + "/"}

BASE_RS = """\
use std::time::Duration;

const STOP_TIMEOUT: Duration = Duration::from_secs(2);

pub fn shutdown(x: u32) -> bool {
    let y = x + 1;
    y > 2
}

struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = 1;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn works() {
        assert!(true);
    }
}
"""


def run(repo: Path, *args: str) -> None:
    subprocess.run(
        ["git", *args], cwd=repo, check=True, capture_output=True,
        env={**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.invalid",
             "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.invalid"},
    )


class BudgetTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self.tmp.name)
        run(self.repo, "init", "-q", "-b", "main")
        self.write("shared/x/src/lib.rs", BASE_RS)
        self.write("docs/a.md", "doc\n")
        run(self.repo, "add", "-A")
        run(self.repo, "commit", "-q", "-m", "base")
        self.cwd = os.getcwd()
        os.chdir(self.repo)
        for key in ("ARCEN_CHANGE_CLASS", "ARCEN_FIX_BUDGET_ALLOW"):
            os.environ.pop(key, None)

    def tearDown(self) -> None:
        os.chdir(self.cwd)
        self.tmp.cleanup()

    def write(self, rel: str, text: str) -> None:
        path = self.repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def commit(self, branch: str, message: str = "change") -> None:
        run(self.repo, "checkout", "-q", "-B", branch)
        run(self.repo, "add", "-A")
        run(self.repo, "commit", "-q", "-m", message)

    def check(self, branch: str) -> int:
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return budget.main(["--base", "main", "--head", "HEAD", "--branch", branch])

    def test_small_fix_passes(self) -> None:
        self.write("shared/x/src/lib.rs", BASE_RS.replace("x + 1", "x + 2"))
        self.commit(PREFIX["fix"] + "small")
        self.assertEqual(self.check(PREFIX["fix"] + "small"), 0)

    def test_tests_comments_and_blanks_do_not_count(self) -> None:
        extra = "\n".join(f"        assert_eq!({i}, {i});" for i in range(60))
        text = BASE_RS.replace("assert!(true);", "assert!(true);\n" + extra)
        text = text.replace("pub fn shutdown", "/// doc\n// note\n\npub fn shutdown")
        self.write("shared/x/src/lib.rs", text)
        self.write("shared/x/tests/it.rs", "\n".join(f"fn t{i}() {{}}" for i in range(80)))
        self.commit(PREFIX["fix"] + "tests-only")
        changes = budget.analyse("main", "HEAD")
        self.assertEqual(sum(c.lines for c in changes), 0)
        self.assertEqual(self.check(PREFIX["fix"] + "tests-only"), 0)

    def test_fix_over_line_limit_fails(self) -> None:
        body = "\n".join(f"    let a{i} = {i};" for i in range(budget.FIX_LINES + 1))
        self.write("shared/x/src/lib.rs", BASE_RS.replace("    let y = x + 1;", body + "\n    let y = x + 1;"))
        self.commit(PREFIX["fix"] + "too-big")
        self.assertEqual(self.check(PREFIX["fix"] + "too-big"), 1)

    def test_fix_with_signature_change_fails(self) -> None:
        self.write("shared/x/src/lib.rs", BASE_RS.replace("pub fn shutdown(x: u32) -> bool", "pub fn shutdown(x: u32)"))
        self.commit(PREFIX["fix"] + "sig")
        flags = [f for c in budget.analyse("main", "HEAD") for f in c.flags]
        self.assertIn("signature changed: fn shutdown", flags)
        self.assertEqual(self.check(PREFIX["fix"] + "sig"), 1)

    def test_fix_touching_drop_or_timeout_fails(self) -> None:
        self.write("shared/x/src/lib.rs", BASE_RS.replace("let _ = 1;", "let _ = 2;").replace("from_secs(2)", "from_secs(5)"))
        self.commit(PREFIX["fix"] + "drop")
        flags = [f for c in budget.analyse("main", "HEAD") for f in c.flags]
        self.assertIn("Drop behaviour changed", flags)
        self.assertIn("timeout or bound changed", flags)
        self.assertEqual(self.check(PREFIX["fix"] + "drop"), 1)

    def test_unclassified_product_change_fails(self) -> None:
        self.write("shared/x/src/lib.rs", BASE_RS.replace("x + 1", "x + 2"))
        self.commit(PREFIX["feat"] + "thing")
        self.assertEqual(self.check(PREFIX["feat"] + "thing"), 1)

    def test_docs_only_change_needs_no_class(self) -> None:
        self.write("docs/a.md", "more doc\n")
        self.commit("docs/thing")
        self.assertEqual(self.check("docs/thing"), 0)

    def test_repair_needs_approval_trailer(self) -> None:
        self.write("shared/x/src/lib.rs", BASE_RS.replace("pub fn shutdown(x: u32) -> bool", "pub fn shutdown(x: u64) -> bool"))
        self.commit("repair/sig")
        self.assertEqual(self.check("repair/sig"), 1)
        run(self.repo, "commit", "-q", "--amend", "-m", "change\n\nRepair-Approved-By: owner (#1)")
        self.assertEqual(self.check("repair/sig"), 0)

    def test_rewrite_needs_existing_record(self) -> None:
        self.write("shared/x/src/lib.rs", BASE_RS.replace("x + 1", "x + 3"))
        self.commit("rewrite/path", "change\n\nEarned-Difference: docs/earned-differences/ED-0001.md")
        self.assertEqual(self.check("rewrite/path"), 1)
        self.write("docs/earned-differences/ED-0001.md", "record\n")
        run(self.repo, "add", "-A")
        run(self.repo, "commit", "-q", "--amend", "--no-edit")
        self.assertEqual(self.check("rewrite/path"), 0)

    def test_override_reports_but_passes(self) -> None:
        self.write("shared/x/src/lib.rs", BASE_RS.replace("x + 1", "x + 2"))
        self.commit(PREFIX["feat"] + "thing")
        os.environ["ARCEN_FIX_BUDGET_ALLOW"] = "1"
        try:
            self.assertEqual(self.check(PREFIX["feat"] + "thing"), 0)
        finally:
            os.environ.pop("ARCEN_FIX_BUDGET_ALLOW", None)

    def test_an_edited_spawn_line_is_not_a_new_spawn(self) -> None:
        base = BASE_RS.replace("    let y = x + 1;", "    let t = std::thread::Builder::new();\n    let y = x + 1;")
        self.write("shared/x/src/lib.rs", base)
        run(self.repo, "commit", "-qam", "spawn")
        self.write("shared/x/src/lib.rs", base.replace("let t = std", "let mut t = std"))
        self.commit(PREFIX["fix"] + "edit-spawn")
        flags = [f for c in budget.analyse("main", "HEAD") for f in c.flags]
        self.assertNotIn("new thread, task or process spawn", flags)
        self.write("shared/x/src/lib.rs", base.replace("let y = x + 1;", "let y = x + 1;\n    std::thread::spawn(|| ());"))
        run(self.repo, "commit", "-qam", "spawn more")
        flags = [f for c in budget.analyse("main", "HEAD") for f in c.flags]
        self.assertIn("new thread, task or process spawn", flags)

    def test_a_merge_commit_is_not_counted(self) -> None:
        self.write("shared/x/src/lib.rs", BASE_RS.replace("x + 1", "x + 2"))
        self.commit(PREFIX["fix"] + "small")
        run(self.repo, "checkout", "-q", "main")
        body = "\n".join(f"pub fn f{i}() {{}}" for i in range(50))
        self.write("shared/y/src/lib.rs", body)
        run(self.repo, "add", "-A")
        run(self.repo, "commit", "-q", "-m", "main moves on")
        run(self.repo, "checkout", "-q", PREFIX["fix"] + "small")
        run(self.repo, "merge", "--no-commit", "-q", "main")
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(budget.main(["--base", "main"]), 0)

    def test_a_merged_product_change_must_be_in_the_ledger(self) -> None:
        self.write("docs/b.md", "doc\n")
        self.commit("main", "docs only (#6)")
        self.write("shared/x/src/lib.rs", BASE_RS.replace("x + 1", "x + 2"))
        self.commit("main", "a fix (Refs #1) (#7)")
        self.assertEqual(budget.unlogged(self.repo), [], "no ledger in a published tree")
        self.write(budget.LEDGER.replace("*", "maintainers"), "| 2026-12-26 | #70 | Fix |\n")
        missing = budget.unlogged(self.repo)
        self.assertEqual(len(missing), 1)
        self.assertTrue(missing[0].startswith("#7 is merged"))
        self.assertEqual(self.check("main"), 1)
        self.write(budget.LEDGER.replace("*", "maintainers"), "| 2026-12-26 | #7 | Fix |\n")
        self.assertEqual(budget.unlogged(self.repo), [])

    def test_release_branch_is_exempt(self) -> None:
        self.write("shared/x/src/lib.rs", BASE_RS.replace("x + 1", "x + 2"))
        self.commit("release/0.24.0")
        self.assertEqual(self.check("release/0.24.0"), 0)


if __name__ == "__main__":
    unittest.main()
