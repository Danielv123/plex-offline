# Build the Android app and optionally install it on a device/emulator.
#
#   powershell -ExecutionPolicy Bypass -File tools\android-build.ps1                  # debug, x86_64 (emulator)
#   powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Target aarch64  # debug, phones
#   powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Target aarch64 -Preview # separate test app
#   powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Target x86_64 -Install [-Device emulator-5556]
#   powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Release         # signed per-ABI APKs (arm64 + x86_64)
#   powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Release -Aab    # + an AAB for Play
#
# Output: android\target\apk\plex-offline-<abi or targets>-<debug|release>.apk (+ .aab).
#
# Release builds are signed with android\keystore\plex-offline-release.jks. It is created on the
# first release build with a random password stored next to it (keystore.properties); both are
# git-ignored. BACK THEM UP: an update only installs over an app signed with the same key.
#
# Needs: JDK 17/21, Android SDK (platforms 36 and 37.2, build-tools) + NDK, Rust android targets, tauri-cli 2.
param(
    [string[]]$Target = @(),
    [switch]$Preview,
    [switch]$Release,
    [switch]$Aab,
    [switch]$Install,
    [string]$Device = "",
    [string]$JavaHome = ""
)
$ErrorActionPreference = "Stop"
if ($Preview -and ($Release -or $Aab)) { throw "-Preview is only for debug APKs" }
$root = Split-Path -Parent $PSScriptRoot
if ($Target.Count -eq 0) { $Target = if ($Release) { @("aarch64", "x86_64") } else { @("x86_64") } }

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

# ------------------------------------------------------------------ release signing key
if ($Release) {
    $ksDir = Join-Path $root "android\keystore"
    $props = Join-Path $ksDir "keystore.properties"
    $jks = Join-Path $ksDir "plex-offline-release.jks"
    if (-not (Test-Path $props)) {
        New-Item -ItemType Directory -Force $ksDir | Out-Null
        if (Test-Path $jks) { throw "$jks exists but keystore.properties is missing (it holds the password)" }
        $chars = [char[]]"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789"
        $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
        $bytes = New-Object byte[] 32
        $rng.GetBytes($bytes)
        $pw = -join ($bytes | ForEach-Object { $chars[$_ % $chars.Length] })
        & (Join-Path $env:JAVA_HOME "bin\keytool.exe") -genkeypair -keystore $jks -storetype PKCS12 `
            -alias plexoffline -keyalg RSA -keysize 4096 -validity 10000 `
            -storepass $pw -keypass $pw -dname "CN=Plex Offline, O=Plex Offline" | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "keytool failed ($LASTEXITCODE)" }
        @(
            "# Release signing key for Plex Offline. Keep this file and plex-offline-release.jks safe",
            "# and backed up: losing them means updates can no longer be installed over the app.",
            "storeFile=plex-offline-release.jks",
            "storePassword=$pw",
            "keyAlias=plexoffline",
            "keyPassword=$pw"
        ) | Set-Content -Encoding ascii $props
        Write-Host ""
        Write-Warning "Created a new release signing key: $jks (password in $props)."
        Write-Warning "BACK UP the android\keystore folder. Without it, future versions cannot be installed as updates (users would have to uninstall and lose their downloads)."
        Write-Host ""
    } else {
        Write-Host "Signing with $jks"
    }
}

# ------------------------------------------------------------------ build
$tauriArgs = @("tauri", "android", "build", "--apk")
if ($Release) { $tauriArgs += "--split-per-abi" } else { $tauriArgs += "--debug" }
if ($Aab) { $tauriArgs += "--aab" }
foreach ($t in $Target) { $tauriArgs += @("--target", $t) }

$started = Get-Date
$oldPreview = $env:PLEX_OFFLINE_PREVIEW
Push-Location (Join-Path $root "android")
try {
    $env:PLEX_OFFLINE_PREVIEW = if ($Preview) { "1" } else { "0" }
    & cargo @tauriArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo tauri android build failed ($LASTEXITCODE)" }
} finally {
    $env:PLEX_OFFLINE_PREVIEW = $oldPreview
    Pop-Location
}

$profile = if ($Release) { "release" } else { "debug" }
$artifact = if ($Preview) { "preview" } else { $profile }
$outputs = Join-Path $root "android\gen\android\app\build\outputs"
$outDir = Join-Path $root "android\target\apk"
New-Item -ItemType Directory -Force $outDir | Out-Null
$abiOf = @{ "arm64" = "arm64-v8a"; "arm64-v8a" = "arm64-v8a"; "x86_64" = "x86_64"; "arm" = "armeabi-v7a"; "armeabi-v7a" = "armeabi-v7a"; "x86" = "x86" }

# Tauri writes app-<abi|universal>-<profile>[-unsigned].apk; copy them to stable names so builds
# for different targets/profiles don't overwrite each other.
$copied = @()
$fresh = Get-ChildItem (Join-Path $outputs "apk") -Recurse -Filter "*.apk" |
    Where-Object { $_.LastWriteTime -ge $started.AddSeconds(-5) -and $_.FullName -match "\\$profile\\" }
foreach ($f in $fresh) {
    if ($Preview) {
        $meta = Get-Content -LiteralPath (Join-Path $f.DirectoryName "output-metadata.json") -Raw | ConvertFrom-Json
        if ($meta.applicationId -ne "app.plexoffline.preview") { throw "Preview application ID was not applied" }
    }
    $flavor = Split-Path -Leaf (Split-Path -Parent (Split-Path -Parent $f.FullName))
    $name = if ($flavor -eq "universal") { ($Target -join "+") } elseif ($abiOf.ContainsKey($flavor)) { $abiOf[$flavor] } else { $flavor }
    $suffix = if ($f.Name -match "unsigned") { "-unsigned" } else { "" }
    $dest = Join-Path $outDir "plex-offline-$name-$artifact$suffix.apk"
    Copy-Item $f.FullName $dest -Force
    $copied += Get-Item $dest
}
if ($Aab) {
    Get-ChildItem (Join-Path $outputs "bundle") -Recurse -Filter "*.aab" |
        Where-Object { $_.LastWriteTime -ge $started.AddSeconds(-5) } | ForEach-Object {
            $dest = Join-Path $outDir "plex-offline-$profile.aab"
            Copy-Item $_.FullName $dest -Force
            $copied += Get-Item $dest
        }
}
if ($copied.Count -eq 0) { throw "no fresh APK found under $outputs" }
Write-Host ""
foreach ($c in $copied) { Write-Host ("{0,8:N1} MB  {1}" -f ($c.Length / 1MB), $c.FullName) }

if ($Install) {
    $adb = Join-Path $env:ANDROID_HOME "platform-tools\adb.exe"
    $dev = @()
    if ($Device) { $dev = @("-s", $Device) }
    $deviceAbi = (& $adb @dev shell getprop ro.product.cpu.abi).Trim()
    # Per-ABI release APKs are named after the ABI; a debug build has the one APK.
    $apk = $copied | Where-Object { $_.Name -like "*-$deviceAbi-*.apk" } | Select-Object -First 1
    if (-not $apk) { $apk = $copied | Where-Object { $_.Name -like "*.apk" } | Select-Object -First 1 }
    Write-Host "Installing $($apk.Name) on $deviceAbi"
    & $adb @dev install -r $apk.FullName
    if ($LASTEXITCODE -ne 0) { throw "adb install failed (a release build cannot replace a debug build: uninstall first)" }
    if ($Preview) { Write-Host "Installed Plex Offline Preview" }
    else { & $adb @dev shell am start -n app.plexoffline/.MainActivity }
}
