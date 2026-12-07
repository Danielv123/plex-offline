# Builds a portable release folder + zip: dist\PlexOffline\ (plex-offline.exe, libmpv-2.dll, README.md)
# Usage: powershell -ExecutionPolicy Bypass -File tools\package.ps1 [-Portable]
#   -Portable   also creates an empty data\ folder so all settings/db live next to the exe.
param([switch]$Portable)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

cargo build --release
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$dll = @("target\release\libmpv-2.dll", "target\libmpv\libmpv-2.dll", "target\debug\libmpv-2.dll") |
    Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $dll) {
    & "$PSScriptRoot\fetch-libmpv.ps1"
    $dll = "target\libmpv\libmpv-2.dll"
}

$dist = Join-Path $root "dist\PlexOffline"
if (Test-Path $dist) { Remove-Item -Recurse -Force $dist }
New-Item -ItemType Directory -Force $dist | Out-Null
Copy-Item "target\release\plex-offline.exe" $dist
Copy-Item $dll (Join-Path $dist "libmpv-2.dll")
Copy-Item "README.md" $dist
if ($Portable) { New-Item -ItemType Directory -Force (Join-Path $dist "data") | Out-Null }

$zip = Join-Path $root "dist\PlexOffline.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path $dist -DestinationPath $zip
Write-Host "Packaged: $dist"
Write-Host "Zip:      $zip"
