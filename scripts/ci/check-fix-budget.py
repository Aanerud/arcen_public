#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

"""Enforce earned differences: a fix stays a fix.

The published release (``scripts/ci/public-baseline.toml``) is the baseline.
Every change is one of three classes (``AGENTS.md``, "Earned differences"):

* **Fix** (``fix/`` branch, ``Change-Class: Fix``): at most 30 changed
  product-code lines and 3 product files, and no contract change.
* **Repair** (``repair/``): at most 100 lines or any contract change, with
  the maintainers' agreement recorded as a ``Repair-Approved-By:`` trailer.
* **Rewrite** (``rewrite/``): any size, only with an approved
  earned-difference record named by an ``Earned-Difference:`` trailer.

Only product code counts: code files under ``shared/``, ``hosts/``,
``clients/`` and ``packaging/``. Tests (test directories, test files and
``#[cfg(test)]`` items), comments and blank lines do not. A contract change is
a changed or removed function signature, a change inside ``Drop``, a changed
timeout or bound, or a new thread or task spawn: the kinds of change that broke
callers that still compiled.

Usage::

    check-fix-budget.py                     # branch + staged changes (pre-commit)
    check-fix-budget.py --base origin/main --head HEAD --branch "$BRANCH"   # CI

Exit 0 when the change fits its class, 1 when it does not, 2 on a usage or
git error. ``ARCEN_FIX_BUDGET_ALLOW=1`` reports but does not refuse; say why in
the commit message.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

FIX_LINES = 30
FIX_FILES = 3
REPAIR_LINES = 100

PRODUCT_ROOTS = ("shared/", "hosts/", "clients/", "packaging/")
CODE_SUFFIXES = {
    ".rs", ".c", ".cc", ".cpp", ".h", ".hpp", ".m", ".mm", ".swift",
    ".ps1", ".psm1", ".sh", ".py", ".wxs",
}
TEST_DIRS = {"tests", "benches", "examples", "fixtures", "testdata"}
HASH_COMMENT_SUFFIXES = {".py", ".sh", ".ps1", ".psm1"}
EXEMPT_PREFIXES = ("release/",)
CLASSES = ("Fix", "Repair", "Rewrite")

FN_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?"
    r"(?:extern\s+\"[^\"]*\"\s+)?fn\s+(\w+)"
)
TIMEOUT_RE = re.compile(
    r"Duration::from_|const\s+[A-Z0-9_]*(?:TIMEOUT|WAIT|BOUND|DEADLINE|INTERVAL|RETRY|GRACE)"
)
SPAWN_RE = re.compile(r"\bspawn(?:_blocking|_local)?\s*\(|thread::Builder::new|Command::new")


@dataclass
class FileChange:
    path: str
    added: int = 0
    removed: int = 0
    flags: list[str] = field(default_factory=list)
    spawns: int = 0

    @property
    def lines(self) -> int:
        return self.added + self.removed


# The maintainers' record of every change (AGENTS.md, "Keep the record").
LEDGER = "docs/*/earned-differences.md"
LEDGER_SINCE = "2026-12-10T00:00:00Z"
MERGED_PR = re.compile(r"^Merge pull request #(\d+)|\(#(\d+)\)$")


def git(*args: str, check: bool = True) -> str:
    result = subprocess.run(
        ["git", *args], capture_output=True, text=True, check=False
    )
    if check and result.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)}: {result.stderr.strip()}")
    return result.stdout


def is_product_code(path: str) -> bool:
    if not path.startswith(PRODUCT_ROOTS):
        return False
    p = Path(path)
    if p.suffix not in CODE_SUFFIXES:
        return False
    if any(part in TEST_DIRS for part in p.parts):
        return False
    name = p.name
    stem = p.stem
    return not (
        name == "tests.rs"
        or stem.endswith("_tests")
        or stem.endswith("_test")
        or stem.startswith("test_")
    )


def is_comment_or_blank(line: str, suffix: str) -> bool:
    s = line.strip()
    if not s:
        return True
    if s.startswith(("//", "/*", "*/", "<!--")) or s == "*" or s.startswith("* "):
        return True
    return suffix in HASH_COMMENT_SUFFIXES and s.startswith("#")


def block_ranges(text: str, opener: re.Pattern[str]) -> list[tuple[int, int]]:
    """1-based inclusive line ranges of brace blocks whose header matches."""
    lines = text.splitlines()
    ranges: list[tuple[int, int]] = []
    i = 0
    while i < len(lines):
        if opener.search(lines[i]):
            start = i
            depth = 0
            seen = False
            j = i
            while j < len(lines):
                code = lines[j].split("//", 1)[0]
                for ch in code:
                    if ch == "{":
                        depth += 1
                        seen = True
                    elif ch == "}":
                        depth -= 1
                if seen and depth <= 0:
                    break
                if not seen and code.rstrip().endswith(";"):
                    break
                j += 1
            ranges.append((start + 1, j + 1))
            i = j + 1
        else:
            i += 1
    return ranges


CFG_TEST_RE = re.compile(r"#\[cfg\((?:all\()?test")


def test_ranges(text: str) -> list[tuple[int, int]]:
    """Lines of ``#[cfg(test)]`` items: the attribute and the item after it."""
    lines = text.splitlines()
    ranges: list[tuple[int, int]] = []
    for idx, line in enumerate(lines):
        if CFG_TEST_RE.search(line):
            j = idx + 1
            while j < len(lines) and lines[j].strip().startswith("#["):
                j += 1
            if j < len(lines):
                tail = "\n".join(lines[j:])
                block = block_ranges(tail, re.compile(r"."))
                if block:
                    ranges.append((idx + 1, j + block[0][1]))
    return ranges


DROP_RE = re.compile(r"\bfn\s+drop\s*\(\s*&mut\s+self\s*\)")


def in_ranges(n: int, ranges: list[tuple[int, int]]) -> bool:
    return any(a <= n <= b for a, b in ranges)


def file_text(ref: str | None, path: str) -> str:
    if ref is None:
        out = subprocess.run(
            ["git", "show", f":{path}"], capture_output=True, text=True, check=False
        )
    else:
        out = subprocess.run(
            ["git", "show", f"{ref}:{path}"], capture_output=True, text=True, check=False
        )
    return out.stdout if out.returncode == 0 else ""


HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")


def analyse(base: str, head: str | None) -> list[FileChange]:
    """Changed product-code lines from ``base`` to ``head`` (``None``: the index)."""
    diff_args = ["diff", "-U0", "--no-color", "--no-ext-diff", "-M"]
    diff_args += ["--cached", base] if head is None else [base, head]
    diff = git(*diff_args)
    changes: list[FileChange] = []
    current: FileChange | None = None
    old_path = new_path = ""
    old_tests: list[tuple[int, int]] = []
    new_tests: list[tuple[int, int]] = []
    old_drop: list[tuple[int, int]] = []
    new_drop: list[tuple[int, int]] = []
    removed_fns: set[str] = set()
    added_fns: set[str] = set()
    old_no = new_no = 0
    suffix = ""
    in_header = False

    def finish() -> None:
        if current is None:
            return
        for name in sorted(removed_fns & added_fns):
            current.flags.append(f"signature changed: fn {name}")
        for name in sorted(removed_fns - added_fns):
            current.flags.append(f"function removed or renamed: fn {name}")
        if current.spawns > 0:
            current.flags.append("new thread, task or process spawn")
        if current.lines or current.flags:
            changes.append(current)

    for raw in diff.splitlines():
        if raw.startswith("diff --git "):
            finish()
            current = None
            removed_fns, added_fns = set(), set()
            in_header = True
            continue
        if in_header and raw.startswith("--- "):
            old_path = raw[4:].removeprefix("a/")
            continue
        if in_header and raw.startswith("+++ "):
            in_header = False
            new_path = raw[4:].removeprefix("b/")
            path = new_path if new_path != "/dev/null" else old_path
            if not is_product_code(path):
                current = None
                continue
            current = FileChange(path)
            suffix = Path(path).suffix
            old_text = file_text(base, old_path) if old_path != "/dev/null" else ""
            new_text = file_text(head, new_path) if new_path != "/dev/null" else ""
            if suffix == ".rs":
                old_tests, new_tests = test_ranges(old_text), test_ranges(new_text)
                old_drop = block_ranges(old_text, DROP_RE)
                new_drop = block_ranges(new_text, DROP_RE)
            else:
                old_tests = new_tests = old_drop = new_drop = []
            continue
        if current is None:
            continue
        m = HUNK_RE.match(raw)
        if m:
            in_header = False
            old_no = int(m.group(1))
            new_no = int(m.group(3))
            continue
        if raw.startswith("-"):
            line = raw[1:]
            n = old_no
            old_no += 1
            if in_ranges(n, old_tests) or is_comment_or_blank(line, suffix):
                continue
            current.removed += 1
            if suffix == ".rs":
                fn = FN_RE.match(line)
                if fn:
                    removed_fns.add(fn.group(1))
                note_flags(current, line, in_ranges(n, old_drop), added=False)
        elif raw.startswith("+"):
            line = raw[1:]
            n = new_no
            new_no += 1
            if in_ranges(n, new_tests) or is_comment_or_blank(line, suffix):
                continue
            current.added += 1
            if suffix == ".rs":
                fn = FN_RE.match(line)
                if fn:
                    added_fns.add(fn.group(1))
                note_flags(current, line, in_ranges(n, new_drop), added=True)
    finish()
    return changes


def note_flags(change: FileChange, line: str, in_drop: bool, added: bool) -> None:
    def flag(text: str) -> None:
        if text not in change.flags:
            change.flags.append(text)

    if in_drop or "impl Drop for" in line:
        flag("Drop behaviour changed")
    if TIMEOUT_RE.search(line):
        flag("timeout or bound changed")
    if SPAWN_RE.search(line):
        if added:
            change.spawns += 1
        else:
            change.spawns -= 1


def trailers(base: str, head: str | None) -> dict[str, str]:
    if head is None:
        return {}
    log = git("log", "--format=%B", f"{base}..{head}", check=False)
    found: dict[str, str] = {}
    for line in log.splitlines():
        m = re.match(r"^(Change-Class|Repair-Approved-By|Earned-Difference):\s*(.+)$", line)
        if m:
            found.setdefault(m.group(1), m.group(2).strip())
    return found


def resolve_class(explicit: str | None, found: dict[str, str], branch: str) -> str | None:
    for candidate in (explicit, os.environ.get("ARCEN_CHANGE_CLASS"), found.get("Change-Class")):
        if candidate:
            for c in CLASSES:
                if candidate.strip().lower() == c.lower():
                    return c
            raise ValueError(f"unknown change class {candidate!r}; use Fix, Repair or Rewrite")
    for c in CLASSES:
        if branch.startswith(c.lower() + "/"):
            return c
    return None


def baseline_tag(repo: Path) -> str | None:
    cfg = repo / "scripts" / "ci" / "public-baseline.toml"
    if not cfg.is_file():
        return None
    m = re.search(r'^tag\s*=\s*"([^"]+)"', cfg.read_text(), re.MULTILINE)
    return m.group(1) if m else None


def verdict(
    cls: str | None, changes: list[FileChange], found: dict[str, str], branch: str,
    head_is_index: bool, repo: Path,
) -> list[str]:
    """Reasons the change does not fit its class; empty when it does."""
    lines = sum(c.lines for c in changes)
    files = len(changes)
    flags = [f"{c.path}: {f}" for c in changes for f in c.flags]
    if not changes:
        return []
    if branch.startswith(EXEMPT_PREFIXES):
        return []
    if cls is None:
        return [
            f"product code changed ({lines} lines in {files} files) on an unclassified "
            f"branch {branch!r}: use a fix/, repair/ or rewrite/ branch or a "
            "Change-Class: trailer (AGENTS.md, Earned differences)"
        ]
    problems: list[str] = []
    if cls == "Fix":
        if lines > FIX_LINES:
            problems.append(f"{lines} changed lines > Fix limit {FIX_LINES}")
        if files > FIX_FILES:
            problems.append(f"{files} product files > Fix limit {FIX_FILES}")
        problems += [f"contract change in a Fix: {f}" for f in flags]
        if problems:
            problems.append("this is not a Fix: stop and agree a Repair with the maintainers")
    elif cls == "Repair":
        if lines > REPAIR_LINES:
            problems.append(f"{lines} changed lines > Repair limit {REPAIR_LINES}: this is a Rewrite")
        if not head_is_index and "Repair-Approved-By" not in found:
            problems.append("a Repair needs the maintainers' agreement: add a Repair-Approved-By: trailer")
    elif cls == "Rewrite":
        record = found.get("Earned-Difference")
        if not head_is_index:
            if not record:
                problems.append("a Rewrite needs an Earned-Difference: trailer naming its record")
            elif not (repo / record).is_file():
                problems.append(f"earned-difference record {record} does not exist")
    return problems


def unlogged(repo: Path) -> list[str]:
    """Product changes merged since LEDGER_SINCE that the ledger does not name.

    The ledger is the maintainers' own and is not published: without it there
    is nothing to check. Its copy on main counts too, for a branch cut earlier.
    """
    ledger = next(repo.glob(LEDGER), None)
    if ledger is None:
        return []
    path = ledger.relative_to(repo).as_posix()
    main_ref = "origin/main" if git("rev-parse", "-q", "--verify", "origin/main", check=False).strip() else "main"
    text = ledger.read_text(encoding="utf-8") + git("show", f"{main_ref}:{path}", check=False)
    log = git("log", "--first-parent", f"--since={LEDGER_SINCE}", "--format=%H %s", main_ref, check=False)
    missing = []
    for entry in log.splitlines():
        sha, _, subject = entry.partition(" ")
        merged = MERGED_PR.search(subject)
        if merged is None or subject.startswith("chore(release)"):
            continue
        number = merged[1] or merged[2]
        if f"| #{number} |" not in text and analyse(f"{sha}^1", sha):
            missing.append(f"#{number} is merged but has no line in {path}: {subject}")
    return missing


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", help="base ref (default: merge-base with origin/main or main)")
    parser.add_argument("--head", help="head ref (default: the staged index)")
    parser.add_argument("--branch", help="branch name (default: current branch)")
    parser.add_argument("--class", dest="cls", help="Fix, Repair or Rewrite")
    args = parser.parse_args(argv)

    try:
        repo = Path(git("rev-parse", "--show-toplevel").strip())
        os.chdir(repo)
        branch = args.branch or git("rev-parse", "--abbrev-ref", "HEAD", check=False).strip()
        base = args.base
        if base is None:
            for candidate in ("origin/main", "main"):
                mb = git("merge-base", candidate, "HEAD", check=False).strip()
                if mb:
                    base = mb
                    break
        if base is None:
            print("check-fix-budget: no base found; skipped", file=sys.stderr)
            return 0
        found = trailers(base, args.head)
        cls = resolve_class(args.cls, found, branch)
        changes = analyse(base, args.head)
    except (RuntimeError, ValueError) as error:
        print(f"check-fix-budget: {error}", file=sys.stderr)
        return 2

    if args.head is None and git("rev-parse", "-q", "--verify", "MERGE_HEAD", check=False).strip():
        print("check-fix-budget: merge commit; its sides were checked as their own changes",
              file=sys.stderr)
        return 0

    if branch == "HEAD" and not args.cls and not os.environ.get("ARCEN_CHANGE_CLASS"):
        print("check-fix-budget: detached HEAD, no class given; skipped", file=sys.stderr)
        return 0

    lines = sum(c.lines for c in changes)
    print(f"check-fix-budget: class={cls or 'unclassified'} branch={branch} "
          f"product lines={lines} files={len(changes)}")
    tag = baseline_tag(repo)
    for c in changes:
        distance = ""
        if tag and git("rev-parse", "--verify", "--quiet", tag, check=False).strip():
            stat = git("diff", "--shortstat", tag, "HEAD", "--", c.path, check=False).strip()
            distance = f"  [vs public {tag}: {stat or 'identical'}]"
        print(f"  {c.path}: +{c.added} -{c.removed}{distance}")
        for f in c.flags:
            print(f"    contract: {f}")

    problems = verdict(cls, changes, found, branch, args.head is None, repo) + unlogged(repo)
    if not problems:
        return 0
    for p in problems:
        print(f"check-fix-budget: {p}", file=sys.stderr)
    if os.environ.get("ARCEN_FIX_BUDGET_ALLOW") == "1":
        print("check-fix-budget: NOTE overridden via ARCEN_FIX_BUDGET_ALLOW=1; "
              "say why in the commit message", file=sys.stderr)
        return 0
    return 1


if __name__ == "__main__":
    sys.exit(main())
