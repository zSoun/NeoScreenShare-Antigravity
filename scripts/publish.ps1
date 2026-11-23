param(
    [string]$Version,
    [string]$Notes = "Atualização do NeoScreenShare",
    [switch]$SkipCheck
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
    $repo = $cfg.githubRepo
    $ver = if ($Version) { $Version.TrimStart("v") } else { $cfg.version }
    $tag = "v$ver"

    if (-not $env:TAURI_SIGNING_PRIVATE_KEY) {
        throw "Defina a variável de ambiente TAURI_SIGNING_PRIVATE_KEY (e TAURI_SIGNING_PRIVATE_KEY_PASSWORD se houver) antes de publicar."
    }

    if (-not $SkipCheck) {
        & "$PSScriptRoot\check.ps1"
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }

    Write-Host "`nCompilando instalador NSIS assinado para $tag ($repo)..." -ForegroundColor Cyan
    npx --yes @tauri-apps/cli@2 build --bundles nsis --config "$root\apps\desktop\src-tauri\tauri.conf.json"
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $nsisDir = "$root\target\release\bundle\nsis"
    $installer = Get-ChildItem $nsisDir -Filter "*-setup.exe" | Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $installer) { throw "Instalador NSIS não encontrado em $nsisDir" }

    $sigFile = "$($installer.FullName).sig"
    if (-not (Test-Path $sigFile)) { throw "Arquivo de assinatura .sig não encontrado: $sigFile" }

    $signature = (Get-Content $sigFile -Raw).Trim()
    $downloadUrl = "https://github.com/$repo/releases/download/$tag/$($installer.Name)"

    $latest = @{
        version   = $ver
        notes     = $Notes
        pub_date  = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
        platforms = @{
            "windows-x86_64" = @{
                signature = $signature
                url       = $downloadUrl
            }
        }
    } | ConvertTo-Json -Depth 5

    $latestPath = "$nsisDir\latest.json"
    Set-Content -Path $latestPath -Value $latest -Encoding UTF8

    Write-Host "Publicando GitHub Release $tag em $repo..." -ForegroundColor Cyan
    gh release create $tag `
        "$($installer.FullName)" `
        "$sigFile" `
        "$latestPath" `
        --repo $repo `
        --title "NeoScreenShare $tag" `
        --notes $Notes

    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Write-Host "Release $tag publicada com sucesso!" -ForegroundColor Green
} finally {
    Pop-Location
}
