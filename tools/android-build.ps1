# Build the Android app (debug APKs) and optionally install it on a device/emulator.
#
#   powershell -ExecutionPolicy Bypass -File tools\android-build.ps1                  # x86_64 (emulator)
#   powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Target aarch64  # phones
#   powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Target x86_64 -Install
#   powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Target aarch64,x86_64 -Release
#
# Needs: JDK 17, Android SDK (platform 36, build-tools) + NDK, Rust android targets, tauri-cli 2.
# Defaults below match the dev machine; override with the usual environment variables.
param(
    [string[]]$Target = @("x86_64"),
    [switch]$Release,
    [switch]$Install,
    [string]$Device = "",
    [string]$JavaHome = ""
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

# Gradle needs a full JDK (javac), 17 or 21. A global JAVA_HOME often points at a JRE or a newer
# JDK, so use -JavaHome, else the first JDK 17/21 found, else JAVA_HOME if it has javac.
function Test-Jdk([string]$dir) { $dir -and (Test-Path (Join-Path $dir "bin\javac.exe")) }
$jdks = @()
if ($JavaHome) { $jdks += $JavaHome }
foreach ($pattern in @("C:\Program Files\Microsoft\jdk-17*", "C:\Program Files\Eclipse Adoptium\jdk-17*",
                       "C:\Program Files\Microsoft\jdk-21*", "C:\Program Files\Eclipse Adoptium\jdk-21*",
                       "C:\Program Files\Android\Android Studio\jbr")) {
    $jdks += @(Get-Item $pattern -ErrorAction SilentlyContinue | Sort-Object Name -Descending | ForEach-Object { $_.FullName })
}
if ($env:JAVA_HOME) { $jdks += $env:JAVA_HOME }
$jdk = $jdks | Where-Object { Test-Jdk $_ } | Select-Object -First 1
if (-not $jdk) { throw "No JDK 17/21 found; pass -JavaHome <jdk dir>" }
$env:JAVA_HOME = $jdk
if (-not $env:ANDROID_HOME) { $env:ANDROID_HOME = Join-Path $env:LOCALAPPDATA "Android\Sdk" }
if (-not $env:NDK_HOME) {
    $ndk = Get-ChildItem (Join-Path $env:ANDROID_HOME "ndk") -Directory | Sort-Object Name | Select-Object -Last 1
    if (-not $ndk) { throw "No NDK under $env:ANDROID_HOME\ndk; set NDK_HOME" }
    $env:NDK_HOME = $ndk.FullName
}
Write-Host "JAVA_HOME=$env:JAVA_HOME"
Write-Host "ANDROID_HOME=$env:ANDROID_HOME"
Write-Host "NDK_HOME=$env:NDK_HOME"

$tauriArgs = @("tauri", "android", "build", "--apk")
if (-not $Release) { $tauriArgs += "--debug" }
foreach ($t in $Target) { $tauriArgs += @("--target", $t) }

Push-Location (Join-Path $root "android")
try {
    & cargo @tauriArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo tauri android build failed ($LASTEXITCODE)" }
} finally {
    Pop-Location
}

$profile = if ($Release) { "release" } else { "debug" }
# Tauri always writes app-universal-<profile>[-unsigned].apk; keep a copy named after the ABIs
# so builds for different targets do not overwrite each other.
$built = Get-ChildItem (Join-Path $root "android\gen\android\app\build\outputs\apk\universal\$profile") -Filter "*.apk" |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $built) { throw "no APK found for $profile" }
$outDir = Join-Path $root "android\target\apk"
New-Item -ItemType Directory -Force $outDir | Out-Null
$apk = Join-Path $outDir ("plex-offline-" + ($Target -join "+") + "-$profile.apk")
Copy-Item $built.FullName $apk -Force
Write-Host ""
Write-Host "APK: $apk"

if ($Install) {
    $adb = Join-Path $env:ANDROID_HOME "platform-tools\adb.exe"
    $dev = @()
    if ($Device) { $dev = @("-s", $Device) }
    & $adb @dev install -r $apk
    if ($LASTEXITCODE -ne 0) { throw "adb install failed" }
    & $adb @dev shell am start -n app.plexoffline/.MainActivity
}
