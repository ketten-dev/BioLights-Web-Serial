# Bouwt de BioLights-firmware: pc-tests -> release-build -> dist/biolights-fw.uf2
#
#   .\build.ps1                 # testen + bouwen
#   .\build.ps1 -Flash COM15    # daarna ook flashen (zet het bord zelf in BOOTSEL)
#   .\build.ps1 -Publish       # daarna ../pwm_controller.uf2 vervangen + sw.js-cache ophogen
#   .\build.ps1 -SkipTests
param(
    [string]$Flash = "",
    [switch]$Publish,
    [switch]$SkipTests
)
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

# Rust (rustup) en MinGW-w64 (WinLibs, voor host-tools tijdens de build) op het PATH
$paths = @("$env:USERPROFILE\.cargo\bin")
$winlibs = Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages" -Directory -Filter "BrechtSanders.WinLibs*" -ErrorAction SilentlyContinue |
    ForEach-Object { Join-Path $_.FullName "mingw64\bin" } | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($winlibs) { $paths += $winlibs } else { Write-Warning "WinLibs (MinGW-w64) niet gevonden; zie README" }
$env:PATH = ($paths -join ";") + ";" + $env:PATH

function Invoke-Step([string]$what, [scriptblock]$cmd) {
    Write-Host "==> $what" -ForegroundColor Cyan
    & $cmd
    if ($LASTEXITCODE -ne 0) { throw "$what mislukt (exit $LASTEXITCODE)" }
}

$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $PSScriptRoot "target" }

if (-not $SkipTests) {
    Invoke-Step "pc-tests (biolights-core)" { cargo test -p biolights-core --target x86_64-pc-windows-gnu }
}
Invoke-Step "firmware bouwen" { cargo build --release }
New-Item -ItemType Directory -Force dist | Out-Null
Invoke-Step "uf2 maken" { python -I tools\elf2uf2.py (Join-Path $targetDir "thumbv6m-none-eabi\release\biolights-fw") dist\biolights-fw.uf2 }

if ($Publish) {
    Write-Host "==> publiceren naar de webapp" -ForegroundColor Cyan
    Copy-Item dist\biolights-fw.uf2 ..\pwm_controller.uf2 -Force
    # Service worker serveert cache-first: zonder nieuwe cache-naam houden
    # terugkerende bezoekers de oude .uf2.
    $sw = Join-Path (Resolve-Path ..) "sw.js"
    $text = [IO.File]::ReadAllText($sw)
    $m = [regex]::Match($text, "biolights-cache-v(\d+)")
    if (-not $m.Success) { throw "CACHE_NAME niet gevonden in sw.js" }
    $new = "biolights-cache-v$([int]$m.Groups[1].Value + 1)"
    [IO.File]::WriteAllText($sw, $text.Replace($m.Value, $new), (New-Object Text.UTF8Encoding $false))
    Write-Host "pwm_controller.uf2 vervangen, sw.js: $($m.Value) -> $new" -ForegroundColor Green
}

if ($Flash) {
    Write-Host "==> flashen via $Flash" -ForegroundColor Cyan
    # Onze firmware kent BOOTSEL; de oude C++-firmware reageert op een 1200-baud touch.
    try { powershell -NoProfile -ExecutionPolicy Bypass -File tools\serial.ps1 -Port $Flash -Lines "BOOTSEL" -Seconds 1 2>$null | Out-Null } catch {}
    $drive = $null
    for ($i = 0; $i -lt 20 -and -not $drive; $i++) {
        Start-Sleep -Milliseconds 500
        $drive = (Get-Volume | Where-Object { $_.FileSystemLabel -eq "RPI-RP2" } | Select-Object -First 1).DriveLetter
        if ($i -eq 6 -and -not $drive) {
            try { powershell -NoProfile -ExecutionPolicy Bypass -File tools\serial.ps1 -Port $Flash -Bootsel1200 2>$null | Out-Null } catch {}
        }
    }
    if (-not $drive) { throw "Geen RPI-RP2-schijf: houd BOOTSEL ingedrukt en sluit het bord opnieuw aan" }
    Copy-Item dist\biolights-fw.uf2 "${drive}:\"
    Write-Host "Geflasht naar ${drive}: - het bord herstart nu met de nieuwe firmware" -ForegroundColor Green
}
