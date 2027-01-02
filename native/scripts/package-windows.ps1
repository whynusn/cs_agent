<#
.SYNOPSIS
Packages prebuilt csagent Windows binaries and helper scripts into a versioned zip
and a double-click installer/updater exe.

.DESCRIPTION
Collects the same files as native/scripts/build-windows.sh from an already-built
cargo target directory. Does NOT invoke cargo or install Rust itself, so it can
run standalone in CI or on a build machine.

Outputs under native/dist:
  - csagent-native-<version>-win-x64/          staged distribution directory
  - csagent-native-<version>-win-x64.zip       portable zip
  - csagent-collector-setup-<version>-win-x64.exe  Inno Setup installer/updater
  - csagent-native-<version>-win-x64.sha256    SHA-256 checksums for above artifacts

.PARAMETER Version
Package version label. Defaults to GITHUB_REF_NAME (for tags like v1.2.3 -> 1.2.3)
or [workspace.package] version from native/Cargo.toml.

.PARAMETER Target
Rust target triple directory under target/. Defaults to x86_64-pc-windows-msvc.

.PARAMETER Profile
Cargo profile directory name. Defaults to release.

.PARAMETER SkipInstaller
Skip building the Inno Setup installer exe (zip is still produced).

.EXAMPLE
pwsh native/scripts/package-windows.ps1 -Version 1.0.0
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$Target = "x86_64-pc-windows-msvc",
    [string]$Profile = "release",
    [string]$ReleaseDir = "",
    [switch]$SkipInstaller
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$NativeRoot = Split-Path -Parent $PSScriptRoot
$CargoTomlPath = Join-Path $NativeRoot "Cargo.toml"

if ([string]::IsNullOrWhiteSpace($Version)) {
    $refName = "$env:GITHUB_REF_NAME"
    if ($refName -match '^v(.+)$') {
        $Version = $Matches[1]
    }
    else {
        $cargoToml = Get-Content -Raw -LiteralPath $CargoTomlPath
        $versionMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
        if ($versionMatch.Success) {
            $Version = $versionMatch.Groups[1].Value
        }
        else {
            $Version = "0.1.0"
        }
    }
}

if ($Version -notmatch '^[0-9A-Za-z._-]+$') {
    throw "Invalid package version '$Version'. Allowed characters: letters, digits, dot, underscore, hyphen."
}

if ([string]::IsNullOrWhiteSpace($ReleaseDir)) {
    $ReleaseDir = Join-Path $NativeRoot "target\$Target\$Profile"
}

$PackageName = "csagent-native-$Version-win-x64"
$InstallerName = "csagent-collector-setup-$Version-win-x64"
$DistRoot = Join-Path $NativeRoot "dist"
$StageDir = Join-Path $DistRoot $PackageName
$ZipPath = Join-Path $DistRoot "$PackageName.zip"
$InstallerPath = Join-Path $DistRoot "$InstallerName.exe"
$ChecksumPath = Join-Path $DistRoot "$PackageName.sha256"

$requiredFiles = @(
    (Join-Path $ReleaseDir "csagent-agent.exe"),
    (Join-Path $ReleaseDir "csagent-collector.exe"),
    (Join-Path $NativeRoot "csagent-collector\collector.ini.example"),
    (Join-Path $NativeRoot "README.md")
)
foreach ($file in $requiredFiles) {
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) {
        throw "Required package file not found: $file (did you run cargo build --release --target $Target first?)"
    }
}

$ScriptsDir = Join-Path $NativeRoot "scripts\windows"
$helperFiles = @(
    Get-ChildItem -Path "$ScriptsDir\*.cmd", "$ScriptsDir\*.vbs", "$ScriptsDir\*.ps1" -File -ErrorAction Stop
)
if ($helperFiles.Count -eq 0) {
    throw "No helper scripts found under $ScriptsDir (*.cmd, *.vbs, *.ps1)."
}

New-Item -ItemType Directory -Path $DistRoot -Force | Out-Null
if (Test-Path -LiteralPath $StageDir) {
    Remove-Item -LiteralPath $StageDir -Recurse -Force
}
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null

Copy-Item -LiteralPath (Join-Path $ReleaseDir "csagent-agent.exe") -Destination $StageDir
Copy-Item -LiteralPath (Join-Path $ReleaseDir "csagent-collector.exe") -Destination $StageDir
Copy-Item -LiteralPath (Join-Path $NativeRoot "csagent-collector\collector.ini.example") -Destination $StageDir
Copy-Item -LiteralPath (Join-Path $NativeRoot "README.md") -Destination $StageDir
foreach ($helper in $helperFiles) {
    Copy-Item -LiteralPath $helper.FullName -Destination $StageDir
}

$commit = "$env:GITHUB_SHA"
if ([string]::IsNullOrWhiteSpace($commit)) {
    try {
        $commit = (& git -C $NativeRoot rev-parse --short HEAD 2>$null | Select-Object -First 1).Trim()
    }
    catch {
        $commit = ""
    }
}
$versionLines = @("version=$Version")
if (-not [string]::IsNullOrWhiteSpace($commit)) {
    $versionLines += "commit=$commit"
}
Set-Content -LiteralPath (Join-Path $StageDir "VERSION.txt") -Value $versionLines -Encoding ascii

if (Test-Path -LiteralPath $ZipPath) {
    Remove-Item -LiteralPath $ZipPath -Force
}
Compress-Archive -Path $StageDir -DestinationPath $ZipPath -CompressionLevel Optimal -Force

function Find-Iscc {
    if (-not [string]::IsNullOrWhiteSpace($env:ISCC_PATH)) {
        if (Test-Path -LiteralPath $env:ISCC_PATH -PathType Leaf) {
            return $env:ISCC_PATH
        }
    }
    $command = Get-Command "ISCC.exe" -ErrorAction SilentlyContinue
    if ($command) {
        return $command.Source
    }
    $roots = @(
        [Environment]::GetFolderPath("ProgramFiles"),
        [Environment]::GetFolderPath("ProgramFilesX86")
    ) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    foreach ($root in $roots) {
        $directories = Get-ChildItem -Path (Join-Path $root "Inno Setup*") -Directory -ErrorAction SilentlyContinue
        foreach ($directory in $directories) {
            $candidate = Join-Path $directory.FullName "ISCC.exe"
            if (Test-Path -LiteralPath $candidate -PathType Leaf) {
                return $candidate
            }
        }
    }
    return $null
}

if (-not $SkipInstaller) {
    $iscc = Find-Iscc
    if ([string]::IsNullOrWhiteSpace($iscc)) {
        throw "Inno Setup 6 compiler (ISCC.exe) not found. Install Inno Setup or pass -SkipInstaller."
    }
    $issPath = Join-Path $NativeRoot "installer\csagent-collector.iss"
    if (-not (Test-Path -LiteralPath $issPath -PathType Leaf)) {
        throw "Installer script not found: $issPath"
    }
    if (Test-Path -LiteralPath $InstallerPath) {
        Remove-Item -LiteralPath $InstallerPath -Force
    }
    Write-Host "Building installer with $iscc"
    & $iscc "/DAppVersion=$Version" "/DSourceDir=$StageDir" "/DOutputDir=$DistRoot" "/DOutputBaseFilename=$InstallerName" $issPath
    if ($LASTEXITCODE -ne 0) {
        throw "Inno Setup compilation failed with exit code $LASTEXITCODE"
    }
    if (-not (Test-Path -LiteralPath $InstallerPath -PathType Leaf)) {
        throw "Installer output not found: $InstallerPath"
    }
}

$checksumLines = @()
foreach ($artifact in @($ZipPath, $InstallerPath)) {
    if (Test-Path -LiteralPath $artifact -PathType Leaf) {
        $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $artifact).Hash.ToLowerInvariant()
        $checksumLines += "$hash  $([System.IO.Path]::GetFileName($artifact))"
    }
}
Set-Content -LiteralPath $ChecksumPath -Value $checksumLines -Encoding ascii

$zipSizeMb = [math]::Round((Get-Item -LiteralPath $ZipPath).Length / 1MB, 2)
Write-Host "Packaged directory: $StageDir"
Write-Host "Packaged zip: $ZipPath ($zipSizeMb MB, $($helperFiles.Count) helper scripts)"
if (-not $SkipInstaller) {
    $installerSizeMb = [math]::Round((Get-Item -LiteralPath $InstallerPath).Length / 1MB, 2)
    Write-Host "Packaged installer: $InstallerPath ($installerSizeMb MB)"
}
Write-Host "Checksums: $ChecksumPath"

if (-not [string]::IsNullOrWhiteSpace($env:GITHUB_OUTPUT)) {
    $utf8NoBom = New-Object System.Text.UTF8Encoding $false
    $lines = "zip_path=$ZipPath`npackage_name=$PackageName`nchecksum_path=$ChecksumPath`n"
    if (-not $SkipInstaller) {
        $lines += "installer_path=$InstallerPath`ninstaller_name=$InstallerName.exe`n"
    }
    [System.IO.File]::AppendAllText($env:GITHUB_OUTPUT, $lines, $utf8NoBom)
}
