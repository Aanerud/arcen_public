# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

<#
.SYNOPSIS
Checks the Authenticode signature of every Windows binary in a directory.

.DESCRIPTION
Run on Windows. Every .exe, .dll and .msi under -Directory must be Valid,
signed by -Signer and timestamped. The files inside each .msi are extracted
with an administrative image (nothing is installed), and the executables
embedded in a Pier installer are carved out of it by their PE headers; they
are checked too. A carved file signed by a name in -ThirdPartySigner (the
pinned usbip-win2 installer) is reported but accepted.

Exits 1 when any file fails. See docs\operations\windows-signing.md.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Directory,
    [string]$Signer = "TUTTIFRUTTI AS",
    [string[]]$ThirdPartySigner = @("Scheibling Consulting AB")
)

$ErrorActionPreference = "Stop"; $work = Join-Path ([IO.Path]::GetTempPath()) "arcen-verify-signatures"
Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue; New-Item -ItemType Directory -Force $work | Out-Null
$targets = New-Object System.Collections.Generic.List[object]
function Add-Target([string]$Name, [string]$File, [bool]$Embedded) {
    $targets.Add([pscustomobject]@{ Name = $Name; File = $File; Embedded = $Embedded })
}

# File length of the PE at $At: the end of the last section or of the signature.
function Get-PeLength([byte[]]$B, [int]$At) {
    $pe = $At + [BitConverter]::ToInt32($B, $At + 60)
    if ($pe -lt $At -or $pe + 24 -gt $B.Length -or [BitConverter]::ToUInt32($B, $pe) -ne 0x4550) { return 0 }
    $opt = $pe + 24
    $dir = $opt + $(if ([BitConverter]::ToUInt16($B, $opt) -eq 0x20b) { 144 } else { 128 })
    $end = [int64][BitConverter]::ToUInt32($B, $dir) + [BitConverter]::ToUInt32($B, $dir + 4)
    for ($i = 0; $i -lt [BitConverter]::ToUInt16($B, $pe + 6); $i++) {
        $s = $opt + [BitConverter]::ToUInt16($B, $pe + 20) + 40 * $i
        $end = [Math]::Max($end, [int64][BitConverter]::ToUInt32($B, $s + 20) + [BitConverter]::ToUInt32($B, $s + 16))
    }
    if ($At + $end -gt $B.Length) { return 0 }
    return [int]$end
}

foreach ($file in Get-ChildItem -LiteralPath $Directory -Recurse -File | Where-Object { ".exe", ".dll", ".msi" -contains $_.Extension }) {
    Add-Target $file.FullName $file.FullName $false
    if ($file.Extension -eq ".msi") {
        $image = Join-Path $work ("msi-" + $targets.Count)
        cmd.exe /d /c "start /wait msiexec.exe /a `"$($file.FullName)`" /qn TARGETDIR=`"$image`""
        if ($LASTEXITCODE -ne 0) { throw "msiexec /a $($file.Name) failed: $LASTEXITCODE" }
        foreach ($inner in Get-ChildItem -LiteralPath $image -Recurse -File | Where-Object { ".exe", ".dll" -contains $_.Extension }) {
            Add-Target "$($file.Name)!$($inner.Name)" $inner.FullName $true
        }
    } elseif ($file.Name -like "install-arcen-pier*") {
        $bytes = [IO.File]::ReadAllBytes($file.FullName)
        $at = [Array]::IndexOf($bytes, [byte]0x4D, 2)
        while ($at -ge 0) {
            $length = if ($bytes[$at + 1] -eq 0x5A -and $at + 64 -le $bytes.Length) { Get-PeLength $bytes $at } else { 0 }
            if ($length -gt 0) {
                $carved = Join-Path $work ("carved-{0:X}.exe" -f $at)
                [IO.File]::WriteAllBytes($carved, $bytes[$at..($at + $length - 1)])
                Add-Target ("$($file.Name)!0x{0:X}" -f $at) $carved $true
            }
            $at = [Array]::IndexOf($bytes, [byte]0x4D, [Math]::Min($at + [Math]::Max($length, 1), $bytes.Length - 1))
        }
    }
}

$failed = 0
foreach ($t in $targets) {
    $s = Get-AuthenticodeSignature -LiteralPath $t.File
    $subject = if ($s.SignerCertificate) { $s.SignerCertificate.Subject } else { "" }
    $ours = $subject -match "(^|, )CN=$([regex]::Escape($Signer))(,|$)"
    $good = $s.Status -eq "Valid" -and $s.TimeStamperCertificate -and ($ours -or ($t.Embedded -and ($ThirdPartySigner | Where-Object { $subject -like "*$_*" })))
    if (-not $good) { $failed++ }
    "{0}  {1}  {2}  {3}  timestamped={4}" -f $(if ($good) { "PASS" } else { "FAIL" }), $t.Name, $s.Status, $subject, [bool]$s.TimeStamperCertificate
}
Remove-Item -Recurse -Force $work
Write-Host "$($targets.Count) files checked, $failed failed"
exit [int]($failed -gt 0 -or $targets.Count -eq 0)
