# Package the Rust release into dist/oml-<version>-win-x64.zip.
#
# Package layout is flat (no top folder):
#   omlw.exe, oml.exe, LICENSE, THIRD_PARTY_NOTICES.md
#
# Usage (from anywhere):
#   powershell -ExecutionPolicy Bypass -File scripts\package_release.ps1
#   powershell -ExecutionPolicy Bypass -File scripts\package_release.ps1 -SkipBuild
#
# This file is intentionally pure ASCII: the repository rule requires a UTF-8 BOM
# for .ps1 files that contain non-ASCII characters, so non-ASCII text is avoided.

[CmdletBinding()]
param(
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$repoRoot = Split-Path -Parent $PSScriptRoot
$cargoToml = Join-Path $repoRoot 'Cargo.toml'
$distDir = Join-Path $repoRoot 'dist'
$releaseDir = Join-Path $repoRoot 'target\release'

function Fail([string]$Message) {
    Write-Host "ERROR: $Message" -ForegroundColor Red
    exit 1
}

# Read the package version from the [package] section of Cargo.toml.
if (-not (Test-Path -LiteralPath $cargoToml)) {
    Fail "Cargo.toml not found: $cargoToml"
}
$version = $null
$inPackage = $false
foreach ($line in Get-Content -LiteralPath $cargoToml -Encoding UTF8) {
    $trimmed = $line.Trim()
    if ($trimmed -match '^\[\s*(.+?)\s*\]$') {
        $inPackage = ($Matches[1] -eq 'package')
        continue
    }
    if ($inPackage -and $trimmed -match '^version\s*=\s*"([^"]+)"') {
        $version = $Matches[1]
        break
    }
}
if ([string]::IsNullOrWhiteSpace($version)) {
    Fail "Could not read package version from $cargoToml"
}
Write-Host "Version: $version"

# Release build (skippable).
if (-not $SkipBuild) {
    $cargo = Get-Command cargo -ErrorAction SilentlyContinue
    if ($null -eq $cargo) {
        $fallback = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
        if (-not (Test-Path -LiteralPath $fallback)) {
            Fail 'cargo not found on PATH or in %USERPROFILE%\.cargo\bin'
        }
        $cargoExe = $fallback
    } else {
        $cargoExe = $cargo.Source
    }
    Write-Host "Building: $cargoExe build --release"
    Push-Location -LiteralPath $repoRoot
    try {
        & $cargoExe build --release
        if ($LASTEXITCODE -ne 0) {
            Fail "cargo build --release failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
} else {
    Write-Host 'Skipping build (-SkipBuild)'
}

# Collect package members; a missing file is a hard error.
$members = @(
    @{ Name = 'omlw.exe'; Source = Join-Path $releaseDir 'omlw.exe' },
    @{ Name = 'oml.exe'; Source = Join-Path $releaseDir 'oml.exe' },
    @{ Name = 'LICENSE'; Source = Join-Path $repoRoot 'LICENSE' },
    @{ Name = 'THIRD_PARTY_NOTICES.md'; Source = Join-Path $repoRoot 'THIRD_PARTY_NOTICES.md' }
)
foreach ($member in $members) {
    if (-not (Test-Path -LiteralPath $member.Source -PathType Leaf)) {
        Fail "required file missing: $($member.Source) (did the release build succeed?)"
    }
}

# Stage the files in a temp folder, then zip the folder contents (flat layout).
if (-not (Test-Path -LiteralPath $distDir)) {
    New-Item -ItemType Directory -Path $distDir | Out-Null
}
$zipName = "oml-$version-win-x64.zip"
$zipPath = Join-Path $distDir $zipName
# Compress-Archive appends .zip when the destination does not end with it, so the
# temporary archive name ends with .zip. The archive is only moved over $zipPath
# after it has been verified, so an existing good zip survives any failure.
$tempZipPath = Join-Path $distDir "oml-$version-win-x64.partial.zip"
$stagingDir = Join-Path ([System.IO.Path]::GetTempPath()) ("oml-package-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stagingDir | Out-Null
$failure = $null
$entryNames = @()
try {
    foreach ($member in $members) {
        Copy-Item -LiteralPath $member.Source -Destination (Join-Path $stagingDir $member.Name)
    }
    if (Test-Path -LiteralPath $tempZipPath) {
        Remove-Item -LiteralPath $tempZipPath -Force
    }
    Compress-Archive -Path (Join-Path $stagingDir '*') -DestinationPath $tempZipPath -CompressionLevel Optimal

    if (-not (Test-Path -LiteralPath $tempZipPath -PathType Leaf)) {
        $failure = "archive was not created: $tempZipPath"
    } else {
        $archive = [System.IO.Compression.ZipFile]::OpenRead($tempZipPath)
        try {
            $entryNames = @($archive.Entries | ForEach-Object { $_.FullName } | Sort-Object)
        } finally {
            $archive.Dispose()
        }
        if ($entryNames.Count -ne $members.Count) {
            $failure = "archive has $($entryNames.Count) entries, expected $($members.Count)"
        } else {
            foreach ($member in $members) {
                if ($entryNames -notcontains $member.Name) {
                    $failure = "archive is missing $($member.Name)"
                    break
                }
            }
        }
    }
    if ($null -eq $failure) {
        Move-Item -LiteralPath $tempZipPath -Destination $zipPath -Force
        $tempZipPath = $null
    }
} finally {
    Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
    if ($null -ne $tempZipPath -and (Test-Path -LiteralPath $tempZipPath)) {
        Remove-Item -LiteralPath $tempZipPath -Force -ErrorAction SilentlyContinue
    }
}
if ($null -ne $failure) {
    Fail $failure
}

if (-not (Test-Path -LiteralPath $zipPath -PathType Leaf)) {
    Fail "archive was not created: $zipPath"
}

Write-Host ''
Write-Host "Package: $zipPath"
Write-Host 'Contents:'
$fileHashes = @()
foreach ($member in $members) {
    $hash = (Get-FileHash -LiteralPath $member.Source -Algorithm SHA256).Hash
    $fileHashes += [pscustomobject]@{ Name = $member.Name; Sha256 = $hash }
}
$fileHashes | Format-Table -AutoSize | Out-String | Write-Host
$zipHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash
Write-Host "SHA256 $zipName = $zipHash"
Write-Host 'Done.'
exit 0
