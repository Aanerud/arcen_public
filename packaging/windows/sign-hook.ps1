# SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
# Copyright (C) 2026 TUTTIFRUTTI AS

<#
.SYNOPSIS
Signs inner Windows binaries through an optional external command.

.DESCRIPTION
build.cmd and windows-deck\build.ps1 call this after a binary is built and
before it is embedded or packaged. With ARCEN_WINDOWS_SIGN_CMD unset it does
nothing, so a build from source stays unsigned. With it set, the command runs
once per file with the file's full path appended as its last argument, and the
file must then carry a valid, timestamped Authenticode signature, or the build
fails. docs\operations\windows-signing.md describes the command.
#>
param([Parameter(ValueFromRemainingArguments = $true)][string[]]$Path)

$ErrorActionPreference = "Stop"
if (-not $env:ARCEN_WINDOWS_SIGN_CMD) {
    Write-Host "==> Inner signing: SKIPPED - ARCEN_WINDOWS_SIGN_CMD is not set; binaries stay unsigned."
    exit 0
}
foreach ($item in $Path) {
    $file = (Resolve-Path -LiteralPath $item).Path
    Write-Host "==> Inner signing: $file"
    & cmd.exe /d /s /c "$env:ARCEN_WINDOWS_SIGN_CMD `"$file`""
    if ($LASTEXITCODE -ne 0) { throw "ARCEN_WINDOWS_SIGN_CMD failed with exit code $LASTEXITCODE for $file" }
    $s = Get-AuthenticodeSignature -LiteralPath $file
    if ($s.Status -ne "Valid" -or -not $s.TimeStamperCertificate) { throw "$file is not validly signed and timestamped: $($s.Status)" }
}
