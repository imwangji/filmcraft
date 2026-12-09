<#
.SYNOPSIS
    Unified 4-service stack manager for FilmCraft MAJI TV (MAJI-49).
.DESCRIPTION
    Starts, stops, restarts, or checks health of all 4 local services in one command:
      1. OpenList          (127.0.0.1:5244) - clears proxy env vars automatically so 115 Cloud works
      2. FilmLibrary       (127.0.0.1:8765) - Z:\FilmLibrary local shot & subtitle search
      3. PackagingAnalyzer (127.0.0.1:8770) - Z:\2号AI包装系统 (2号 AI 包装系统)
      4. FilmCraft MAJI TV (127.0.0.1:8788) - E:\majitv\filmcraft\app web editor + storage API

.EXAMPLE
    .\Start-MajitvStack.ps1 -Action start -OpenBrowser
.EXAMPLE
    .\Start-MajitvStack.ps1 -Action status
.EXAMPLE
    .\Start-MajitvStack.ps1 -Action restart -BindHost 0.0.0.0 -WebOrigin https://edit.example.com
#>
[CmdletBinding()]
param(
    [ValidateSet('start', 'stop', 'restart', 'status')]
    [string]$Action = 'start',
    [string]$AppRoot = '',
    [int]$Port = 8788,
    [string]$BindHost = '127.0.0.1',
    [string]$WebOrigin = '',
    [switch]$OpenBrowser
)

$ErrorActionPreference = 'Stop'

if (-not $AppRoot) {
    if (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'Start-Majitv.py')) {
        $AppRoot = $PSScriptRoot
    } else {
        $AppRoot = 'E:\majitv\filmcraft\app'
    }
}
$AppRoot = [IO.Path]::GetFullPath($AppRoot)
$LogDir = Join-Path $AppRoot 'logs'
New-Item -Path $LogDir -ItemType Directory -Force | Out-Null

function Find-OpenListExe {
    $cmd = Get-Command openlist -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $wingetBase = Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Packages'
    if (Test-Path -LiteralPath $wingetBase) {
        $found = Get-ChildItem -LiteralPath $wingetBase -Recurse -Filter 'openlist.exe' -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($found) { return $found.FullName }
    }
    return $null
}

function Get-PortPids([int]$TargetPort) {
    $conns = Get-NetTCPConnection -LocalPort $TargetPort -State Listen -ErrorAction SilentlyContinue
    if (-not $conns) { return @() }
    return @($conns | Select-Object -ExpandProperty OwningProcess -Unique | Where-Object { $_ -gt 0 })
}

function Stop-PortHolders([int]$TargetPort, [string]$Label) {
    $pids = Get-PortPids $TargetPort
    foreach ($pidVal in $pids) {
        try {
            Stop-Process -Id $pidVal -Force -ErrorAction Stop
            Write-Host "[STOP]  $Label (port $TargetPort, PID $pidVal)" -ForegroundColor Yellow
        } catch {
            Write-Warning "Could not stop PID $pidVal on port ${TargetPort}: $_"
        }
    }
}

function Test-HttpHealth([string]$Url, [int]$TimeoutSec = 2) {
    try {
        # Bypass system proxy explicitly for 127.0.0.1 probes
        $req = [System.Net.HttpWebRequest]::Create($Url)
        $req.Timeout = $TimeoutSec * 1000
        $req.ReadWriteTimeout = $TimeoutSec * 1000
        $req.Proxy = [System.Net.GlobalProxySelection]::GetEmptyWebProxy()
        $resp = $req.GetResponse()
        try {
            $code = [int]$resp.StatusCode
            return ($code -ge 200 -and $code -lt 400)
        } finally {
            $resp.Close()
        }
    } catch {
        return $false
    }
}

function Wait-ForHealth([string]$Url, [string]$Label, [int]$MaxSeconds = 20) {
    $deadline = (Get-Date).AddSeconds($MaxSeconds)
    while ((Get-Date) -lt $deadline) {
        if (Test-HttpHealth $Url 2) {
            return $true
        }
        Start-Sleep -Milliseconds 400
    }
    Write-Warning "$Label did not pass health check ($Url) within ${MaxSeconds}s."
    return $false
}

$Services = @(
    @{
        Name       = 'OpenList'
        Port       = 5244
        HealthUrl  = 'http://127.0.0.1:5244/ping'
        Optional   = $true
        StartFn    = {
            $exe = Find-OpenListExe
            if (-not $exe) {
                Write-Warning '[SKIP]  OpenList not installed (openlist.exe not found).'
                return $false
            }
            $psi = New-Object System.Diagnostics.ProcessStartInfo
            $psi.FileName = $exe
            $psi.Arguments = 'server'
            $psi.WorkingDirectory = $env:USERPROFILE
            $psi.UseShellExecute = $false
            $psi.CreateNoWindow = $true
            foreach ($k in @('HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY', 'http_proxy', 'https_proxy', 'all_proxy')) {
                $psi.EnvironmentVariables[$k] = ''
            }
            $psi.EnvironmentVariables['NO_PROXY'] = '*'
            [System.Diagnostics.Process]::Start($psi) | Out-Null
            return $true
        }
    },
    @{
        Name       = 'FilmLibrary'
        Port       = 8765
        HealthUrl  = 'http://127.0.0.1:8765/'
        Optional   = $true
        StartFn    = {
            $py = 'Z:\FilmLibrary\Runtime\Python\python.exe'
            $srv = 'Z:\FilmLibrary\App\server.py'
            if (-not (Test-Path -LiteralPath $py) -or -not (Test-Path -LiteralPath $srv)) {
                Write-Warning '[SKIP]  Z:\FilmLibrary not present on this machine.'
                return $false
            }
            Start-Process -FilePath $py -ArgumentList @('-B', $srv) -WorkingDirectory 'Z:\FilmLibrary' `
                -WindowStyle Hidden -RedirectStandardOutput (Join-Path $LogDir 'filmlibrary.out.log') `
                -RedirectStandardError (Join-Path $LogDir 'filmlibrary.err.log') | Out-Null
            return $true
        }
    },
    @{
        Name       = 'PackagingAnalyzer'
        Port       = 8770
        HealthUrl  = 'http://127.0.0.1:8770/health'
        Optional   = $true
        StartFn    = {
            $backend = 'Z:\2号AI包装系统\backend'
            $py = Join-Path $backend '.venv\Scripts\python.exe'
            if (-not (Test-Path -LiteralPath $py)) {
                Write-Warning '[SKIP]  Z:\2号AI包装系统 backend venv not present on this machine.'
                return $false
            }
            Start-Process -FilePath $py -ArgumentList @('-m', 'uvicorn', 'app.main:app', '--host', '127.0.0.1', '--port', '8770') `
                -WorkingDirectory $backend -WindowStyle Hidden `
                -RedirectStandardOutput (Join-Path $LogDir 'packaging-analyzer-v2.out.log') `
                -RedirectStandardError (Join-Path $LogDir 'packaging-analyzer-v2.err.log') | Out-Null
            return $true
        }
    },
    @{
        Name       = 'FilmCraft MAJI TV'
        Port       = $Port
        HealthUrl  = "http://127.0.0.1:$Port/api/health"
        Optional   = $false
        StartFn    = {
            $entry = Join-Path $AppRoot 'Start-Majitv.py'
            if (-not (Test-Path -LiteralPath $entry)) {
                throw "Start-Majitv.py not found in $AppRoot"
            }
            $psi = New-Object System.Diagnostics.ProcessStartInfo
            $psi.FileName = 'py'
            $psi.Arguments = "-3 -u -B `"$entry`" --host $BindHost --port $Port"
            $psi.WorkingDirectory = $AppRoot
            $psi.UseShellExecute = $false
            $psi.CreateNoWindow = $true
            if ($WebOrigin) {
                $psi.EnvironmentVariables['FILMCRAFT_WEB_ORIGIN'] = $WebOrigin
            }
            [System.Diagnostics.Process]::Start($psi) | Out-Null
            return $true
        }
    }
)

function Show-StackStatus {
    Write-Host ''
    Write-Host '=== FilmCraft MAJI TV Stack Status ===' -ForegroundColor Cyan
    $rows = foreach ($svc in $Services) {
        $pids = Get-PortPids $svc.Port
        $healthy = Test-HttpHealth $svc.HealthUrl 2
        [PSCustomObject]@{
            Service = $svc.Name
            Port    = $svc.Port
            PIDs    = if ($pids.Count -gt 0) { ($pids -join ',') } else { '-' }
            Status  = if ($healthy) { 'ONLINE' } elseif ($pids.Count -gt 0) { 'STARTING' } else { 'OFFLINE' }
            Health  = $svc.HealthUrl
        }
    }
    $rows | Format-Table -AutoSize
}

if ($Action -eq 'status') {
    Show-StackStatus
    exit 0
}

if ($Action -in @('stop', 'restart')) {
    foreach ($svc in ($Services | Sort-Object { -$_.Port })) {
        Stop-PortHolders $svc.Port $svc.Name
    }
    Start-Sleep -Milliseconds 500
    if ($Action -eq 'stop') {
        Show-StackStatus
        exit 0
    }
}

foreach ($svc in $Services) {
    if (Test-HttpHealth $svc.HealthUrl 2) {
        Write-Host "[OK]    $($svc.Name) already healthy on port $($svc.Port)." -ForegroundColor Green
        continue
    }
    # Clean any dead/hung port holder before starting fresh (prevents Windows SO_REUSEADDR ghosts)
    Stop-PortHolders $svc.Port $svc.Name
    $started = & $svc.StartFn
    if ($started) {
        if (Wait-ForHealth $svc.HealthUrl $svc.Name 25) {
            Write-Host "[READY] $($svc.Name) listening on port $($svc.Port)." -ForegroundColor Green
        }
    }
}

Show-StackStatus

if ($OpenBrowser) {
    Start-Process "http://127.0.0.1:$Port/"
}
