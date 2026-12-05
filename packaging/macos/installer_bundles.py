#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

"""Make Installer lay down every bundle in the Pier package, in either direction.

`pkgbuild --analyze` describes each bundle in a payload with defaults that
suit an app store, not a host whose administrator rolls it back:

* `BundleIsRelocatable` true: Installer looks for a copy with the same
  identifier anywhere on the disk and updates that instead of the path in the
  payload, so a renamed backup is "upgraded" and /Applications stays stale.
* `BundleIsVersionChecked` true: "Don't install bundle if newer version on
  disk" (pkgbuild(1)). Installing an older Pier over a newer one exits 0 and
  writes the older receipt, while PackageKit logs "Skipping component …
  because the version … is already installed" for every bundle and leaves the
  newer files in place.

`pin` turns both off and asks for `BundleOverwriteAction` "upgrade", which
pkgbuild(1) documents as "the bundle in the package atomically replaces any
version on disk" with no version checking. `check` reads the PackageInfo of a
built package, which is what Installer acts on, and fails unless every bundle
is in `upgrade-bundle` and none is in `bundle-version` or `relocate`.

Usage:
  installer_bundles.py pin COMPONENT_PLIST   rewrite `pkgbuild --analyze` output in place
  installer_bundles.py check PKG             fail unless every bundle in PKG (component
                                             or product) installs whatever is on disk
"""

from __future__ import annotations

import argparse
import plistlib
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ElementTree
from pathlib import Path


class BundleError(Exception):
    pass


def bundle_entries(entries: list[dict]) -> list[dict]:
    """Every bundle description, nested `ChildBundles` included."""
    found = []
    for entry in entries:
        found.append(entry)
        found += bundle_entries(entry.get("ChildBundles", []))
    return found


def pin(entries: list[dict]) -> list[str]:
    bundles = bundle_entries(entries)
    if not bundles:
        raise BundleError("pkgbuild found no bundles to pin")
    for bundle in bundles:
        bundle["BundleIsRelocatable"] = False
        bundle["BundleIsVersionChecked"] = False
        bundle["BundleOverwriteAction"] = "upgrade"
    return [bundle["RootRelativeBundlePath"] for bundle in bundles]


def package_info_problems(text: str) -> list[str]:
    root = ElementTree.fromstring(text)
    # The payload's bundles carry a path; the policy sections name them by id.
    bundles = sorted({bundle.get("id") for bundle in root.iter("bundle") if bundle.get("path")})
    identifier = root.get("identifier", "?")
    if not bundles:
        return [f"{identifier}: the package describes no bundles"]

    def listed(section: str) -> set[str]:
        return {bundle.get("id") for bundle in root.findall(f"{section}/bundle")}

    problems = []
    for bundle in sorted(listed("bundle-version")):
        problems.append(f"{identifier}: {bundle} is skipped when a newer version is on disk")
    for bundle in sorted(listed("relocate")):
        problems.append(f"{identifier}: {bundle} is relocatable")
    upgraded = listed("upgrade-bundle")
    for bundle in bundles:
        if bundle not in upgraded:
            problems.append(f"{identifier}: {bundle} does not replace the copy on disk")
    return problems


def package_problems(package: Path) -> list[str]:
    with tempfile.TemporaryDirectory(prefix=".installer-bundles.", dir=package.parent) as scratch:
        expanded = Path(scratch) / "expanded"
        subprocess.run(
            ["pkgutil", "--expand", str(package), str(expanded)],
            check=True,
            capture_output=True,
        )
        infos = sorted(expanded.rglob("PackageInfo"))
        if not infos:
            return [f"{package.name} has no component package"]
        problems = []
        for info in infos:
            problems += package_info_problems(info.read_text(encoding="utf-8"))
        return problems


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("pin").add_argument("plist", type=Path)
    commands.add_parser("check").add_argument("package", type=Path)
    args = parser.parse_args(argv)
    try:
        if args.command == "pin":
            with args.plist.open("rb") as stream:
                entries = plistlib.load(stream)
            for path in pin(entries):
                print(f"    {path}: replaced in either direction, never relocated")
            with args.plist.open("wb") as stream:
                plistlib.dump(entries, stream)
            return 0
        problems = package_problems(args.package.resolve())
        for problem in problems:
            print(f"error: {problem}", file=sys.stderr)
        return 1 if problems else 0
    except (BundleError, subprocess.CalledProcessError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
