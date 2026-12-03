# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

"""Portable checks of the Windows Deck WiX sources.

The full contract is enforced on the built MSI by verify-msi.ps1 on Windows;
these catch the same mistakes in the sources on any OS, before a Windows
build: a WiX extension creeping in, a changed UpgradeCode, a lost legal file,
a cleanup step that would run on upgrade or impersonate the user, or USB
support that an update could add, or drop, silently.
"""

from __future__ import annotations

import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
NS = {"w": "http://wixtoolset.org/schemas/v4/wxs"}
LEGAL = ["LICENSE", "LICENSE-EXCEPTION.md", "NOTICE", "TRADEMARKS.md", "THIRD_PARTY_NOTICES.md"]
UPGRADE_CODES = {"ArcenDeck.wxs": "2DDC0F1A-DB47-42C2-AE74-EEFF30428FC4"}
# The separate "Arcen USB component" MSI (0.20.0-0.22.1), retired: the Deck
# carries its USB support as a feature and removes that product.
RETIRED_USB_UPGRADE_CODE = "652B4B54-163A-4D12-8DCC-53B868E76B4F"


def load(name: str) -> ET.Element:
    return ET.parse(HERE / "wix" / name).getroot()


def file_names(root: ET.Element) -> list[str]:
    return [element.get("Source", "").rsplit("\\", 1)[-1] for element in root.iter(f"{{{NS['w']}}}File")]


class EveryPackage(unittest.TestCase):
    def test_one_package(self) -> None:
        self.assertEqual(sorted(path.name for path in (HERE / "wix").glob("*.wxs")), sorted(UPGRADE_CODES))

    def test_no_wix_extension_namespace(self) -> None:
        for name in UPGRADE_CODES:
            text = (HERE / "wix" / name).read_text(encoding="utf-8")
            # Only the core namespace: util, ui, firewall… would embed WiX code.
            namespaces = {part.split('"')[1] for part in text.split("xmlns")[1:] if '"' in part}
            self.assertEqual(namespaces, {NS["w"]}, name)

    def test_identity_and_upgrade(self) -> None:
        for name, code in UPGRADE_CODES.items():
            package = load(name).find("w:Package", NS)
            self.assertIsNotNone(package, name)
            assert package is not None
            self.assertEqual(package.get("UpgradeCode"), code, f"{name}: never change an UpgradeCode")
            self.assertEqual(package.get("Scope"), "perMachine", name)
            self.assertEqual(package.get("Manufacturer"), "TUTTIFRUTTI AS", name)
            upgrade = package.find("w:MajorUpgrade", NS)
            self.assertIsNotNone(upgrade, name)
            assert upgrade is not None
            self.assertEqual(upgrade.get("Schedule"), "afterInstallValidate", name)
            self.assertTrue(upgrade.get("DowngradeErrorMessage"), name)

    def test_windows_10_22h2_and_later_on_x64(self) -> None:
        # The build arcen_deck_core::client_os::WINDOWS_MIN_BUILD names; the
        # USB feature has no gate of its own (the Deck greys it out where it
        # is not qualified).
        package = load("ArcenDeck.wxs").find("w:Package", NS)
        assert package is not None
        launches = package.findall("w:Launch", NS)
        self.assertEqual(len(launches), 1)
        self.assertEqual(
            launches[0].get("Condition"), "Installed OR (VersionNT64 AND ARCENWINDOWSBUILD >= 19045)"
        )
        self.assertEqual(
            launches[0].get("Message"),
            "Arcen Deck needs 64-bit Windows 10 version 22H2 (build 19045) or Windows 11.",
        )

    def test_no_usb_service_on_windows_10_until_qualified(self) -> None:
        # Windows 10 (below 22000) gets the Deck without USB support: the
        # LocalSystem service is never installed there, by an install, an
        # upgrade or ADDLOCAL. Windows 11 keeps every earlier rule.
        package = load("ArcenDeck.wxs").find("w:Package", NS)
        assert package is not None
        for feature in package.iter(f"{{{NS['w']}}}Feature"):
            gates = [
                (level.get("Value"), level.get("Condition"))
                for level in feature.findall("w:Level", NS)
                if "ARCENWINDOWSBUILD <" in level.get("Condition", "")
            ]
            if feature.get("Id") == "UsbComponent":
                self.assertEqual(gates, [("0", "ARCENWINDOWSBUILD < 22000")])
            else:
                self.assertEqual(gates, [], feature.get("Id"))
        # The service is only in the gated feature's component groups.
        usb = [f for f in package.iter(f"{{{NS['w']}}}Feature") if f.get("Id") == "UsbComponent"][0]
        groups = {ref.get("Id") for ref in usb.findall("w:ComponentGroupRef", NS)}
        service_groups = {
            group.get("Id")
            for group in package.iter(f"{{{NS['w']}}}ComponentGroup")
            if group.find(".//w:ServiceInstall", NS) is not None
        }
        self.assertTrue(service_groups)
        self.assertLessEqual(service_groups, groups)

    def test_legal_files_in_every_package(self) -> None:
        for name in UPGRADE_CODES:
            self.assertEqual(sorted(set(file_names(load(name))) & set(LEGAL)), sorted(LEGAL), name)

    def test_no_binary_payloads(self) -> None:
        for name in UPGRADE_CODES:
            root = load(name)
            self.assertEqual(list(root.iter(f"{{{NS['w']}}}Binary")), [], name)
            for action in root.iter(f"{{{NS['w']}}}CustomAction"):
                self.assertIsNone(action.get("BinaryRef"), f"{name}: {action.get('Id')}")
                self.assertIsNone(action.get("DllEntry"), f"{name}: {action.get('Id')}")
                self.assertIsNone(action.get("Script"), f"{name}: {action.get('Id')}")


class DeckPackage(unittest.TestCase):
    def setUp(self) -> None:
        self.root = load("ArcenDeck.wxs")

    def test_payload(self) -> None:
        self.assertEqual(
            sorted(file_names(self.root)),
            sorted(["arcen-deck.exe", "arcen-usb-service.exe", "arcen-usb-prepare.exe", *LEGAL]),
        )

    def test_wer_minidumps_only(self) -> None:
        keys = [
            key for key in self.root.iter(f"{{{NS['w']}}}RegistryKey")
            if key.get("Key", "").endswith(r"LocalDumps\arcen-deck.exe")
        ]
        self.assertEqual(len(keys), 1)
        values = {value.get("Name"): value for value in keys[0].findall("w:RegistryValue", NS)}
        self.assertEqual(values["DumpType"].get("Value"), "1")
        self.assertEqual(values["DumpCount"].get("Value"), "5")
        self.assertEqual(values["DumpFolder"].get("Type"), "expandable")
        self.assertEqual(values["DumpFolder"].get("Value"), r"%LOCALAPPDATA%\Arcen\Deck\CrashDumps")
        self.assertEqual(keys[0].get("Root"), "HKLM")
        self.assertEqual(keys[0].get("ForceDeleteOnUninstall"), "yes")


class UsbFeature(unittest.TestCase):
    def setUp(self) -> None:
        self.root = load("ArcenDeck.wxs")
        self.package = self.root.find("w:Package", NS)
        assert self.package is not None
        features = {feature.get("Id"): feature for feature in self.package.findall("w:Feature", NS)}
        self.assertEqual(sorted(features), ["Deck", "UsbComponent"])
        self.feature = features["UsbComponent"]

    def test_privileged_parts_are_only_in_the_usb_feature(self) -> None:
        groups = {group.get("Id"): group for group in self.package.findall("w:ComponentGroup", NS)}
        refs = sorted(ref.get("Id", "") for ref in self.feature.findall("w:ComponentGroupRef", NS))
        self.assertEqual(refs, ["UsbProgram", "UsbRegistration"])
        services = [s for name, group in groups.items() for s in group.iter(f"{{{NS['w']}}}ServiceInstall")
                    if name == "UsbProgram"]
        self.assertEqual(len(services), 1)
        self.assertEqual(len(list(self.root.iter(f"{{{NS['w']}}}ServiceInstall"))), 1)
        # The service's binary is its component's key path.
        component = next(c for c in groups["UsbProgram"] if services[0] in list(c))
        files = component.findall("w:File", NS)
        self.assertEqual([(f.get("Id"), f.get("KeyPath")) for f in files], [("ArcenUsbServiceExe", "yes")])

    def test_on_for_new_installs_and_where_usb_support_is_installed_off_for_deck_only_updates(self) -> None:
        # Level 200 > INSTALLLEVEL 100: off by default, ADDLOCAL still works
        # (Level 0 disables the feature outright: Windows 10 only).
        self.assertEqual(self.feature.get("Level"), "1")
        levels = self.feature.findall("w:Level", NS)
        self.assertEqual(
            [(level.get("Value"), level.get("Condition")) for level in levels],
            [
                (
                    "200",
                    "WIX_UPGRADE_DETECTED AND NOT ARCENUSBSERVICE AND NOT ARCENUSBCOMPONENTFOUND"
                    " AND ARCENWINDOWSBUILD >= 22000",
                ),
                ("0", "ARCENWINDOWSBUILD < 22000"),
            ],
        )
        self.assertIsNone(self.feature.get("AllowAbsent"))
        upgrade = self.package.find("w:MajorUpgrade", NS)
        assert upgrade is not None
        # Feature states are decided above, never copied from an old Deck
        # that had no such feature.
        self.assertEqual(upgrade.get("MigrateFeatures"), "no")
        searches = {
            search.get("Id"): search for search in self.package.iter(f"{{{NS['w']}}}RegistrySearch")
        }
        search = searches["ArcenUsbServiceSearch"]
        self.assertEqual(
            (search.get("Root"), search.get("Key"), search.get("Name")),
            ("HKLM", r"SYSTEM\CurrentControlSet\Services\ArcenUsbComponent", "ImagePath"),
        )

    def test_the_retired_component_is_removed_and_its_old_msi_refused(self) -> None:
        upgrades = [u for u in self.package.findall("w:Upgrade", NS)]
        self.assertEqual([u.get("Id") for u in upgrades], [RETIRED_USB_UPGRADE_CODE])
        version = upgrades[0].find("w:UpgradeVersion", NS)
        assert version is not None
        self.assertEqual(version.get("Property"), "ARCENUSBCOMPONENTFOUND")
        self.assertNotEqual(version.get("OnlyDetect"), "yes")
        self.assertEqual(version.get("MigrateFeatures"), "no")
        group = next(g for g in self.package.findall("w:ComponentGroup", NS) if g.get("Id") == "UsbRegistration")
        values = list(group.iter(f"{{{NS['w']}}}RegistryValue"))
        self.assertEqual(len(values), 1)
        packed = "45B4B256A36121D4D8CC358B867EB6F4"
        self.assertEqual(values[0].get("Key"), rf"SOFTWARE\Classes\Installer\UpgradeCodes\{packed}")
        self.assertEqual(values[0].get("Name"), "$(var.ArcenProductCodePacked)")
        self.assertEqual(self.package.get("ProductCode"), "$(var.ArcenProductCode)")

    def test_an_install_never_drops_installed_usb_support(self) -> None:
        guard = self.actions()["ArcenUsbKeepGuard"]
        self.assertTrue(guard.get("Error"))
        custom = self.scheduled()["ArcenUsbKeepGuard"]
        self.assertEqual(custom.get("After"), "CostFinalize")
        self.assertEqual(
            custom.get("Condition"),
            "NOT Installed AND (ARCENUSBSERVICE OR ARCENUSBCOMPONENTFOUND) AND NOT (&UsbComponent=3)",
        )

    def test_service(self) -> None:
        services = list(self.root.iter(f"{{{NS['w']}}}ServiceInstall"))
        self.assertEqual(len(services), 1)
        service = services[0]
        self.assertEqual(service.get("Name"), "ArcenUsbComponent")
        self.assertEqual(service.get("Account"), "LocalSystem")
        self.assertEqual(service.get("Start"), "auto")
        self.assertEqual(service.get("Type"), "ownProcess")
        # MsiServiceConfigFailureActions fails with error 1939 (see the .wxs).
        self.assertEqual(list(self.root.iter(f"{{{NS['w']}}}ServiceConfigFailureActions")), [])
        control = next(self.root.iter(f"{{{NS['w']}}}ServiceControl"))
        # No Windows Installer start: a start that is not running within
        # 30 s becomes error 1920 and aborts the install (field report).
        self.assertEqual(
            (control.get("Start"), control.get("Stop"), control.get("Remove")),
            (None, "both", "uninstall"),
        )

    def actions(self) -> dict[str, ET.Element]:
        return {action.get("Id", ""): action for action in self.root.iter(f"{{{NS['w']}}}CustomAction")}

    def scheduled(self) -> dict[str, ET.Element]:
        return {custom.get("Action", ""): custom for custom in self.root.iter(f"{{{NS['w']}}}Custom")}

    def test_four_system_custom_actions_and_only_the_start_path_ignores_failure(self) -> None:
        actions = {name: action for name, action in self.actions().items() if name != "ArcenUsbKeepGuard"}
        self.assertEqual(
            sorted(actions),
            [
                "ArcenUsbRepairRoot",
                "ArcenUsbServiceFailureActions",
                "ArcenUsbServiceStart",
                "ArcenUsbUninstallCleanup",
            ],
        )
        for action in actions.values():
            self.assertEqual(action.get("Execute"), "deferred")
            self.assertEqual(action.get("Impersonate"), "no")
        returns = {name: action.get("Return") for name, action in actions.items()}
        self.assertEqual(
            returns,
            {
                "ArcenUsbRepairRoot": "ignore",
                "ArcenUsbServiceFailureActions": "check",
                "ArcenUsbServiceStart": "ignore",
                "ArcenUsbUninstallCleanup": "check",
            },
        )

    def test_folder_repair_then_start_whenever_the_service_stays_installed(self) -> None:
        installed = "($UsbServiceExe=3) OR (?UsbServiceExe=3 AND NOT ($UsbServiceExe=2))"
        repair = self.actions()["ArcenUsbRepairRoot"]
        self.assertEqual((repair.get("FileRef"), repair.get("ExeCommand")), ("ArcenUsbServiceExe", "repair-root"))
        start = self.actions()["ArcenUsbServiceStart"]
        self.assertEqual(start.get("ExeCommand"), '"[System64Folder]sc.exe" start ArcenUsbComponent')
        scheduled = self.scheduled()
        self.assertEqual(scheduled["ArcenUsbRepairRoot"].get("Before"), "StartServices")
        self.assertEqual(scheduled["ArcenUsbServiceStart"].get("After"), "StartServices")
        for name in ("ArcenUsbRepairRoot", "ArcenUsbServiceStart"):
            self.assertEqual(scheduled[name].get("Condition"), installed, name)

    def test_uninstall_cleanup_runs_our_exe_on_real_uninstall_only(self) -> None:
        cleanup = self.actions()["ArcenUsbUninstallCleanup"]
        self.assertEqual(cleanup.get("FileRef"), "ArcenUsbServiceExe")
        self.assertEqual(cleanup.get("ExeCommand"), "uninstall")
        custom = self.scheduled()["ArcenUsbUninstallCleanup"]
        self.assertEqual(custom.get("After"), "StopServices")
        # Any removal of the service executable, except by a major upgrade.
        self.assertEqual(custom.get("Condition"), "($UsbServiceExe=2) AND NOT UPGRADINGPRODUCTCODE")

    def test_failure_actions_set_by_system_sc_before_start(self) -> None:
        step = self.actions()["ArcenUsbServiceFailureActions"]
        self.assertEqual(step.get("Directory"), "System64Folder")
        self.assertTrue(step.get("ExeCommand", "").startswith('"[System64Folder]sc.exe" failure ArcenUsbComponent '))
        custom = self.scheduled()["ArcenUsbServiceFailureActions"]
        self.assertEqual(custom.get("After"), "InstallServices")
        # Whenever the service is being installed, ADDLOCAL included.
        self.assertEqual(custom.get("Condition"), "$UsbServiceExe=3")

    def test_install_folder_cannot_be_redirected(self) -> None:
        # A public (all upper-case) Id could be set on the msiexec command
        # line and put the LocalSystem service in a user-writable folder.
        for directory in self.root.iter(f"{{{NS['w']}}}Directory"):
            identifier = directory.get("Id", "")
            self.assertNotEqual(identifier, identifier.upper(), identifier)

    def test_nothing_is_created_in_programdata(self) -> None:
        # A folder Windows Installer makes in %ProgramData% inherits a grant
        # that lets every user add to it; the service refuses such a folder,
        # which failed the 0.22.0 and 0.22.1 installs with error 1920 on a PC
        # without a Pier. The service creates its folders itself, protected.
        self.assertNotIn("CommonAppDataFolder", {d.get("Id") for d in self.root.iter(f"{{{NS['w']}}}StandardDirectory")})
        for element in ("CreateFolder", "RemoveFolder", "RemoveFile"):
            self.assertEqual(list(self.root.iter(f"{{{NS['w']}}}{element}")), [], element)

    def test_event_source(self) -> None:
        keys = [key.get("Key") for key in self.root.iter(f"{{{NS['w']}}}RegistryKey")]
        self.assertIn(r"SYSTEM\CurrentControlSet\Services\EventLog\Application\ArcenUsbComponent", keys)
        values = {value.get("Name"): value.get("Value") for value in self.root.iter(f"{{{NS['w']}}}RegistryValue")}
        self.assertEqual(values["EventMessageFile"], r"%SystemRoot%\System32\EventCreate.exe")


if __name__ == "__main__":
    unittest.main()
