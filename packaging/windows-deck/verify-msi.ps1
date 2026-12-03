# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

<#
.SYNOPSIS
Checks a built Windows Deck MSI against the packaging contract.

.DESCRIPTION
Reads the MSI database read-only through the Windows Installer automation
interface and fails on anything the packaging policy forbids:

- no Binary-table payload and no DLL, script or embedded-EXE custom action,
  so no WiX (MS-RL) code ships inside an Arcen MSI and nothing runs that is
  not one of our own installed, signed-with-the-package executables;
- exactly the expected files, including the five legal files;
- the build ID in the package properties;
- the Deck: per-machine, the Start-menu shortcut, WER LocalDumps as
  minidumps;
- its USB support, the feature UsbComponent: on unless an older Deck
  without it is upgraded, the retired separate component removed by the
  upgrade, an install that would drop it refused, and the Deck registered
  under the retired component's UpgradeCode while it is installed;
- in that feature: the LocalSystem auto-start service, its failure actions,
  stop/remove on uninstall (and no Windows Installer start, which turns a
  slow start into error 1920), the folder repair and the sc.exe start that
  never fail the install, the event-log source, no folder in %ProgramData%
  (the service creates its own), and the deferred, non-impersonated
  uninstall cleanup scheduled after StopServices and skipped on upgrade.

Usage: verify-msi.ps1 -Msi "Arcen Deck.msi" -Kind Deck -BuildId <id> [-ReleaseCandidate 0|1]
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Msi,
    [Parameter(Mandatory = $true)][ValidateSet("Deck")][string]$Kind,
    [Parameter(Mandatory = $true)][string]$BuildId,
    [ValidateSet("0", "1")][string]$ReleaseCandidate = "1"
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = "Stop"

$path = (Resolve-Path -LiteralPath $Msi).Path
$installer = New-Object -ComObject WindowsInstaller.Installer
# 0 = msiOpenDatabaseModeReadOnly
$database = $installer.OpenDatabase($path, 0)
$failures = New-Object System.Collections.Generic.List[string]

function Fail([string]$Message) { $failures.Add($Message) }

function Test-Table([string]$Name) {
    $view = $database.OpenView("SELECT ``Name`` FROM ``_Tables`` WHERE ``Name`` = '$Name'")
    [void]$view.Execute()
    $record = $view.Fetch()
    [void]$view.Close()
    return ($null -ne $record)
}

function Get-Rows([string]$Table, [string[]]$Columns) {
    $rows = New-Object System.Collections.Generic.List[object]
    if (Test-Table $Table) {
        $select = ($Columns | ForEach-Object { "``$_``" }) -join ", "
        $view = $database.OpenView("SELECT $select FROM ``$Table``")
        [void]$view.Execute()
        while ($true) {
            $record = $view.Fetch()
            if ($null -eq $record) { break }
            $fields = [ordered]@{}
            for ($index = 0; $index -lt $Columns.Count; $index++) {
                $fields[$Columns[$index]] = [string]$record.StringData($index + 1)
            }
            $rows.Add((New-Object PSObject -Property $fields))
        }
        [void]$view.Close()
    }
    return $rows.ToArray()
}

function Get-Property([string]$Name) {
    foreach ($entry in Get-Rows "Property" @("Property", "Value")) {
        if ($entry.Property -eq $Name) { return $entry.Value }
    }
    return $null
}

# --- common -------------------------------------------------------------------
if ((Get-Property "ARCENBUILDID") -ne $BuildId) {
    Fail "ARCENBUILDID is '$(Get-Property 'ARCENBUILDID')', expected '$BuildId'"
}
if ((Get-Property "ARCENRELEASECANDIDATE") -ne $ReleaseCandidate) {
    Fail "ARCENRELEASECANDIDATE is '$(Get-Property 'ARCENRELEASECANDIDATE')', expected '$ReleaseCandidate'"
}
$comments = Get-Property "ARPCOMMENTS"
if (($ReleaseCandidate -eq "0") -ne ("$comments".StartsWith("Lab preview, not a release candidate."))) {
    Fail "Apps & features comment '$comments' misstates the release-candidate state"
}
if ((Get-Property "ALLUSERS") -ne "1") {
    Fail "not a per-machine package (ALLUSERS='$(Get-Property 'ALLUSERS')')"
}
if ((Get-Property "Manufacturer") -ne "TUTTIFRUTTI AS") {
    Fail "Manufacturer is '$(Get-Property 'Manufacturer')'"
}
# The Deck's own UpgradeCode, and the retired separate USB component's,
# whose products this package removes (never only detects: 0x2 OnlyDetect).
$RetiredUsbUpgradeCode = "{652B4B54-163A-4D12-8DCC-53B868E76B4F}"
foreach ($upgrade in Get-Rows "Upgrade" @("UpgradeCode", "Attributes", "ActionProperty")) {
    if ($upgrade.UpgradeCode -eq $RetiredUsbUpgradeCode) {
        if ($upgrade.ActionProperty -ne "ARCENUSBCOMPONENTFOUND" -or (([int]$upgrade.Attributes) -band 0x2)) {
            Fail "the retired USB component's Upgrade row is '$($upgrade.ActionProperty)' attributes $($upgrade.Attributes)"
        }
    } elseif ($upgrade.UpgradeCode -ne (Get-Property "UpgradeCode")) {
        Fail "Upgrade table names a foreign UpgradeCode $($upgrade.UpgradeCode)"
    }
}
if (-not (@(Get-Rows "Upgrade" @("UpgradeCode")) | Where-Object { $_.UpgradeCode -eq $RetiredUsbUpgradeCode })) {
    Fail "the retired USB component is not removed by an upgrade"
}
if (-not @(Get-Rows "Upgrade" @("UpgradeCode")).Count) {
    Fail "no Upgrade rows: MajorUpgrade is missing"
}

$binaries = @(Get-Rows "Binary" @("Name"))
if ($binaries.Count) {
    Fail ("Binary table is not empty: " + (($binaries | ForEach-Object Name) -join ", ") +
        " (a WiX extension or embedded custom action slipped in)")
}

# Custom actions are allowed by name and base type (Type & 0x3F): the
# ARPINSTALLLOCATION setter (51), error-only actions (19), and the USB
# feature's four steps, checked in detail below (34 = EXE in a directory,
# 18 = EXE from an installed file). Anything else fails.
$customActions = @(Get-Rows "CustomAction" @("Action", "Type", "Source", "Target"))
foreach ($action in $customActions) {
    $base = ([int]$action.Type) -band 0x3F
    $allowed = ($base -eq 19) -or
        ($base -eq 51 -and $action.Action -eq "SetARPINSTALLLOCATION" -and $action.Source -eq "ARPINSTALLLOCATION") -or
        ($base -eq 34 -and $action.Action -eq "ArcenUsbServiceFailureActions") -or
        ($base -eq 34 -and $action.Action -eq "ArcenUsbServiceStart") -or
        ($base -eq 18 -and $action.Action -eq "ArcenUsbUninstallCleanup") -or
        ($base -eq 18 -and $action.Action -eq "ArcenUsbRepairRoot")
    if (-not $allowed) {
        Fail "custom action $($action.Action) (type $($action.Type), base $base) is not allowed"
    }
}

$legal = @("LICENSE", "LICENSE-EXCEPTION.md", "NOTICE", "TRADEMARKS.md", "THIRD_PARTY_NOTICES.md")
$expectedFiles = @("arcen-deck.exe", "arcen-usb-service.exe", "arcen-usb-prepare.exe") + $legal
# File.FileName is "SHORT~1|long name" when a short name was generated.
$files = @(Get-Rows "File" @("File", "FileName")) | ForEach-Object {
    $name = $_.FileName
    if ($name.Contains("|")) { $name = $name.Split("|")[1] }
    $name
}
$missing = $expectedFiles | Where-Object { $files -notcontains $_ }
$extra = $files | Where-Object { $expectedFiles -notcontains $_ }
if ($missing) { Fail ("missing files: " + ($missing -join ", ")) }
if ($extra) { Fail ("unexpected files: " + ($extra -join ", ")) }

# --- Deck ---------------------------------------------------------------------
$registry = @(Get-Rows "Registry" @("Root", "Key", "Name", "Value", "Component_"))
$werKey = "SOFTWARE\Microsoft\Windows\Windows Error Reporting\LocalDumps\arcen-deck.exe"
$eventSource = "SYSTEM\CurrentControlSet\Services\EventLog\Application\ArcenUsbComponent"
$retiredRegistration = "SOFTWARE\Classes\Installer\UpgradeCodes\45B4B256A36121D4D8CC358B867EB6F4"
$others = $registry | Where-Object { @($werKey, $eventSource, $retiredRegistration) -notcontains $_.Key }
if ($others) { Fail ("unexpected registry rows: " + (($others | ForEach-Object Key) -join ", ")) }
$shortcuts = @(Get-Rows "Shortcut" @("Shortcut", "Directory_", "Name", "Target"))
if (-not ($shortcuts | Where-Object { $_.Directory_ -eq "ProgramMenuFolder" -and $_.Name -like "*Arcen Deck" })) {
    Fail "no 'Arcen Deck' Start-menu shortcut"
}
$wer = @{}
foreach ($row in $registry | Where-Object { $_.Root -eq "2" -and $_.Key -eq $werKey }) {
    $wer[$row.Name] = $row.Value
}
if ($wer["DumpType"] -ne "#1") { Fail "WER DumpType is '$($wer['DumpType'])', expected #1 (minidump)" }
# "#%" marks REG_EXPAND_SZ in the Registry table.
if ($wer["DumpFolder"] -ne "#%%LOCALAPPDATA%\Arcen\Deck\CrashDumps") {
    Fail "WER DumpFolder is '$($wer['DumpFolder'])', expected an expandable %LOCALAPPDATA%\Arcen\Deck\CrashDumps"
}

# --- Supported Windows: 10 version 22H2 (build 19045) and 11, x64 ----------------
$launch = @(@(Get-Rows "LaunchCondition" @("Condition", "Description")) | Where-Object { $_.Condition -like "*ARCENWINDOWSBUILD*" })
if ($launch.Count -ne 1 -or $launch[0].Condition -ne "Installed OR (VersionNT64 AND ARCENWINDOWSBUILD >= 19045)") {
    Fail "the launch condition is not 'Windows 10 22H2 (build 19045) or later, x64'"
}

# --- USB support (feature UsbComponent) ---------------------------------------
$featureOf = @{}
foreach ($row in Get-Rows "FeatureComponents" @("Feature_", "Component_")) { $featureOf[$row.Component_] = $row.Feature_ }
foreach ($component in @("UsbServiceExe", "UsbPrepareExe", "UsbEventSource", "UsbRetiredComponentGuard")) {
    if ($featureOf[$component] -ne "UsbComponent") {
        Fail "component $component is in feature '$($featureOf[$component])', expected UsbComponent"
    }
}
foreach ($component in @("DeckExe", "DeckCrashDumps")) {
    if ($featureOf[$component] -ne "Deck") { Fail "component $component is not in feature Deck" }
}
$feature = @(Get-Rows "Feature" @("Feature", "Level")) | Where-Object { $_.Feature -eq "UsbComponent" }
if (-not $feature -or $feature.Level -ne "1") { Fail "feature UsbComponent is missing or not on by default" }
# Off only for an older Deck without USB support: a Level above
# INSTALLLEVEL (100), never 0, which would make ADDLOCAL refuse it.
$levels = @(@(Get-Rows "Condition" @("Feature_", "Level", "Condition")) | Where-Object { $_.Feature_ -eq "UsbComponent" })
$off = @($levels | Where-Object { $_.Level -eq "200" })
if ($off.Count -ne 1 -or
    $off[0].Condition -ne "WIX_UPGRADE_DETECTED AND NOT ARCENUSBSERVICE AND NOT ARCENUSBCOMPONENTFOUND AND ARCENWINDOWSBUILD >= 22000") {
    Fail "feature UsbComponent's level condition is not 'off only for an older Deck without USB support'"
}
# Disabled on Windows 10 until USB support is qualified there: no install,
# upgrade or ADDLOCAL puts the LocalSystem service on it.
$disabled = @($levels | Where-Object { $_.Level -eq "0" })
if ($levels.Count -ne 2 -or $disabled.Count -ne 1 -or $disabled[0].Condition -ne "ARCENWINDOWSBUILD < 22000") {
    Fail "feature UsbComponent is not disabled on Windows 10 (Level 0 when ARCENWINDOWSBUILD < 22000)"
}
foreach ($row in @(Get-Rows "Condition" @("Feature_", "Level", "Condition")) | Where-Object { $_.Feature_ -ne "UsbComponent" }) {
    if ($row.Condition -like "*ARCENWINDOWSBUILD*") { Fail "feature $($row.Feature_) has a Windows-build level condition" }
}
$search = @(Get-Rows "RegLocator" @("Signature_", "Root", "Key", "Name")) | Where-Object { $_.Signature_ -eq "ArcenUsbServiceSearch" }
if (-not $search -or $search.Key -ne "SYSTEM\CurrentControlSet\Services\ArcenUsbComponent" -or $search.Name -ne "ImagePath") {
    Fail "no search for an installed ArcenUsbComponent service"
}
if (@(Get-Rows "Upgrade" @("Attributes")) | Where-Object { ([int]$_.Attributes) -band 0x1 }) {
    Fail "an Upgrade row migrates feature states; the USB feature's state is decided by its level condition"
}
$guard = $customActions | Where-Object { $_.Action -eq "ArcenUsbKeepGuard" }
$sequenceRows = @(Get-Rows "InstallExecuteSequence" @("Action", "Condition", "Sequence"))
$guardAt = $sequenceRows | Where-Object { $_.Action -eq "ArcenUsbKeepGuard" }
$removeExisting = $sequenceRows | Where-Object { $_.Action -eq "RemoveExistingProducts" }
$costFinalize = $sequenceRows | Where-Object { $_.Action -eq "CostFinalize" }
if (-not $guard -or (([int]$guard.Type) -band 0x3F) -ne 19) {
    Fail "no error action keeping USB support from being dropped"
} elseif (-not $guardAt -or -not ([int]$guardAt.Sequence -gt [int]$costFinalize.Sequence -and
        [int]$guardAt.Sequence -lt [int]$removeExisting.Sequence)) {
    Fail "the USB keep guard is not between CostFinalize and RemoveExistingProducts"
} elseif ($guardAt.Condition -ne "NOT Installed AND (ARCENUSBSERVICE OR ARCENUSBCOMPONENTFOUND) AND NOT (&UsbComponent=3)") {
    Fail "the USB keep guard's condition is '$($guardAt.Condition)'"
}
$packed = @(@(Get-Rows "Registry" @("Root", "Key", "Name", "Component_")) | Where-Object { $_.Key -eq $retiredRegistration })
$productCode = (Get-Property "ProductCode").Trim("{}").Replace("-", "").ToUpperInvariant()
$expectedName = (-join ($productCode.Substring(0, 8).ToCharArray()[7..0])) +
    (-join ($productCode.Substring(8, 4).ToCharArray()[3..0])) +
    (-join ($productCode.Substring(12, 4).ToCharArray()[3..0]))
for ($at = 16; $at -lt 32; $at += 2) { $expectedName += "$($productCode[$at + 1])$($productCode[$at])" }
if ($packed.Count -ne 1 -or $packed[0].Root -ne "2" -or $packed[0].Name -ne $expectedName -or
    $packed[0].Component_ -ne "UsbRetiredComponentGuard") {
    Fail "the Deck is not registered (as $expectedName) under the retired USB component's UpgradeCode"
}
$services = @(Get-Rows "ServiceInstall" @("Name", "ServiceType", "StartType", "StartName", "Component_"))
$service = $services | Where-Object { $_.Name -eq "ArcenUsbComponent" }
if (-not $service -or $services.Count -ne 1) {
    Fail "expected exactly the ArcenUsbComponent service"
} else {
    if ($service.ServiceType -ne "16") { Fail "service type $($service.ServiceType), expected 16 (own process)" }
    if ($service.StartType -ne "2") { Fail "start type $($service.StartType), expected 2 (automatic)" }
    if ($service.StartName -ne "LocalSystem") { Fail "service account '$($service.StartName)', expected LocalSystem" }
}
$control = @(Get-Rows "ServiceControl" @("Name", "Event", "Wait"))
$event = ($control | Where-Object { $_.Name -eq "ArcenUsbComponent" }).Event
# 0x2 stop on install, 0x20 stop on uninstall, 0x80 delete on
# uninstall. Never 0x1 (start on install): a start that does not reach
# "running" in 30 s is error 1920, which aborts the install.
if ([int]$event -ne (0x2 -bor 0x20 -bor 0x80)) {
    Fail "ServiceControl events $event, expected stop always, remove on uninstall, no Windows Installer start"
}
if (@(Get-Rows "MsiServiceConfigFailureActions" @("MsiServiceConfigFailureActions")).Count) {
    Fail "MsiServiceConfigFailureActions rows fail with error 1939; set failure actions with sc.exe"
}
$failureStep = $customActions | Where-Object { $_.Action -eq "ArcenUsbServiceFailureActions" }
if (-not $failureStep) {
    Fail "no service failure-actions step"
} else {
    $type = [int]$failureStep.Type
    if (($type -band 0x3F) -ne 34 -or -not ($type -band 0x400) -or -not ($type -band 0x800) -or ($type -band 0x40)) {
        Fail "failure-actions step has type $type, expected a deferred, SYSTEM, checked EXE"
    }
    if ($failureStep.Source -ne "System64Folder" -or
        $failureStep.Target -ne '"[System64Folder]sc.exe" failure ArcenUsbComponent reset= 86400 actions= restart/5000/restart/30000//0') {
        Fail "failure-actions step runs '$($failureStep.Source)' '$($failureStep.Target)'"
    }
}
$cleanup = $customActions | Where-Object { $_.Action -eq "ArcenUsbUninstallCleanup" }
if (-not $cleanup) {
    Fail "no uninstall cleanup custom action"
} else {
    $type = [int]$cleanup.Type
    # 0x400 deferred, 0x800 no impersonation; 0x40 (ignore exit code) must be clear.
    if (($type -band 0x3F) -ne 18) { Fail "cleanup is not an installed-EXE action (type $type)" }
    if (-not ($type -band 0x400)) { Fail "cleanup is not deferred (type $type)" }
    if (-not ($type -band 0x800)) { Fail "cleanup impersonates the user (type $type)" }
    if ($type -band 0x40) { Fail "cleanup ignores its exit code (type $type)" }
    if ($cleanup.Source -ne "ArcenUsbServiceExe" -or $cleanup.Target -ne "uninstall") {
        Fail "cleanup runs '$($cleanup.Source) $($cleanup.Target)'"
    }
}
# The repair and the start: deferred, as SYSTEM, exit code ignored (0x40),
# so neither can fail the install.
foreach ($expected in @(
        @{ Action = "ArcenUsbRepairRoot"; Base = 18; Source = "ArcenUsbServiceExe"; Target = "repair-root" },
        @{ Action = "ArcenUsbServiceStart"; Base = 34; Source = "System64Folder"; Target = '"[System64Folder]sc.exe" start ArcenUsbComponent' })) {
    $step = $customActions | Where-Object { $_.Action -eq $expected.Action }
    if (-not $step) {
        Fail "no $($expected.Action) step"
        continue
    }
    $type = [int]$step.Type
    if (($type -band 0x3F) -ne $expected.Base -or -not ($type -band 0x400) -or -not ($type -band 0x800) -or -not ($type -band 0x40)) {
        Fail "$($expected.Action) has type $type, expected a deferred, SYSTEM EXE whose exit code is ignored"
    }
    if ($step.Source -ne $expected.Source -or $step.Target -ne $expected.Target) {
        Fail "$($expected.Action) runs '$($step.Source)' '$($step.Target)'"
    }
}
$sequence = @(Get-Rows "InstallExecuteSequence" @("Action", "Condition", "Sequence"))
$installed = '($UsbServiceExe=3) OR (?UsbServiceExe=3 AND NOT ($UsbServiceExe=2))'
$repairAt = $sequence | Where-Object { $_.Action -eq "ArcenUsbRepairRoot" }
$startAt = $sequence | Where-Object { $_.Action -eq "ArcenUsbServiceStart" }
$installFiles = $sequence | Where-Object { $_.Action -eq "InstallFiles" }
$startServicesAt = $sequence | Where-Object { $_.Action -eq "StartServices" }
if (-not $repairAt -or -not ([int]$repairAt.Sequence -gt [int]$installFiles.Sequence -and
        [int]$repairAt.Sequence -lt [int]$startServicesAt.Sequence)) {
    Fail "the folder repair is not between InstallFiles and StartServices"
} elseif ($repairAt.Condition -ne $installed) {
    Fail "the folder repair's condition is '$($repairAt.Condition)'"
}
if (-not $startAt -or -not ([int]$startAt.Sequence -gt [int]$repairAt.Sequence)) {
    Fail "the service start does not follow the folder repair"
} elseif ($startAt.Condition -ne $installed) {
    Fail "the service start's condition is '$($startAt.Condition)'"
}
$failureAt = $sequence | Where-Object { $_.Action -eq "ArcenUsbServiceFailureActions" }
$installServices = $sequence | Where-Object { $_.Action -eq "InstallServices" }
$startServices = $sequence | Where-Object { $_.Action -eq "StartServices" }
if (-not $failureAt -or -not ([int]$failureAt.Sequence -gt [int]$installServices.Sequence -and
        [int]$failureAt.Sequence -lt [int]$startServices.Sequence)) {
    Fail "failure-actions step is not between InstallServices and StartServices"
} elseif ($failureAt.Condition -ne '$UsbServiceExe=3') {
    Fail "failure-actions step condition '$($failureAt.Condition)'"
}
$step = $sequence | Where-Object { $_.Action -eq "ArcenUsbUninstallCleanup" }
$stop = $sequence | Where-Object { $_.Action -eq "StopServices" }
$delete = $sequence | Where-Object { $_.Action -eq "DeleteServices" }
$remove = $sequence | Where-Object { $_.Action -eq "RemoveFiles" }
if (-not $step) {
    Fail "cleanup is not sequenced"
} else {
    $at = [int]$step.Sequence
    if (-not ($at -gt [int]$stop.Sequence -and $at -lt [int]$delete.Sequence -and $at -lt [int]$remove.Sequence)) {
        Fail "cleanup runs at $at, not between StopServices and DeleteServices/RemoveFiles"
    }
    if ($step.Condition -ne '($UsbServiceExe=2) AND NOT UPGRADINGPRODUCTCODE') {
        Fail "cleanup condition '$($step.Condition)' is not: service executable removed, not by an upgrade"
    }
}
$source = @{}
foreach ($row in $registry | Where-Object { $_.Key -eq $eventSource -and $_.Root -eq "2" }) { $source[$row.Name] = $row.Value }
if ($source["EventMessageFile"] -ne "#%%SystemRoot%\System32\EventCreate.exe") {
    Fail "event-log source message file is '$($source['EventMessageFile'])', expected the in-box EventCreate.exe"
}
# Nothing in %ProgramData%: a folder Windows Installer creates there
# inherits a grant that lets every user add to it, which the service
# refuses (0.22.0 and 0.22.1 failed their install with error 1920 that
# way). The service creates its folders itself, protected.
$programData = @(Get-Rows "Directory" @("Directory", "Directory_Parent", "DefaultDir")) |
    Where-Object { $_.Directory -eq "CommonAppDataFolder" -or $_.Directory_Parent -eq "CommonAppDataFolder" }
if ($programData) { Fail ("the package lists folders in %ProgramData%: " + (($programData | ForEach-Object Directory) -join ", ")) }
foreach ($table in @("CreateFolder", "RemoveFile")) {
    if (@(Get-Rows $table @("Component_")).Count) { Fail "the package has $table rows" }
}
$installDirectory = @(Get-Rows "Directory" @("Directory", "Directory_Parent", "DefaultDir")) |
    Where-Object { $_.Directory -ceq "UsbInstallFolder" }
if (-not $installDirectory) { Fail "the install folder must have the private Id UsbInstallFolder" }

[System.Runtime.InteropServices.Marshal]::ReleaseComObject($database) | Out-Null
if ($failures.Count) {
    foreach ($failure in $failures) { Write-Host "FAIL $([IO.Path]::GetFileName($path)): $failure" }
    exit 1
}
Write-Host "verified $([IO.Path]::GetFileName($path)): $Kind package contract holds (build $BuildId)"
exit 0
