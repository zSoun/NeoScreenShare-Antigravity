param(
    [switch]$SkipBench,
    [switch]$SoftwareBench
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root

try {
    if (-not (Get-Command cmake -ErrorAction SilentlyContinue)) {
        $vsCmake = "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe"
        if (Test-Path $vsCmake) { $env:CMAKE = $vsCmake }
    }
    $cfg = Get-Content "$root\config.json" -Raw | ConvertFrom-Json
    Write-Host "=== NeoScreenShare Check Gate (v$($cfg.version) | $($cfg.githubRepo)) ===" -ForegroundColor Cyan

    Write-Host "`n[1/5] cargo test --workspace" -ForegroundColor Yellow
    cargo test --workspace
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "`n[2/5] npm test (Vitest)" -ForegroundColor Yellow
    npm test
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "`n[3/5] npm run typecheck" -ForegroundColor Yellow
    npm run typecheck
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "`n[4/5] npm run build" -ForegroundColor Yellow
    npm run build
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    if (-not $SkipBench) {
        if ($SoftwareBench) {
            Write-Host "`n[5/5] neo-bench --ci --software (modo funcional WARP + MFT Software)" -ForegroundColor Yellow
            cargo run --release -p neo-bench -- --ci --software
        } else {
            Write-Host "`n[5/5] neo-bench --ci (gate real em GPU física: enc p95 < 16ms, dec p95 < 8ms, >= 95%)" -ForegroundColor Yellow
            cargo run --release -p neo-bench -- --ci
        }
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } else {
        Write-Host "`n[5/5] neo-bench pulado (-SkipBench)" -ForegroundColor DarkGray
    }

    Write-Host "`nTodos os checks passaram!" -ForegroundColor Green
} finally {
    Pop-Location
}
