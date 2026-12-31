<#
.SYNOPSIS
    Development build for the DevPanel vps-agent daemon.

.EXAMPLE
    .\Dev.ps1
    .\Dev.ps1 -Check
    .\Dev.ps1 -Run
#>
param(
    [switch]$Check,
    [switch]$Run
)

$ErrorActionPreference = "Stop"
$ManifestPath = Join-Path $PSScriptRoot "Cargo.toml"

if (-not (Test-Path $ManifestPath)) {
    Write-Error "Could not find Cargo.toml at $ManifestPath"
    exit 1
}

$CargoArgs = if ($Check) {
    @("check", "--manifest-path", $ManifestPath)
} elseif ($Run) {
    @("run", "--manifest-path", $ManifestPath)
} else {
    @("build", "--manifest-path", $ManifestPath)
}

Write-Host "DevPanel vps-agent (dev) — cargo $($CargoArgs -join ' ')" -ForegroundColor Cyan
& cargo @CargoArgs

if ($LASTEXITCODE -ne 0) {
    Write-Error "Dev build failed with exit code $LASTEXITCODE"
    exit $LASTEXITCODE
}

if (-not $Check -and -not $Run) {
    Write-Host "Build succeeded: $(Join-Path $PSScriptRoot 'target\debug\vps-agent.exe')" -ForegroundColor Green
}
