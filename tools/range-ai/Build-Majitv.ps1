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
    $filmTarget = if ($env:CARGO_TARGET_DIR) {
        if ([IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) { $env:CARGO_TARGET_DIR } else { [IO.Path]::GetFullPath((Join-Path $filmSource $env:CARGO_TARGET_DIR)) }
    } else {
        Join-Path $filmSource 'target'
    }
    $filmWasm = Join-Path $filmTarget 'wasm32-unknown-unknown/release/filmcraft_web.wasm'
    wasm-bindgen --target web --no-typescript --out-dir $filmWeb $filmWasm
    if ($LASTEXITCODE -ne 0) { throw "wasm-bindgen failed. Staging path: $filmStage" }

    $filmSite = Join-Path $filmSource 'apps/filmcraft-web/web'
    Get-ChildItem -LiteralPath $filmSite -File | Where-Object Extension -ne '.attribution' | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination $filmWeb
    }
    $filmIndex = Join-Path $filmWeb 'index.html'
    $filmHtml = [IO.File]::ReadAllText($filmIndex)
    $filmHtml = $filmHtml.Replace('__FC_BUILD__', $filmBuildId)
    $filmPageText = [ordered]@{
        '<html lang="en">' = '<html lang="zh-CN">'
        '<title>FilmCraft</title>' = '<title>FilmCraft MAJI TV</title>'
        '<canvas id="filmcraft_canvas">' = '<canvas id="filmcraft_canvas" data-filmcraft-edition="majitv" data-interface-language="zh-cn" data-chinese-font="./NotoSansCJKsc-Regular.otf">'
        'Loading FilmCraft…' = '正在加载 FilmCraft MAJI TV…'
        'FilmCraft stopped working' = 'FilmCraft 停止运行'
        'Unsaved changes are kept in the browser every few seconds and come back when you reload.' = '浏览器每隔几秒保存一次未保存的更改，刷新后即可恢复。'
        '>Reload</button>' = '>重新加载并恢复</button>'
        '() => location.reload();' = '() => { const url = new URL(location.href); url.searchParams.delete("fresh"); url.searchParams.delete("norecover"); url.searchParams.set("recover", ""); location.assign(url); };'
        'FilmCraft failed to start:' = 'FilmCraft 启动失败：'
    }
    foreach ($filmOriginal in $filmPageText.Keys) {
        if (-not $filmHtml.Contains($filmOriginal)) { throw "The web entry no longer contains: $filmOriginal" }
        $filmHtml = $filmHtml.Replace($filmOriginal, $filmPageText[$filmOriginal])
    }
    [IO.File]::WriteAllText($filmIndex, $filmHtml, [Text.UTF8Encoding]::new($false))

    $filmFontRoot = Join-Path $filmTarget 'majitv-cjk'
    New-Item -Path $filmFontRoot -ItemType Directory -Force | Out-Null
    $filmFontOrigin = 'https://raw.githubusercontent.com/storytold/craft-fonts/b076417b5880bd4154bd22f00695b1d28c6bea83/fonts/noto-sans-cjk-sc'
    $filmFontAssets = @{
        'NotoSansCJKsc-Regular.otf' = '2c76254f6fc379fddfce0a7e84fb5385bb135d3e399294f6eeb6680d0365b74b'
        'OFL.txt' = '6a73f9541c2de74158c0e7cf6b0a58ef774f5a780bf191f2d7ec9cc53efe2bf2'
    }
    foreach ($filmAsset in $filmFontAssets.Keys) {
        $filmCachedAsset = Join-Path $filmFontRoot $filmAsset
        if (-not (Test-Path -LiteralPath $filmCachedAsset)) {
            $filmDownload = "$filmCachedAsset.$filmBuildId.tmp"
            Invoke-WebRequest -Uri "$filmFontOrigin/$filmAsset" -OutFile $filmDownload -TimeoutSec 60
            if ((Get-FileHash -LiteralPath $filmDownload -Algorithm SHA256).Hash -ine $filmFontAssets[$filmAsset]) {
                throw "The downloaded Chinese font asset has an invalid checksum: $filmAsset"
            }
            Move-Item -LiteralPath $filmDownload -Destination $filmCachedAsset -Force
        }
        if ((Get-FileHash -LiteralPath $filmCachedAsset -Algorithm SHA256).Hash -ine $filmFontAssets[$filmAsset]) {
            throw "The cached Chinese font asset has an invalid checksum: $filmCachedAsset"
        }
    }
    Copy-Item -LiteralPath (Join-Path $filmFontRoot 'NotoSansCJKsc-Regular.otf') -Destination $filmWeb
    Copy-Item -LiteralPath (Join-Path $filmFontRoot 'OFL.txt') -Destination (Join-Path $filmStage 'OFL-NotoSansCJKsc.txt')
    foreach ($filmFile in @('majitv_server.py', 'storage.py', 'proxies.py', 'range_transcribe.py', 'gateway.py', 'mcp_tools.py')) {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot $filmFile) -Destination $filmStage
    }
    foreach ($filmFile in @('NOTICE', 'ATTRIBUTION.md', 'LICENSE-APACHE', 'LICENSE-MIT')) {
        Copy-Item -LiteralPath (Join-Path $filmSource $filmFile) -Destination $filmStage
    }
    $filmFiles = Get-ChildItem -LiteralPath $filmWeb -File | ForEach-Object {
        @{ name = $_.Name; bytes = $_.Length; sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant() }
    }
    $filmDirty = [bool](git status --porcelain -- Cargo.toml Cargo.lock apps/filmcraft-web crates/ui-egui tools/range-ai)
    $filmManifest = @{ product = 'FilmCraft MAJI TV'; language = 'zh-CN'; release = $filmBuildId; source_commit = $filmCommit; source_has_local_changes = $filmDirty; files = @($filmFiles) } |
        ConvertTo-Json -Depth 6
    [IO.File]::WriteAllText((Join-Path $filmStage 'manifest.json'), $filmManifest, [Text.UTF8Encoding]::new($false))
    [IO.Directory]::Move($filmStage, $filmRelease)

    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'Start-Majitv.py') -Destination $filmRoot
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'MAJITV.md') -Destination (Join-Path $filmRoot 'README.md')
    if ($Activate) {
        $filmPointer = Join-Path $filmRoot 'current.txt'
        $filmTempPointer = "$filmPointer.$filmBuildId.tmp"
        [IO.File]::WriteAllText($filmTempPointer, "$filmBuildId`n", [Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $filmTempPointer -Destination $filmPointer -Force
    }
    Write-Output $filmRelease
} finally {
    Pop-Location
}
