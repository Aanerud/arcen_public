# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

"""The Pier package installs its own bundles over whatever version is on disk.

A bundle Installer version-checks is skipped when a newer copy is on disk, and
the install still exits 0 and writes the older receipt, so a rollback by
installing the previous package did nothing. These read PackageInfo, which is
what Installer acts on; point ARCEN_PIER_PKG at a built package to check it too.
"""

import importlib.util
import os
import pathlib
import shutil
import unittest


MACOS = pathlib.Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("installer_bundles", MACOS / "installer_bundles.py")
BUNDLES = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(BUNDLES)

# `pkgbuild --analyze` output for the Pier payload, with a nested bundle added.
ANALYZED = [
    {
        "RootRelativeBundlePath": "Applications/Arcen Pier.app",
        "BundleIsRelocatable": True,
        "BundleIsVersionChecked": True,
        "BundleHasStrictIdentifier": True,
        "BundleOverwriteAction": "upgrade",
        "ChildBundles": [
            {
                "RootRelativeBundlePath": "Applications/Arcen Pier.app/Contents/Library/X.bundle",
                "BundleIsRelocatable": True,
                "BundleIsVersionChecked": True,
                "BundleOverwriteAction": "update",
            }
        ],
    },
    {
        "RootRelativeBundlePath": "Library/Audio/Plug-Ins/HAL/ArcenMicrophone.driver",
        "BundleIsRelocatable": True,
        "BundleIsVersionChecked": True,
        "BundleOverwriteAction": "upgrade",
    },
]

# The policy sections of the published 0.23.0 package: every bundle
# version-checked, so the 0.22.3 package over 0.23.0 skipped all three.
PACKAGE_INFO = """<?xml version="1.0" encoding="utf-8"?>
<pkg-info overwrite-permissions="true" relocatable="false" identifier="pier.arcen.tech" version="0.23.0" format-version="2" install-location="/" auth="root">
    <payload numberOfFiles="53" installKBytes="19630"/>
    <bundle path="./Library/Audio/Plug-Ins/HAL/ArcenMicrophone.driver" id="tech.arcen.microphone.driver" CFBundleShortVersionString="0.23.0" CFBundleVersion="0.23.0"/>
    <bundle path="./Applications/Arcen Pier.app" id="pier.arcen.tech" CFBundleShortVersionString="0.23.0" CFBundleVersion="0.23.0"/>
    <bundle path="./Library/PrivilegedHelperTools/Arcen Agent Helper.app" id="pier.arcen.tech.agent" CFBundleShortVersionString="0.23.0" CFBundleVersion="0.23.0"/>
    <bundle-version>{versioned}</bundle-version>
    <upgrade-bundle>{upgraded}</upgrade-bundle>
    <update-bundle/>
    <atomic-update-bundle/>
    <strict-identifier>
        <bundle id="pier.arcen.tech"/>
        <bundle id="pier.arcen.tech.agent"/>
    </strict-identifier>
    <relocate>{relocated}</relocate>
</pkg-info>"""
IDS = ("tech.arcen.microphone.driver", "pier.arcen.tech", "pier.arcen.tech.agent")


def listing(ids):
    return "".join(f'<bundle id="{bundle}"/>' for bundle in ids)


def package_info(versioned=(), upgraded=IDS, relocated=()):
    return PACKAGE_INFO.format(
        versioned=listing(versioned), upgraded=listing(upgraded), relocated=listing(relocated)
    )


class PinTests(unittest.TestCase):
    def test_every_bundle_replaces_any_version_and_stays_put(self):
        entries = [dict(entry) for entry in ANALYZED]
        paths = BUNDLES.pin(entries)
        self.assertEqual(len(paths), 3)
        for bundle in BUNDLES.bundle_entries(entries):
            self.assertIs(bundle["BundleIsVersionChecked"], False, bundle)
            self.assertIs(bundle["BundleIsRelocatable"], False, bundle)
            self.assertEqual(bundle["BundleOverwriteAction"], "upgrade", bundle)

    def test_a_payload_without_bundles_is_refused(self):
        with self.assertRaises(BUNDLES.BundleError):
            BUNDLES.pin([])


class PackageInfoTests(unittest.TestCase):
    def test_the_published_packages_skip_a_newer_bundle(self):
        problems = BUNDLES.package_info_problems(package_info(versioned=IDS))
        self.assertEqual(len(problems), 3, problems)
        self.assertTrue(all("newer version" in problem for problem in problems), problems)

    def test_a_pinned_package_replaces_every_bundle(self):
        self.assertEqual(BUNDLES.package_info_problems(package_info()), [])

    def test_a_relocatable_bundle_is_refused(self):
        problems = BUNDLES.package_info_problems(package_info(relocated=["pier.arcen.tech"]))
        self.assertEqual(problems, ["pier.arcen.tech: pier.arcen.tech is relocatable"])

    def test_a_bundle_that_only_updates_is_refused(self):
        problems = BUNDLES.package_info_problems(package_info(upgraded=IDS[:2]))
        self.assertEqual(
            problems, ["pier.arcen.tech: pier.arcen.tech.agent does not replace the copy on disk"]
        )


@unittest.skipUnless(os.environ.get("ARCEN_PIER_PKG"), "set ARCEN_PIER_PKG to check a built package")
@unittest.skipUnless(shutil.which("pkgutil"), "needs pkgutil")
class BuiltPackageTests(unittest.TestCase):
    def test_the_built_package_replaces_every_bundle(self):
        package = pathlib.Path(os.environ["ARCEN_PIER_PKG"]).resolve()
        self.assertEqual(BUNDLES.package_problems(package), [])


if __name__ == "__main__":
    unittest.main()
