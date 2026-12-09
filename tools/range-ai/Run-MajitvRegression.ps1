<#
.SYNOPSIS
    Mandatory end-to-end regression gate for FilmCraft MAJI TV (MAJI-53).
.DESCRIPTION
    Run before every feature release or bug-fix deployment to guarantee old features
    never regress:
      1. Rust formatting (`cargo fmt --check`)
      2. All `filmcraft-ui-egui` Rust unit tests (`ai_advice`, `server_projects`, etc.)
      3. Native `filmcraft-ui-egui` Clippy (`--all-targets -- -D warnings`)
      4. WebAssembly `filmcraft-web` Clippy (`--target wasm32-unknown-unknown --no-deps -- -D warnings`)
      5. All Python `tools/range-ai/test_*.py` API, storage, proxy, OpenList, rough-cut,
         clip-locator, auto-broll, and ASR cache regression tests
      6. Optional `-LiveSmoke` verification against running `http://127.0.0.1:8788`

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File tools\range-ai\Run-MajitvRegression.ps1
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File tools\range-ai\Run-MajitvRegression.ps1 -LiveSmoke
#>
[CmdletBinding()]
param(
    [switch]$LiveSmoke,
    [int]$Port = 8788
)

$ErrorActionPreference = 'Stop'
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path

function Run-Gate([string]$Name, [scriptblock]$Block) {
    Write-Host ''
    Write-Host "=== [GATE] $Name ===" -ForegroundColor Cyan
    $sw = [Diagnostics.Stopwatch]::StartNew()
    & $Block
    if ($LASTEXITCODE -ne 0) {
        throw "Regression gate FAILED: $Name (exit code $LASTEXITCODE)"
    }
    $sw.Stop()
    Write-Host "[PASS] $Name ($([Math]::Round($sw.Elapsed.TotalSeconds, 1))s)" -ForegroundColor Green
}

Push-Location $RepoRoot
try {
    Run-Gate 'Rust Format Check (cargo fmt --check)' {
        cargo fmt --check
    }

    Run-Gate 'Rust UI/Engine Regression Tests (filmcraft-ui-egui)' {
        cargo test -p filmcraft-ui-egui --lib -- --test-threads=1
    }

    Run-Gate 'Rust Native Clippy (-D warnings)' {
        cargo clippy -p filmcraft-ui-egui --all-targets -- -D warnings
    }

    Run-Gate 'Rust WASM32 Clippy (-D warnings)' {
        cargo clippy -p filmcraft-web --target wasm32-unknown-unknown --no-deps -- -D warnings
    }

    Run-Gate 'Python Backend & Pipeline Regression Suite (tools/range-ai)' {
        py -3 -m unittest discover -s tools/range-ai -p 'test_*.py' -v
    }

    if ($LiveSmoke) {
        Run-Gate "Live Production Smoke Check (http://127.0.0.1:$Port)" {
            $script = @"
import json, urllib.request
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
base = "http://127.0.0.1:$Port"
def get(p):
    with opener.open(base + p, timeout=10) as r:
        assert r.status == 200, f"{p} returned {r.status}"
        return json.loads(r.read().decode("utf-8"))
def post(p, body):
    req = urllib.request.Request(base + p, data=json.dumps(body).encode("utf-8"), headers={"Content-Type": "application/json"})
    with opener.open(req, timeout=15) as r:
        assert r.status == 200, f"{p} returned {r.status}"
        return json.loads(r.read().decode("utf-8"))

h = get("/api/health")
assert h.get("status") == "ok" and h.get("release"), h
sh = get("/api/v1/stack/health")
assert sh.get("ok") and sh["services"]["filmcraft"]["online"], sh
ov = post("/api/v1/packaging-analyzer/storage-overview", {})
assert ov.get("ok") and isinstance(ov.get("files"), list), ov
ol = post("/api/v1/packaging-analyzer/openlist-status", {})
assert isinstance(ol.get("mounts"), list), ol
print(f"Live smoke OK: release={h['release']}, stack_all_online={sh['all_online']}, files={ov['files_count']}, mounts={ol['mounts']}")
"@
            $script | py -3 -
        }
    }

    Write-Host ''
    Write-Host 'ALL MAJI TV REGRESSION GATES PASSED!' -ForegroundColor Green
} finally {
    Pop-Location
}
