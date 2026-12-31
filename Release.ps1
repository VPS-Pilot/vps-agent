<#
.SYNOPSIS
    Release build for the DevPanel vps-agent daemon.

.EXAMPLE
    .\Release.ps1
    .\Release.ps1 -Run
    .\Release.ps1 -Target x86_64-unknown-linux-musl
#>
param(
    [switch]$Run,
    [string]$Target = ""
)

$ErrorActionPreference = "Stop"
$ManifestPath = Join-Path $PSScriptRoot "Cargo.toml"

if (-not (Test-Path $ManifestPath)) {
    Write-Error "Could not find Cargo.toml at $ManifestPath"
    exit 1
}

$CargoArgs = if ($Run) {
    @("run", "--release", "--manifest-path", $ManifestPath)
} else {
    @("build", "--release", "--manifest-path", $ManifestPath)
}

if ($Target -ne "") {
    $CargoArgs += @("--target", $Target)
}

Write-Host "DevPanel vps-agent (release) — cargo $($CargoArgs -join ' ')" -ForegroundColor Cyan
& cargo @CargoArgs

if ($LASTEXITCODE -ne 0) {
    Write-Error "Release build failed with exit code $LASTEXITCODE"
    exit $LASTEXITCODE
}

if (-not $Run) {
    if ($Target -ne "") {
        Write-Host "Build succeeded: $(Join-Path $PSScriptRoot "target\$Target\release\vps-agent")" -ForegroundColor Green
    } else {
        Write-Host "Build succeeded: $(Join-Path $PSScriptRoot 'target\release\vps-agent.exe')" -ForegroundColor Green
    }
}
