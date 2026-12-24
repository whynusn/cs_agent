<#
.SYNOPSIS
Packages prebuilt csagent Windows binaries and helper scripts into a zip archive.

.DESCRIPTION
Collects the same files as native/scripts/build-windows.sh from an already-built
cargo target directory. Does NOT invoke cargo or install Rust itself, so it can
run standalone in CI or on a build machine.

.PARAMETER Version
Package version label. Defaults to GITHUB_REF_NAME (for tags like v1.2.3 -> 1.2.3)
or [workspace.package] version from native/Cargo.toml.

.PARAMETER Target
Rust target triple directory under target/. Defaults to x86_64-pc-windows-msvc.

.PARAMETER Profile
Cargo profile directory name. Defaults to release.

.EXAMPLE
pwsh native/scripts/package-windows.ps1 -Version 1.0.0
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$Target = "x86_64-pc-windows-msvc",
    [string]$Profile = "release",
    [string]$ReleaseDir = ""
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
$DistRoot = Join-Path $NativeRoot "dist"
$StageDir = Join-Path $DistRoot $PackageName
$ZipPath = Join-Path $DistRoot "$PackageName.zip"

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

if (Test-Path -LiteralPath $ZipPath) {
    Remove-Item -LiteralPath $ZipPath -Force
}
Compress-Archive -Path $StageDir -DestinationPath $ZipPath -CompressionLevel Optimal -Force

$zipSizeMb = [math]::Round((Get-Item -LiteralPath $ZipPath).Length / 1MB, 2)
Write-Host "Packaged directory: $StageDir"
Write-Host "Packaged zip: $ZipPath ($zipSizeMb MB, $($helperFiles.Count) helper scripts)"

if (-not [string]::IsNullOrWhiteSpace($env:GITHUB_OUTPUT)) {
    $utf8NoBom = New-Object System.Text.UTF8Encoding $false
    $lines = "zip_path=$ZipPath`npackage_name=$PackageName`n"
    [System.IO.File]::AppendAllText($env:GITHUB_OUTPUT, $lines, $utf8NoBom)
}
