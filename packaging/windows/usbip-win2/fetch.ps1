# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

<#
.SYNOPSIS
Downloads the pinned usbip-win2 installer, verifies it, and prints its path.

.DESCRIPTION
Reads `pin.toml` beside this script. A copy already in -Cache is used when it
verifies; otherwise the release asset is downloaded from upstream into a
temporary name, verified, and only then moved into place. Verification is the
pinned size and SHA-256 and a valid Authenticode signature by upstream's
signer. `hosts\windows\build.cmd` runs this and embeds the printed file in
`install-arcen-pier.exe` (`ARCEN_INSTALLER_USBIP_WIN2`). Only the path goes to
standard output.

.PARAMETER Cache
Where the verified installer is kept (default: `payload` beside this script,
which git ignores).

.PARAMETER Offline
Never download: fail unless -Cache holds a verified copy.
#>
[CmdletBinding()]
param(
    [string]$Cache,
    [switch]$Offline
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
# Windows PowerShell leaves $PSScriptRoot empty in parameter defaults.
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
if (-not $Cache) {
    $Cache = Join-Path $here 'payload'
}

function Read-Pin {
    $pin = @{}
    foreach ($line in Get-Content -LiteralPath (Join-Path $here 'pin.toml')) {
        if ($line -match '^\s*([a-z0-9_]+)\s*=\s*"?([^"#]*?)"?\s*$') {
            $pin[$Matches[1]] = $Matches[2]
        }
    }
    foreach ($key in 'version', 'asset', 'url', 'sha256', 'size') {
        if (-not $pin.ContainsKey($key) -or -not $pin[$key]) {
            throw "pin.toml has no $key"
        }
    }
    return $pin
}

function Test-Payload($path, $pin) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        return 'missing'
    }
    if ((Get-Item -LiteralPath $path).Length -ne [int64]$pin.size) {
        return 'size differs from the pin'
    }
    if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne $pin.sha256.ToUpperInvariant()) {
        return 'SHA-256 differs from the pin'
    }
    $signature = Get-AuthenticodeSignature -LiteralPath $path
    if ($signature.Status -ne 'Valid') {
        return "signature is $($signature.Status)"
    }
    if ($signature.SignerCertificate.Subject -notmatch 'Scheibling Consulting AB') {
        return "signed by $($signature.SignerCertificate.Subject)"
    }
    return $null
}

$pin = Read-Pin
New-Item -ItemType Directory -Force -Path $Cache | Out-Null
$target = Join-Path $Cache $pin.asset
$problem = Test-Payload $target $pin
if ($problem -and -not $Offline) {
    [Console]::Error.WriteLine("usbip-win2: downloading $($pin.url)")
    $partial = "$target.partial"
    Remove-Item -LiteralPath $partial -Force -ErrorAction SilentlyContinue
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -UseBasicParsing -Uri $pin.url -OutFile $partial
    $problem = Test-Payload $partial $pin
    if ($problem) {
        Remove-Item -LiteralPath $partial -Force
        throw "the downloaded usbip-win2 installer is refused: $problem"
    }
    Move-Item -LiteralPath $partial -Destination $target -Force
    $problem = $null
}
if ($problem) {
    throw "no verified usbip-win2 installer in ${Cache}: $problem"
}
[Console]::Error.WriteLine("usbip-win2 $($pin.version): $target verified")
Write-Output $target
