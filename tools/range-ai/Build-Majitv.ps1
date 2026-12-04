# Run with PowerShell 7 from a FilmCraft checkout that contains this script.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$DeploymentRoot,
    [switch]$Activate
)

$ErrorActionPreference = 'Stop'
$filmSource = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$filmRoot = [IO.Path]::GetFullPath($DeploymentRoot)
$filmReleases = Join-Path $filmRoot 'releases'
New-Item -Path $filmReleases -ItemType Directory -Force | Out-Null

Push-Location $filmSource
try {
    $filmCommit = (git rev-parse --short HEAD).Trim()
    if ($LASTEXITCODE -ne 0) { throw 'Could not identify the FilmCraft checkout.' }
    $filmBindgen = wasm-bindgen --version
    if ($LASTEXITCODE -ne 0 -or $filmBindgen -ne 'wasm-bindgen 0.2.129') { throw 'Install wasm-bindgen-cli 0.2.129.' }
    cargo build -p filmcraft-web --target wasm32-unknown-unknown --release --locked
    if ($LASTEXITCODE -ne 0) { throw 'FilmCraft Web compilation failed.' }

    $filmBuildId = [DateTime]::UtcNow.ToString('yyyyMMdd-HHmmssfff') + 'Z-' + $filmCommit
    $filmStage = Join-Path $filmReleases ('.staging-' + [Guid]::NewGuid().ToString('N'))
    $filmWeb = Join-Path $filmStage 'www'
    $filmRelease = Join-Path $filmReleases $filmBuildId
    New-Item -Path $filmWeb -ItemType Directory | Out-Null
    $filmTarget = if ($env:CARGO_TARGET_DIR) { [IO.Path]::GetFullPath($env:CARGO_TARGET_DIR, $filmSource) } else { Join-Path $filmSource 'target' }
    $filmWasm = Join-Path $filmTarget 'wasm32-unknown-unknown/release/filmcraft_web.wasm'
    wasm-bindgen --target web --no-typescript --out-dir $filmWeb $filmWasm
    if ($LASTEXITCODE -ne 0) { throw "wasm-bindgen failed. Staging path: $filmStage" }

    $filmSite = Join-Path $filmSource 'apps/filmcraft-web/web'
    Get-ChildItem -LiteralPath $filmSite -File | Where-Object Extension -ne '.attribution' | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination $filmWeb
    }
    $filmIndex = Join-Path $filmWeb 'index.html'
    $filmHtml = [IO.File]::ReadAllText($filmIndex)
    $filmHtml = $filmHtml.Replace('__FC_BUILD__', $filmBuildId).Replace('<title>FilmCraft</title>', '<title>FilmCraft MAJI TV</title>').Replace('Loading FilmCraft…', 'Loading FilmCraft MAJI TV…')
    [IO.File]::WriteAllText($filmIndex, $filmHtml, [Text.UTF8Encoding]::new($false))
    foreach ($filmFile in @('majitv_server.py', 'gateway.py', 'mcp_tools.py')) {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot $filmFile) -Destination $filmStage
    }
    foreach ($filmFile in @('NOTICE', 'ATTRIBUTION.md', 'LICENSE-APACHE', 'LICENSE-MIT')) {
        Copy-Item -LiteralPath (Join-Path $filmSource $filmFile) -Destination $filmStage
    }
    $filmFiles = Get-ChildItem -LiteralPath $filmWeb -File | ForEach-Object {
        @{ name = $_.Name; bytes = $_.Length; sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant() }
    }
    $filmDirty = [bool](git status --porcelain -- Cargo.toml Cargo.lock apps/filmcraft-web crates/ui-egui tools/range-ai)
    @{ product = 'FilmCraft MAJI TV'; release = $filmBuildId; source_commit = $filmCommit; source_has_local_changes = $filmDirty; files = @($filmFiles) } |
        ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $filmStage 'manifest.json') -Encoding utf8NoBOM
    [IO.Directory]::Move($filmStage, $filmRelease)

    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'Start-Majitv.py') -Destination $filmRoot
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'MAJITV.md') -Destination (Join-Path $filmRoot 'README.md')
    if ($Activate) {
        $filmPointer = Join-Path $filmRoot 'current.txt'
        $filmTempPointer = "$filmPointer.$filmBuildId.tmp"
        [IO.File]::WriteAllText($filmTempPointer, "$filmBuildId`n", [Text.UTF8Encoding]::new($false))
        [IO.File]::Move($filmTempPointer, $filmPointer, $true)
    }
    Write-Output $filmRelease
} finally {
    Pop-Location
}
