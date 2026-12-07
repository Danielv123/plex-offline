# Downloads libmpv-2.dll (latest shinchiro/mpv-winbuild-cmake mpv-dev-x86_64 build) and places it
# next to the dev executables in target\debug and target\release.
# Uses the app's own installer code (player::install), run as an ignored test.
#
#   powershell -ExecutionPolicy Bypass -File tools\fetch-libmpv.ps1 [-Force]
param([switch]$Force)
$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
$targets = @('debug', 'release') | ForEach-Object { Join-Path $root "target\$_" }
$existing = $targets | ForEach-Object { Join-Path $_ 'libmpv-2.dll' } | Where-Object { Test-Path $_ } | Select-Object -First 1

if ($existing -and -not $Force) {
    Write-Host "Using existing $existing (pass -Force to download again)"
    $dll = $existing
} else {
    $dest = Join-Path $root 'target\libmpv'
    New-Item -ItemType Directory -Force $dest | Out-Null
    $env:PLEX_OFFLINE_LIBMPV_DEST = $dest
    Push-Location $root
    try {
        cargo test --bin plex-offline player::install::tests::fetch_libmpv_for_dev -- --ignored --nocapture
        if ($LASTEXITCODE -ne 0) { throw "libmpv download failed (exit $LASTEXITCODE)" }
    } finally {
        Pop-Location
        Remove-Item Env:PLEX_OFFLINE_LIBMPV_DEST -ErrorAction SilentlyContinue
    }
    $dll = Join-Path $dest 'libmpv-2.dll'
}

foreach ($t in $targets) {
    New-Item -ItemType Directory -Force $t | Out-Null
    $to = Join-Path $t 'libmpv-2.dll'
    if ((Resolve-Path $dll).Path -ne $to) {
        Copy-Item $dll $to -Force
    }
    Write-Host "libmpv-2.dll -> $to"
}
