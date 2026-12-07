<#
.SYNOPSIS
    Deploy FilmLibrary App source files from this repository to Z:\FilmLibrary\App.

.DESCRIPTION
    Copies only application code (`App\*.py` and `App\web\*`) to the target FilmLibrary
    installation without touching `Data\`, `Films\`, `Runtime\`, or `Data\settings.json`.
    When `-Restart` is passed, gracefully stops and restarts the service via `Start.ps1`
    and verifies `GET /api/status`.
#>
param(
    [string]$TargetRoot = 'Z:\FilmLibrary',
    [switch]$Restart
)

$ErrorActionPreference = 'Stop'

$sourceApp = Join-Path $PSScriptRoot 'App'
$targetApp = Join-Path $TargetRoot 'App'
$targetWeb = Join-Path $targetApp 'web'

if (-not (Test-Path -LiteralPath $sourceApp)) {
    throw "Source App directory not found: $sourceApp"
}
if (-not (Test-Path -LiteralPath $TargetRoot)) {
    throw "Target FilmLibrary root not found: $TargetRoot"
}

if ($Restart) {
    $startScript = Join-Path $TargetRoot 'Start.ps1'
    if (Test-Path -LiteralPath $startScript) {
        Write-Host "Stopping FilmLibrary at $TargetRoot ..."
        & powershell -ExecutionPolicy Bypass -File $startScript -Stop
    }
}

New-Item -ItemType Directory -Path $targetWeb -Force | Out-Null
Copy-Item -Path (Join-Path $sourceApp '*.py') -Destination $targetApp -Force
Copy-Item -Path (Join-Path $sourceApp 'web\*') -Destination $targetWeb -Force

# Remove stale bytecode cache so Python always loads updated modules cleanly.
$pycache = Join-Path $targetApp '__pycache__'
if (Test-Path -LiteralPath $pycache) {
    Remove-Item -LiteralPath $pycache -Recurse -Force
}

Write-Host "Deployed FilmLibrary App files to $targetApp"

if ($Restart) {
    $startScript = Join-Path $TargetRoot 'Start.ps1'
    if (-not (Test-Path -LiteralPath $startScript)) {
        throw "Start.ps1 not found under $TargetRoot"
    }
    Write-Host "Starting FilmLibrary quietly..."
    & powershell -ExecutionPolicy Bypass -File $startScript -Quiet
    $settingsPath = Join-Path $TargetRoot 'Data\settings.json'
    $port = if (Test-Path -LiteralPath $settingsPath) {
        (Get-Content -LiteralPath $settingsPath -Raw | ConvertFrom-Json).port
    } else { 8765 }
    $status = Invoke-RestMethod -Uri "http://127.0.0.1:$port/api/status" -TimeoutSec 5
    Write-Host ("FilmLibrary online: service={0} films={1} shots={2} active={3} failed={4}" -f `
        $status.service, $status.film_count, $status.shot_count, $status.active, $status.failed)
}
