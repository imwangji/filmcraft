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
    $filmPageText = [ordered]@{
        '<html lang="en">' = '<html lang="zh-CN">'
        '<title>FilmCraft</title>' = '<title>FilmCraft MAJI TV</title>'
        '<canvas id="filmcraft_canvas">' = '<canvas id="filmcraft_canvas" data-filmcraft-edition="majitv" data-interface-language="zh-cn" data-chinese-font="./NotoSansSC-Medium.otf?v=__FC_BUILD__" data-chinese-font-bold="./NotoSansSC-Bold.otf?v=__FC_BUILD__">'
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
    $filmHtml = $filmHtml.Replace('__FC_BUILD__', $filmBuildId)
    [IO.File]::WriteAllText($filmIndex, $filmHtml, [Text.UTF8Encoding]::new($false))

    $filmFontRoot = Join-Path $filmTarget 'majitv-cjk'
    New-Item -Path $filmFontRoot -ItemType Directory -Force | Out-Null
    $filmFontOrigin = 'https://raw.githubusercontent.com/notofonts/noto-cjk/f8d157532fbfaeda587e826d4cd5b21a49186f7c/Sans'
    $filmFontAssets = @{
        'NotoSansSC-Medium.otf' = @{
            url = "$filmFontOrigin/SubsetOTF/SC/NotoSansSC-Medium.otf"
            sha256 = '7633f5a016d4dd95e685a69633d818aabc4644c4b08e26bd35b1b30c45ed5dda'
        }
        'NotoSansSC-Bold.otf' = @{
            url = "$filmFontOrigin/SubsetOTF/SC/NotoSansSC-Bold.otf"
            sha256 = 'c6cb5a93abaa9edc8ee7463b7ebb7f42d618d40e6ed2f7a5371c97b0b64767c0'
        }
        'OFL.txt' = @{
            url = "$filmFontOrigin/LICENSE"
            sha256 = '6a73f9541c2de74158c0e7cf6b0a58ef774f5a780bf191f2d7ec9cc53efe2bf2'
        }
    }
    foreach ($filmAsset in $filmFontAssets.Keys) {
        $filmCachedAsset = Join-Path $filmFontRoot $filmAsset
        $filmAssetInfo = $filmFontAssets[$filmAsset]
        if (-not (Test-Path -LiteralPath $filmCachedAsset)) {
            $filmDownload = "$filmCachedAsset.$filmBuildId.tmp"
            Invoke-WebRequest -Uri $filmAssetInfo.url -OutFile $filmDownload -TimeoutSec 120
            if ((Get-FileHash -LiteralPath $filmDownload -Algorithm SHA256).Hash -ine $filmAssetInfo.sha256) {
                throw "The downloaded Chinese font asset has an invalid checksum: $filmAsset"
            }
            Move-Item -LiteralPath $filmDownload -Destination $filmCachedAsset -Force
        }
        if ((Get-FileHash -LiteralPath $filmCachedAsset -Algorithm SHA256).Hash -ine $filmAssetInfo.sha256) {
            throw "The cached Chinese font asset has an invalid checksum: $filmCachedAsset"
        }
    }
    Copy-Item -LiteralPath (Join-Path $filmFontRoot 'NotoSansSC-Medium.otf') -Destination $filmWeb
    Copy-Item -LiteralPath (Join-Path $filmFontRoot 'NotoSansSC-Bold.otf') -Destination $filmWeb
    Copy-Item -LiteralPath (Join-Path $filmFontRoot 'OFL.txt') -Destination (Join-Path $filmStage 'OFL-NotoSansSC.txt')
    foreach ($filmFile in @('majitv_server.py', 'storage.py', 'proxies.py', 'range_transcribe.py', 'source_planner.py', 'media_downloader.py', 'project_media_ingest.py', 'media_integrations.py', 'agent_mcp_bridge.py', 'openlist_bridge.py', 'clip_asset_search.py', 'clip_locator.py', 'rough_cut.py', 'auto_broll.py', 'packaging_blueprint.py', 'packaging_renderer.py', 'gateway.py', 'mcp_tools.py')) {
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
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'Start-MajitvStack.ps1') -Destination $filmRoot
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
