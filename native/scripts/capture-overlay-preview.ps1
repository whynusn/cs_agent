<#
.SYNOPSIS
Captures the native overlay UI v2 in preview mode for CI visual verification.

.DESCRIPTION
Launches csagent-agent.exe --preview-overlay, waits for the native window to
signal readiness through CS_AGENT_PREVIEW_READY, lets the Fluent enter
animation settle, and saves the bottom-right screen region as a PNG artifact.
#>
[CmdletBinding()]
param(
    [string]$AgentExe = "",
    [string]$ReadyFile = "",
    [string]$OutputPng = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$NativeRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($AgentExe)) {
    $AgentExe = Join-Path $NativeRoot "target\x86_64-pc-windows-msvc\release\csagent-agent.exe"
}
if ([string]::IsNullOrWhiteSpace($ReadyFile)) {
    $ReadyFile = Join-Path ([System.IO.Path]::GetTempPath()) "csagent-overlay-ready"
}
if ([string]::IsNullOrWhiteSpace($OutputPng)) {
    $OutputPng = Join-Path $NativeRoot "dist\overlay-preview.png"
}

if (-not (Test-Path -LiteralPath $AgentExe -PathType Leaf)) {
    throw "Overlay preview executable not found: $AgentExe"
}

$OutputDir = Split-Path -Parent $OutputPng
if (-not (Test-Path -LiteralPath $OutputDir)) {
    New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
}
if (Test-Path -LiteralPath $ReadyFile) {
    Remove-Item -LiteralPath $ReadyFile -Force
}
if (Test-Path -LiteralPath $OutputPng) {
    Remove-Item -LiteralPath $OutputPng -Force
}

Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class CsAgentPreviewScreen {
    [DllImport("user32.dll")]
    public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")]
    public static extern int GetSystemMetrics(int index);
}
'@
[void][CsAgentPreviewScreen]::SetProcessDPIAware()

$startInfo = [System.Diagnostics.ProcessStartInfo]::new()
$startInfo.FileName = $AgentExe
$startInfo.Arguments = "--preview-overlay"
$startInfo.UseShellExecute = $false
$startInfo.CreateNoWindow = $true
$startInfo.WorkingDirectory = $NativeRoot
$startInfo.Environment["CS_AGENT_PREVIEW_READY"] = $ReadyFile
$process = [System.Diagnostics.Process]::new()
$process.StartInfo = $startInfo

try {
    [void]$process.Start()
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    while (-not (Test-Path -LiteralPath $ReadyFile -PathType Leaf)) {
        if ($process.HasExited) {
            throw "Overlay preview process exited early with code $($process.ExitCode)."
        }
        if ([DateTime]::UtcNow -gt $deadline) {
            throw "Timed out waiting for overlay preview window readiness."
        }
        Start-Sleep -Milliseconds 100
    }

    # Let the 250ms enter animation settle before capturing.
    Start-Sleep -Milliseconds 700

    $screenWidth = [CsAgentPreviewScreen]::GetSystemMetrics(0)
    $screenHeight = [CsAgentPreviewScreen]::GetSystemMetrics(1)
    $captureWidth = [Math]::Min(560, $screenWidth)
    $captureHeight = [Math]::Min(720, $screenHeight)
    $x = [Math]::Max(0, $screenWidth - $captureWidth)
    $y = [Math]::Max(0, $screenHeight - $captureHeight)

    $bitmap = [System.Drawing.Bitmap]::new($captureWidth, $captureHeight)
    try {
        $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
        try {
            $graphics.CopyFromScreen($x, $y, 0, 0, [System.Drawing.Size]::new($captureWidth, $captureHeight))
        }
        finally {
            $graphics.Dispose()
        }
        $bitmap.Save($OutputPng, [System.Drawing.Imaging.ImageFormat]::Png)
    }
    finally {
        $bitmap.Dispose()
    }

    Write-Host "Overlay preview captured: $OutputPng ($captureWidth x $captureHeight from $x,$y)"
}
finally {
    if (-not $process.HasExited) {
        $process.Kill()
        $process.WaitForExit(5000) | Out-Null
    }
    $process.Dispose()
    if (Test-Path -LiteralPath $ReadyFile) {
        Remove-Item -LiteralPath $ReadyFile -Force -ErrorAction SilentlyContinue
    }
}
