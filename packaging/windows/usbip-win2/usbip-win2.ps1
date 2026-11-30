# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

<#
.SYNOPSIS
Installs, removes or reports the usbip-win2 driver the Windows Pier forwards
USB HID devices through (ADR 0030 decision 5).

.DESCRIPTION
`install-arcen-pier.exe` embeds the pinned, unmodified upstream usbip-win2
installer (`packaging/windows/usbip-win2/pin.toml`) and runs this script with
it. usbip-win2 is BSD-2-Clause; its drivers are attestation-signed by
Microsoft through the Open Source Codesigning initiative. Arcen builds and
signs no driver.

Install verifies the installer's SHA-256 and Authenticode signature, runs it
silently with the main files and the client (the UDE controller, the upper
filter and usbip.exe), and checks that usbip.exe of the pinned version and
the `usbip2_ude` service are present afterwards. A usbip-win2 of the pinned
version or newer that is already installed is left as it is. The upstream
installer adds its Microsoft Visual C++ Redistributable only when no
x64 VC++ 14 runtime is installed.

Installing usbip-win2 loads its upper filter on every USB 3 root hub, and
Windows restarts those hubs once: USB 3 devices attached to the host
disconnect for a moment. The installer asks for no reboot; the Pier does not
need one.

usbip-win2's controller grants every local user read and write access, so
any account could attach a USB/IP device, or a persistent one that returns
at the sign-in screen (upstream's `drivers/ude/vhci_ioctl.cpp` security
note). Install therefore gives the controller's device node an
administrator-only security descriptor, `D:P(A;;GA;;;SY)(A;;GA;;;BA)`, and
restarts it so the descriptor takes effect; it does so on every run, also
for an install it keeps, so an upstream upgrade (which recreates the device
node) is hardened again. The Pier's LocalSystem service makes every attach.

Uninstall removes usbip-win2 only when this script installed that version
(the ownership marker `usbip-win2.installed-by-arcen.json`): it detaches
every device, stops every reconnect attempt, runs the upstream uninstaller
silently and checks that its program folder, entry and drivers are gone. A
newer usbip-win2 an administrator installed since is left in place. The
Visual C++ runtime the upstream installer may have added stays, and the
`usbip2_*` service keys stay until Windows restarts.

Status prints what is installed, whether Arcen installed it, and the
controller's security descriptor.

.PARAMETER Install
Installs from -Setup after verifying it against -Sha256.

.PARAMETER Uninstall
Removes usbip-win2 when the marker in -StateDirectory says Arcen installed it.

.PARAMETER Status
Prints the installed version and the marker.

.PARAMETER Setup
The upstream installer (`USBip-<version>-x64.exe`).

.PARAMETER Sha256
Its pinned SHA-256, hexadecimal.

.PARAMETER Version
Its pinned version (`0.9.8.1`).

.PARAMETER StateDirectory
Where the marker and the setup log are kept (`%ProgramData%\Arcen`).
#>
[CmdletBinding()]
param(
    [switch]$Install,
    [switch]$Uninstall,
    [switch]$Status,
    [string]$Setup,
    [string]$Sha256,
    [string]$Version,
    [Parameter(Mandatory = $true)][string]$StateDirectory
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Upstream's Inno Setup AppId (userspace/innosetup/setup.iss at v.0.9.8.1).
$UninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{199505b0-b93d-4521-a8c7-897818e0205a}_is1'
$ProgramFolder = Join-Path $env:ProgramFiles 'USBip'
$Client = Join-Path $ProgramFolder 'usbip.exe'
$Services = @('usbip2_ude', 'usbip2_filter')
$Marker = Join-Path $StateDirectory 'usbip-win2.installed-by-arcen.json'
$SetupLog = Join-Path $StateDirectory 'usbip-win2-setup.log'
# The signer of upstream's release installers (the Open Source Codesigning
# operator), checked beside the pinned hash.
$SignerPattern = 'Scheibling Consulting AB'
# Only SYSTEM and the Administrators group may open the controller.
$ControllerSddl = 'D:P(A;;GA;;;SY)(A;;GA;;;BA)'

# The controller's device node, and its security descriptor, through the
# configuration manager and SetupAPI (no PnP module needed).
$DeviceSecuritySource = @'
using System;
using System.Runtime.InteropServices;
using System.Text;

public static class ArcenUsbipDeviceSecurity {
    const uint CM_GETIDLIST_FILTER_SERVICE = 0x2;
    const uint CM_GETIDLIST_FILTER_PRESENT = 0x100;
    const uint SPDRP_SECURITY_SDS = 0x18;
    const uint DIOD_INHERIT_CLASSDRVS = 0x2;
    static readonly IntPtr INVALID = new IntPtr(-1);

    [StructLayout(LayoutKind.Sequential)]
    struct SP_DEVINFO_DATA { public uint cbSize; public Guid ClassGuid; public uint DevInst; public IntPtr Reserved; }

    [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
    static extern uint CM_Get_Device_ID_List_SizeW(out uint length, string filter, uint flags);
    [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
    static extern uint CM_Get_Device_ID_ListW(string filter, char[] buffer, uint length, uint flags);
    [DllImport("setupapi.dll", SetLastError = true)]
    static extern IntPtr SetupDiCreateDeviceInfoList(IntPtr classGuid, IntPtr parent);
    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiOpenDeviceInfoW(IntPtr set, string instanceId, IntPtr parent, uint flags, ref SP_DEVINFO_DATA data);
    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiSetDeviceRegistryPropertyW(IntPtr set, ref SP_DEVINFO_DATA data, uint property, byte[] buffer, uint size);
    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiGetDeviceRegistryPropertyW(IntPtr set, ref SP_DEVINFO_DATA data, uint property, out uint type, byte[] buffer, uint size, out uint required);
    [DllImport("setupapi.dll", SetLastError = true)]
    static extern bool SetupDiDestroyDeviceInfoList(IntPtr set);

    public static string[] Controllers(string service) {
        uint length;
        uint flags = CM_GETIDLIST_FILTER_SERVICE | CM_GETIDLIST_FILTER_PRESENT;
        if (CM_Get_Device_ID_List_SizeW(out length, service, flags) != 0) { return new string[0]; }
        char[] buffer = new char[Math.Max(length, 2)];
        if (CM_Get_Device_ID_ListW(service, buffer, (uint)buffer.Length, flags) != 0) { return new string[0]; }
        return new string(buffer).Split(new char[] { '\0' }, StringSplitOptions.RemoveEmptyEntries);
    }

    static T With<T>(string instanceId, Func<IntPtr, SP_DEVINFO_DATA, T> body) {
        IntPtr set = SetupDiCreateDeviceInfoList(IntPtr.Zero, IntPtr.Zero);
        if (set == INVALID) { throw new System.ComponentModel.Win32Exception(); }
        try {
            SP_DEVINFO_DATA data = new SP_DEVINFO_DATA();
            data.cbSize = (uint)Marshal.SizeOf(typeof(SP_DEVINFO_DATA));
            if (!SetupDiOpenDeviceInfoW(set, instanceId, IntPtr.Zero, DIOD_INHERIT_CLASSDRVS, ref data)) {
                throw new System.ComponentModel.Win32Exception();
            }
            return body(set, data);
        } finally {
            SetupDiDestroyDeviceInfoList(set);
        }
    }

    public static string Get(string instanceId) {
        return With(instanceId, (set, data) => {
            byte[] buffer = new byte[4096];
            uint type, required;
            if (!SetupDiGetDeviceRegistryPropertyW(set, ref data, SPDRP_SECURITY_SDS, out type, buffer, (uint)buffer.Length, out required)) {
                return "";
            }
            return Encoding.Unicode.GetString(buffer, 0, (int)required).TrimEnd('\0');
        });
    }

    [StructLayout(LayoutKind.Sequential)]
    struct DEVPROPKEY { public Guid fmtid; public uint pid; }
    [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
    static extern uint CM_Locate_DevNodeW(out uint node, string instanceId, uint flags);
    [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
    static extern uint CM_Get_DevNode_PropertyW(uint node, ref DEVPROPKEY key, out uint type, byte[] buffer, ref uint size, uint flags);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateFileW(string name, uint access, uint share, IntPtr security, uint disposition, uint flags, IntPtr template);
    [DllImport("kernel32.dll")]
    static extern bool CloseHandle(IntPtr handle);
    [DllImport("advapi32.dll")]
    static extern uint GetSecurityInfo(IntPtr handle, int type, uint info, IntPtr owner, IntPtr group, IntPtr dacl, IntPtr sacl, out IntPtr descriptor);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool ConvertSecurityDescriptorToStringSecurityDescriptorW(IntPtr descriptor, uint revision, uint info, out IntPtr text, IntPtr length);
    [DllImport("kernel32.dll")]
    static extern IntPtr LocalFree(IntPtr memory);

    // The DACL the controller's device object has now: what Windows checks
    // when usbip.exe opens it. The stored descriptor applies only once the
    // device restarts.
    public static string Live(string instanceId) {
        uint node;
        if (CM_Locate_DevNodeW(out node, instanceId, 0) != 0) { throw new Exception(instanceId + " is not present"); }
        DEVPROPKEY key = new DEVPROPKEY();
        key.fmtid = new Guid("a45c254e-df1c-4efd-8020-67d146a850e0");
        key.pid = 16; // DEVPKEY_Device_PDOName
        byte[] buffer = new byte[1024];
        uint size = (uint)buffer.Length, type;
        if (CM_Get_DevNode_PropertyW(node, ref key, out type, buffer, ref size, 0) != 0) { throw new Exception(instanceId + " has no device object name"); }
        string pdo = Encoding.Unicode.GetString(buffer, 0, (int)size).TrimEnd('\0');
        IntPtr handle = CreateFileW(@"\\?\GLOBALROOT" + pdo, 0x20000, 3, IntPtr.Zero, 3, 0, IntPtr.Zero);
        if (handle == INVALID) { throw new System.ComponentModel.Win32Exception(); }
        try {
            IntPtr descriptor;
            uint status = GetSecurityInfo(handle, 1, 4, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, out descriptor);
            if (status != 0) { throw new System.ComponentModel.Win32Exception((int)status); }
            try {
                IntPtr text;
                if (!ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor, 1, 4, out text, IntPtr.Zero)) {
                    throw new System.ComponentModel.Win32Exception();
                }
                try { return Marshal.PtrToStringUni(text); } finally { LocalFree(text); }
            } finally { LocalFree(descriptor); }
        } finally { CloseHandle(handle); }
    }

    public static void Set(string instanceId, string sddl) {
        With(instanceId, (set, data) => {
            byte[] value = Encoding.Unicode.GetBytes(sddl + "\0");
            if (!SetupDiSetDeviceRegistryPropertyW(set, ref data, SPDRP_SECURITY_SDS, value, (uint)value.Length)) {
                throw new System.ComponentModel.Win32Exception();
            }
            return true;
        });
    }
}
'@

function Get-Controllers {
    if (-not ('ArcenUsbipDeviceSecurity' -as [type])) {
        Add-Type -TypeDefinition $DeviceSecuritySource -Language CSharp
    }
    return @([ArcenUsbipDeviceSecurity]::Controllers('usbip2_ude'))
}

# Whether a DACL in SDDL grants access only to SYSTEM and Administrators
# (deny entries aside). The shared windows_usbip::dacl_admin_only is the
# Pier's copy of this rule.
function Test-AdminOnlyDacl([string]$sddl) {
    $start = $sddl.IndexOf('D:')
    if ($start -lt 0) { return $false }
    $dacl = $sddl.Substring($start + 2)
    $sacl = $dacl.IndexOf('S:(')
    if ($sacl -ge 0) { $dacl = $dacl.Substring(0, $sacl) }
    if ($dacl -match 'NO_ACCESS_CONTROL') { return $false }
    foreach ($ace in [regex]::Matches($dacl, '\(([^)]*)\)')) {
        $fields = $ace.Groups[1].Value.Split(';')
        if ($fields[0] -in @('D', 'OD', 'XD')) { continue }
        if ($fields.Count -lt 6 -or $fields[5] -notin @('SY', 'BA', 'S-1-5-18', 'S-1-5-32-544')) { return $false }
    }
    return $true
}

# Removes the persistent attaches usbip-win2 reattaches at driver load
# (`port --stash`, which Arcen never uses), and stops every reconnect.
function Clear-PersistentAttaches {
    foreach ($key in @('HKLM:\SYSTEM\CurrentControlSet\Services\usbip2_ude\State', 'HKLM:\SYSTEM\CurrentControlSet\Services\usbip2_ude\Parameters')) {
        Remove-ItemProperty -LiteralPath $key -Name 'PersistentDevices' -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $Client -PathType Leaf) {
        $null = Invoke-Quiet $Client @('attach', '-X') 60
        # The Pier service is stopped while its installer runs, so no
        # loopback import (Arcen's endpoints are loopback only) has a lease:
        # every one goes. Imports from other hosts are not Arcen's.
        $port = $null
        foreach ($line in @(Get-ClientOutput @('port'))) {
            if ($line -match '^Port (\d+):') { $port = $Matches[1] }
            elseif ($port -and $line -match 'usbip://127\.0\.0\.1:') {
                $null = Invoke-Quiet $Client @('detach', '-p', $port) 60
                $port = $null
            }
        }
    }
    $left = @(foreach ($key in @('HKLM:\SYSTEM\CurrentControlSet\Services\usbip2_ude\State', 'HKLM:\SYSTEM\CurrentControlSet\Services\usbip2_ude\Parameters')) {
        (Get-ItemProperty -LiteralPath $key -ErrorAction SilentlyContinue).PSObject.Properties | Where-Object Name -eq 'PersistentDevices'
    })
    if ($left.Count -ne 0) {
        throw 'usbip-win2 still stores persistent attaches after the purge'
    }
}

# Gives every usbip-win2 controller the administrator-only descriptor and
# restarts it until its live device object carries it. A restart Windows
# vetoes (an open handle) leaves it open: that fails here, and the Pier
# service refuses every attach and retries the restart until it takes. Only
# once every controller is confirmed administrators-only are stored attaches
# purged: before that, any account could store one again.
function Protect-Controllers {
    $controllers = @(Get-Controllers)
    if ($controllers.Count -eq 0) {
        throw "usbip-win2's controller is not present"
    }
    foreach ($id in $controllers) {
        $live = [ArcenUsbipDeviceSecurity]::Live($id)
        if (-not (Test-AdminOnlyDacl $live)) {
            [ArcenUsbipDeviceSecurity]::Set($id, $ControllerSddl)
            $null = & pnputil.exe /restart-device "$id" 2>&1
            $restart = $LASTEXITCODE
            $live = [ArcenUsbipDeviceSecurity]::Live($id)
            if (-not (Test-AdminOnlyDacl $live)) {
                # After a vetoed restart pnputil refuses the device until a
                # reboot; a polite disable and enable still applies it once
                # nothing holds the controller. The device is enabled again
                # whatever happened.
                try {
                    Disable-PnpDevice -InstanceId $id -Confirm:$false -ErrorAction Stop
                } catch {
                    $restart = "$restart; disable: $_"
                } finally {
                    Enable-PnpDevice -InstanceId $id -Confirm:$false -ErrorAction SilentlyContinue
                }
                $live = [ArcenUsbipDeviceSecurity]::Live($id)
            }
            if (-not (Test-AdminOnlyDacl $live)) {
                throw "the controller $id is still open to other accounts ($live; pnputil exit $restart): its restart did not take. Close what holds it, or restart Windows, then run the installer again; the Pier refuses USB devices until then"
            }
            Write-Output "usbip-win2 controller ${id}: administrators and SYSTEM only"
        }
        $stored = [ArcenUsbipDeviceSecurity]::Get($id)
        if ($stored -ne $ControllerSddl) {
            [ArcenUsbipDeviceSecurity]::Set($id, $ControllerSddl)
        }
    }
    Clear-PersistentAttaches
}

function Assert-ClientSignature {
    $signature = Get-AuthenticodeSignature -LiteralPath $Client
    if ($signature.Status -ne 'Valid') {
        throw "usbip.exe's signature is $($signature.Status)"
    }
    if ($signature.SignerCertificate.Subject -notmatch [regex]::Escape($SignerPattern)) {
        throw "usbip.exe is signed by $($signature.SignerCertificate.Subject)"
    }
}

function Read-Marker {
    if (-not (Test-Path -LiteralPath $Marker)) {
        return $null
    }
    try {
        return Get-Content -LiteralPath $Marker -Raw | ConvertFrom-Json
    } catch {
        return $null
    }
}

function Write-Marker([string]$installedVersion) {
    $record = [ordered]@{
        installed_by = 'arcen'
        version = $installedVersion
        sha256 = $Sha256.ToLowerInvariant()
        installed_at = (Get-Date).ToUniversalTime().ToString('o')
    }
    $record | ConvertTo-Json | Set-Content -LiteralPath $Marker -Encoding UTF8
}

function Assert-Context {
    if (-not [Environment]::Is64BitProcess) {
        throw 'run from 64-bit PowerShell'
    }
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'run elevated, as an administrator'
    }
}

function Get-ClientVersion {
    if (-not (Test-Path -LiteralPath $Client -PathType Leaf)) {
        return $null
    }
    $info = (Get-Item -LiteralPath $Client).VersionInfo
    if ($info.FileVersion) {
        return [string]$info.FileVersion
    }
    return [string]$info.ProductVersion
}

function ConvertTo-Version([string]$text) {
    if (-not $text) {
        return $null
    }
    $clean = ($text -replace '^[^0-9]*', '') -replace '[^0-9.].*$', ''
    try {
        return [Version]$clean
    } catch {
        return $null
    }
}

function Test-ServicesPresent {
    foreach ($name in $Services) {
        if (-not (Test-Path -LiteralPath "HKLM:\SYSTEM\CurrentControlSet\Services\$name")) {
            return $false
        }
        $deleted = (Get-ItemProperty -LiteralPath "HKLM:\SYSTEM\CurrentControlSet\Services\$name" -ErrorAction SilentlyContinue).PSObject.Properties['DeleteFlag']
        if ($deleted -and $deleted.Value -eq 1) {
            return $false
        }
    }
    return $true
}

function Test-VcRuntime {
    $key = 'HKLM:\SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64'
    $runtime = Get-ItemProperty -LiteralPath $key -ErrorAction SilentlyContinue
    return [bool]($runtime -and $runtime.PSObject.Properties['Installed'] -and $runtime.Installed -eq 1)
}

function Assert-Setup {
    if (-not $Setup -or -not (Test-Path -LiteralPath $Setup -PathType Leaf)) {
        throw "the usbip-win2 installer is missing: $Setup"
    }
    $actual = (Get-FileHash -LiteralPath $Setup -Algorithm SHA256).Hash
    if ($actual -ne $Sha256.ToUpperInvariant()) {
        throw "the usbip-win2 installer's SHA-256 is $actual, not the pinned $Sha256"
    }
    $signature = Get-AuthenticodeSignature -LiteralPath $Setup
    if ($signature.Status -ne 'Valid') {
        throw "the usbip-win2 installer's signature is $($signature.Status)"
    }
    if ($signature.SignerCertificate.Subject -notmatch [regex]::Escape($SignerPattern)) {
        throw "the usbip-win2 installer is signed by $($signature.SignerCertificate.Subject)"
    }
}

# usbip.exe's output lines. Its stderr is read as output in a scope where it
# cannot become a terminating error (Windows PowerShell 5.1 with Stop turns
# native stderr redirected by 2>&1 into one).
function Get-ClientOutput([string[]]$arguments) {
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        return @(& $Client @arguments 2>&1 | ForEach-Object { "$_" })
    } finally {
        $ErrorActionPreference = $previous
    }
}

function Invoke-Quiet([string]$file, [string[]]$arguments, [int]$seconds) {
    $process = Start-Process -FilePath $file -ArgumentList $arguments -PassThru -WindowStyle Hidden
    if (-not $process.WaitForExit($seconds * 1000)) {
        try { $process.Kill() } catch { }
        throw "$file did not finish within $seconds s"
    }
    return $process.ExitCode
}

function Install-UsbipWin2 {
    Assert-Context
    $pinned = ConvertTo-Version $Version
    if (-not $pinned) {
        throw "invalid pinned version $Version"
    }
    $installed = ConvertTo-Version (Get-ClientVersion)
    if ($installed -and $installed -ge $pinned -and (Test-ServicesPresent)) {
        Assert-ClientSignature
        $owner = if (Test-Path -LiteralPath $Marker) { 'installed by Arcen' } else { 'installed before Arcen; left as it is' }
        Write-Output "usbip-win2 $installed is installed ($owner)"
        Protect-Controllers
        return
    }
    $ownedBefore = Test-Path -LiteralPath $Marker
    $foreign = $installed -and -not $ownedBefore
    Assert-Setup
    $tasks = if (Test-VcRuntime) { '!vcredist,!desktopicon' } else { 'vcredist,!desktopicon' }
    $arguments = @(
        '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/NOCANCEL',
        '/COMPONENTS="main,client"', "/MERGETASKS=`"$tasks`"", "/LOG=`"$SetupLog`""
    )
    Write-Output "installing usbip-win2 $pinned (USB 3 hubs restart once; attached USB 3 devices reconnect)"
    $code = Invoke-Quiet $Setup $arguments 600
    # Recorded at once, so an uninstall cleans up after a failed install too.
    if (-not $foreign) {
        Write-Marker $Version
    }
    # Inno Setup: 0 success; it asks for a restart (AlwaysRestart) without
    # failing, and /NORESTART keeps Windows running.
    if ($code -ne 0) {
        throw "the usbip-win2 installer failed with exit code $code (log: $SetupLog)"
    }
    $after = ConvertTo-Version (Get-ClientVersion)
    if (-not $after -or $after -lt $pinned) {
        throw "usbip.exe $after is not the pinned $pinned after installing (log: $SetupLog)"
    }
    if (-not (Test-ServicesPresent)) {
        throw "usbip-win2's services are not registered after installing (log: $SetupLog)"
    }
    Assert-ClientSignature
    Protect-Controllers
    Write-Output "usbip-win2 $after installed"
}

function Uninstall-UsbipWin2 {
    Assert-Context
    $record = Read-Marker
    if (-not $record) {
        if (Get-ClientVersion) {
            Write-Output 'usbip-win2 was not installed by Arcen; left in place'
        } else {
            Write-Output 'usbip-win2 is not installed'
        }
        return
    }
    $installed = ConvertTo-Version (Get-ClientVersion)
    $ours = ConvertTo-Version ([string]$record.version)
    if ($installed -and $ours -and $installed -ne $ours) {
        # An administrator installed another release since; it is theirs.
        Remove-Item -LiteralPath $Marker -Force
        Write-Output "usbip-win2 $installed is not the $ours Arcen installed; left in place"
        return
    }
    if (Test-Path -LiteralPath $Client -PathType Leaf) {
        # Nothing Arcen attached may outlive it, and the driver must stop
        # redialling loopback endpoints before its program goes.
        $null = Invoke-Quiet $Client @('detach', '--all') 60
        $null = Invoke-Quiet $Client @('attach', '-X') 60
    }
    $entry = Get-ItemProperty -LiteralPath $UninstallKey -ErrorAction SilentlyContinue
    $uninstaller = if ($entry -and $entry.PSObject.Properties['UninstallString']) {
        ($entry.UninstallString -replace '^"([^"]+)".*$', '$1')
    } else {
        Join-Path $ProgramFolder 'unins000.exe'
    }
    if (Test-Path -LiteralPath $uninstaller -PathType Leaf) {
        $code = Invoke-Quiet $uninstaller @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART') 600
        if ($code -ne 0) {
            throw "the usbip-win2 uninstaller failed with exit code $code"
        }
    }
    # The uninstaller hands its work to a copy of itself and returns at
    # once; that copy removes the device, the drivers, the task, the program
    # folder and its registry entry. Wait for all of them.
    $gone = $false
    for ($i = 0; $i -lt 180; $i++) {
        $drivers = @(pnputil.exe /enum-drivers 2>$null | Select-String -Pattern 'usbip2_(ude|filter)\.inf')
        if (-not (Test-Path -LiteralPath $Client) -and -not (Test-Path -LiteralPath $UninstallKey) -and $drivers.Count -eq 0) {
            $gone = $true
            break
        }
        Start-Sleep -Seconds 1
    }
    if (-not $gone) {
        throw 'usbip-win2 is still installed 180 s after its uninstaller ran'
    }
    Remove-Item -LiteralPath $Marker -Force
    Write-Output 'usbip-win2 removed'
}

function Show-Status {
    $version = Get-ClientVersion
    $owner = if (Test-Path -LiteralPath $Marker) { 'installed by Arcen' } elseif ($version) { 'not installed by Arcen' } else { 'not installed' }
    Write-Output ("usbip-win2: {0} ({1}); services {2}" -f ($(if ($version) { $version } else { 'absent' })), $owner, $(if (Test-ServicesPresent) { 'registered' } else { 'absent' }))
    foreach ($id in Get-Controllers) {
        $live = try { [ArcenUsbipDeviceSecurity]::Live($id) } catch { "unreadable: $_" }
        Write-Output ("controller {0}: stored {1}; live {2} ({3})" -f $id, [ArcenUsbipDeviceSecurity]::Get($id), $live, $(if (Test-AdminOnlyDacl $live) { 'administrators only' } else { 'OPEN' }))
    }
}

$actions = @(@($Install, $Uninstall, $Status) | Where-Object { $_ })
if ($actions.Count -ne 1) {
    throw 'pass exactly one of -Install, -Uninstall or -Status'
}
if ($Install) {
    Install-UsbipWin2
} elseif ($Uninstall) {
    Uninstall-UsbipWin2
} else {
    Show-Status
}
