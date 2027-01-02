[CmdletBinding()]
param(
    [string]$InstallerPath = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$NativeRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($InstallerPath)) {
    $candidates = @(
        Get-ChildItem -Path (Join-Path $NativeRoot "dist\csagent-collector-setup-*-win-x64.exe") -File -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending
    )
    if ($candidates.Count -eq 0) {
        throw "Installer exe not found under native/dist."
    }
    $InstallerPath = $candidates[0].FullName
}
if (-not (Test-Path -LiteralPath $InstallerPath -PathType Leaf)) {
    throw "Installer not found: $InstallerPath"
}

$installDir = Join-Path $env:LOCALAPPDATA "CsAgent\native-collector"
$exePath = Join-Path $installDir "csagent-collector.exe"
$configPath = Join-Path $installDir "collector.ini"
$taskName = "CS Agent Qianniu Collector"

function Invoke-Installer {
    param([string]$Path, [string[]]$Arguments)
    $process = Start-Process -FilePath $Path -ArgumentList $Arguments -PassThru
    if (-not $process.WaitForExit(300000)) {
        try { $process.Kill() } catch { }
        throw "Installer '$Path' timed out"
    }
    if ($process.ExitCode -ne 0) {
        throw "Installer '$Path' exited with code $($process.ExitCode)"
    }
}

function Clear-CollectorInstall {
    & schtasks.exe /end /tn $taskName 2>$null | Out-Null
    & schtasks.exe /delete /tn $taskName /f 2>$null | Out-Null
    & taskkill.exe /IM csagent-collector.exe /F 2>$null | Out-Null
    Remove-ItemProperty -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run" -Name "CSAgentQianniuCollector" -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $installDir) {
        Remove-Item -LiteralPath $installDir -Recurse -Force
    }
}

Clear-CollectorInstall
try {
    Write-Host "First silent install: $InstallerPath"
    Invoke-Installer -Path $InstallerPath -Arguments @("/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-")
    if (-not (Test-Path -LiteralPath $exePath -PathType Leaf)) {
        throw "Collector exe was not installed: $exePath"
    }
    if (-not (Test-Path -LiteralPath $configPath -PathType Leaf)) {
        throw "Default collector.ini was not created: $configPath"
    }
    $hashBefore = (Get-FileHash -Algorithm SHA256 -LiteralPath $exePath).Hash
    Add-Content -LiteralPath $configPath -Value "# csagent-installer-idempotency-marker" -Encoding ascii

    Write-Host "Second silent install (idempotent update)"
    Invoke-Installer -Path $InstallerPath -Arguments @("/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-")
    if (-not (Test-Path -LiteralPath $exePath -PathType Leaf)) {
        throw "Collector exe missing after update"
    }
    if (-not (Select-String -LiteralPath $configPath -SimpleMatch "# csagent-installer-idempotency-marker" -Quiet)) {
        throw "Existing collector.ini was not preserved across update"
    }
    $hashAfter = (Get-FileHash -Algorithm SHA256 -LiteralPath $exePath).Hash
    if ($hashBefore -ne $hashAfter) {
        throw "Collector exe hash changed unexpectedly across identical installer runs"
    }

    Start-Sleep -Seconds 2
    $process = Get-Process -Name "csagent-collector" -ErrorAction SilentlyContinue
    if (-not $process) {
        throw "Collector process was not started after install"
    }
    & schtasks.exe /query /tn $taskName 2>$null | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "Scheduled task '$taskName' was not created"
    }

    $uninstaller = Join-Path $installDir "unins000.exe"
    if (-not (Test-Path -LiteralPath $uninstaller -PathType Leaf)) {
        throw "Uninstaller not found: $uninstaller"
    }
    Write-Host "Silent uninstall"
    Invoke-Installer -Path $uninstaller -Arguments @("/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART")
    $deadline = (Get-Date).AddSeconds(30)
    while ((Test-Path -LiteralPath $exePath) -and ((Get-Date) -lt $deadline)) {
        Start-Sleep -Milliseconds 500
    }
    if (Test-Path -LiteralPath $exePath) {
        throw "Collector exe still present after uninstall"
    }
    if (-not (Test-Path -LiteralPath $configPath -PathType Leaf)) {
        throw "collector.ini should be preserved after uninstall"
    }
    Write-Host "Installer verification passed."
}
finally {
    Clear-CollectorInstall
    $global:LASTEXITCODE = 0
}
exit 0
