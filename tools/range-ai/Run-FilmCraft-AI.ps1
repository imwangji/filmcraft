$ErrorActionPreference = 'Stop'

$gatewayProcess = $null
try {
    if (-not $env:FILMCRAFT_AI_URL) {
        $filmAiPort = if ($env:FILMCRAFT_AI_PORT) { $env:FILMCRAFT_AI_PORT } else { '8875' }
        $env:FILMCRAFT_AI_URL = "http://127.0.0.1:$filmAiPort"
        $health = "$($env:FILMCRAFT_AI_URL)/health"
        $gatewayHeaders = @{}
        if ($env:FILMCRAFT_AI_TOKEN) {
            $gatewayHeaders['Authorization'] = "Bearer $($env:FILMCRAFT_AI_TOKEN)"
        }
        function Test-FilmCraftGateway {
            try {
                (Invoke-RestMethod -Uri $health -Headers $gatewayHeaders -TimeoutSec 2).service -eq 'filmcraft-ai'
            } catch { $false }
        }
        if (-not (Test-FilmCraftGateway)) {
            $pythonLauncher = Get-Command py.exe -ErrorAction Stop
            $pythonExe = & $pythonLauncher.Source -3 -c 'import sys; print(sys.executable)'
            if ($LASTEXITCODE -ne 0 -or -not $pythonExe) { throw 'Python 3 is required to start the FilmCraft AI gateway.' }
            $gatewayFile = Join-Path $PSScriptRoot 'gateway.py'
            $gatewayProcess = Start-Process -FilePath $pythonExe -ArgumentList ('"{0}"' -f $gatewayFile) -WindowStyle Hidden -PassThru
            $deadline = [DateTime]::UtcNow.AddSeconds(12)
            while (-not (Test-FilmCraftGateway)) {
                if ($gatewayProcess.HasExited -or [DateTime]::UtcNow -gt $deadline) {
                    throw 'Could not start the FilmCraft AI gateway. Check Python, the gateway settings and the listening port.'
                }
                Start-Sleep -Milliseconds 250
            }
        }
    }
    $profilePath = Join-Path $env:LOCALAPPDATA 'FilmCraft-AI-preview'
    $filmCraft = Start-Process -FilePath (Join-Path $PSScriptRoot 'FilmCraft-AI.exe') -ArgumentList '--data-dir', ('"{0}"' -f $profilePath) -PassThru
    $filmCraft.WaitForExit()
} finally {
    if ($gatewayProcess -and -not $gatewayProcess.HasExited) {
        Stop-Process -InputObject $gatewayProcess
    }
}
