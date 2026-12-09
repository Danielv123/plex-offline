# Plex Offline

Plex Offline keeps your Plex shows and movies downloaded on a Windows PC and plays them with a built-in player. Your watch history stays in sync with Plex in both directions.

It's one portable `plex-offline.exe`, plus `libmpv-2.dll` for the player. Nothing needs installing.

## What it does

- **Downloads that finish.** Every download resumes from the exact byte it reached. That holds through dropped Wi-Fi, sleep, crashes and pulling the power cord.
  - Data is flushed to disk every few seconds.
  - The app checks the server's file has not changed before it resumes.
  - Failed downloads are retried forever, with backoff.
- **Fast downloads on slow links.** The app measures the real speed of every route to your server and uses the fastest one: local, remote or the Plex relay. It downloads each file over several connections at once. It never assumes the "local" address is best.
- **Episodes in order.** "Keep next N unwatched downloaded" rules always fetch the next unwatched episodes, in order. The download queue runs in that order too, so S01E03 never arrives before S01E02.
- **Subtitles that work offline.**
  - Subtitle files on your server are downloaded with each episode.
  - Missing languages are searched through your Plex server and, if you add an API key, through OpenSubtitles.com.
  - Searches queue up and retry whenever you have any connection, including for episodes downloaded long ago.
  - Automatic picks are conservative. The episode numbers must match, and the subtitle's length must fit the episode. Uncertain matches wait for you to pick one.
  - Your server's subtitle selection is put back afterwards.
- **Watch history synced with Plex.**
  - Progress and "watched" are saved locally while you're offline and pushed to Plex when you're back online.
  - Changes made on other Plex apps are pulled in.
  - Conflicts are settled by whichever change is newer.
- **Built-in player (mpv).** Hardware decoding, all subtitle formats, your preferred audio and subtitle languages, resume where you left off, and auto-play of the next episode. It can also stream anything that isn't downloaded.
- **Play while downloading.** Queued and downloading items have a Play button. Each byte is still fetched only once, and the file is saved for offline use as usual.
  - The button says how soon it plays smoothly ("Ready to play smoothly in ~3 min"), from the measured speed and the file's bitrate. You can start right away; if playback catches up with the download, the player waits for data and never fails.
  - While you watch, that download goes first: it fetches just ahead of where you are, then onward from there, then the rest. Seeking moves it to the new position. Pausing builds up buffer, because the download keeps going at full speed.
  - The player and the now-playing bar show how much is buffered ahead, and why the download is stuck (low disk space, waiting for Wi-Fi). On mobile data with "Wi-Fi only" on, the app asks once whether to download the rest over mobile data while you watch (default no).
  - It works the same after a restart, on Windows and on Android. Watched-file cleanup waits until you stop playing. If the file changes on the server, playback stops with a message and the download starts over.
- **Safe with your files and your server.** The app never overwrites a file it didn't create. It never deletes another item's file. It never attaches a wrong subtitle to your Plex server. It tracks any change it makes on the server and undoes it, retrying until the undo is confirmed.
- **Works offline and on flaky links.** If the media drive (a NAS or USB disk) isn't connected yet at startup, the app waits for it instead of treating your files as deleted. Temporary server errors are retried with backoff. While you browse the UI, downloads briefly give it some bandwidth.
- **Tray app with a web UI.** You can:
  - browse your servers;
  - manage the download queue (reorder, pause, retry);
  - set up rules;
  - see the offline library with Continue Watching and Up Next;
  - handle subtitles per episode;
  - change settings.

  It also shows a notification when a download finishes, and keeps the PC from sleeping while downloads run.

## Getting started

1. Download `plex-offline-windows-x64.zip` from the [latest release](https://github.com/Danielv123/plex-offline/releases/latest), unzip it anywhere and run `plex-offline.exe`. A tray icon appears and the UI opens in your browser.
2. Sign in, either with a PIN at plex.tv or with your username and password.
3. In **Library**, click *Keep my Continue Watching downloaded*, or go to **Browse**, open a show and pick *Keep next N downloaded*.
4. Play from **Library**. Progress syncs to Plex automatically.

Open the UI again by clicking the tray icon. Right-click the tray icon for pause/resume all, sync now, open the media folder, and quit.

### Updates

Every push to `master` is built by GitHub Actions and published as a [release](https://github.com/Danielv123/plex-offline/releases) (version `0.1.<build number>`). **Settings → App updates** shows whether a newer build exists and installs it with *Update now*:

- **Windows:** downloads the new `plex-offline.exe`, checks its SHA-256 against the release's `SHA256SUMS`, swaps it in next to the old one and restarts. The UI opens in a new browser tab. The folder must be writable; otherwise download the zip by hand. `libmpv-2.dll` is kept.
- **Android:** downloads the APK for the phone's CPU, checks it the same way and opens the Android installer. The first time, Android asks you to allow installs from Plex Offline. Downloads and settings are kept.

### Security

The UI and its API listen only on 127.0.0.1, and each run of the app has its own secret. The tray icon opens the UI through a one-time link (valid for 60 seconds) that logs your browser in until the browser is closed. Other programs on the PC, including programs of other Windows users, and web sites cannot use the API. Opening the plain address (for example an old bookmark) shows a page asking you to open Plex Offline from its tray icon. Starting the exe again while it runs also opens the UI. On Android, other apps cannot use the API either.

### Portable mode

If a folder named `data` (or a file named `portable.txt`) sits next to the exe, all settings, the database, the cache and logs are stored there. Otherwise they live in `%LOCALAPPDATA%\PlexOffline`. The default media folder is `Videos\Plex Offline`, or `data\media` in portable mode, and you can change it in Settings.

### Command line

| Flag | Meaning |
|---|---|
| `--headless` | No tray icon; runs until Ctrl+C. |
| `--data-dir <path>` | Use a specific data folder. |
| `--autostart` | Used by the "Start with Windows" entry. Starts without opening the browser. |
| `--wait-pid <pid>`, `--updated` | Used by the updater to restart into the new version. |

## Settings worth knowing

- **Simultaneous downloads** and **connections per download.** The defaults are 2 and 4. Raise the connections on high-latency links.
- **Bandwidth limit** in KiB/s. 0 means unlimited.
- **Minimum free disk space.** Downloads pause, and later resume, when free space drops below it.
- **Subtitle languages** and **audio languages**, in order of preference, e.g. `en, no`.
- **OpenSubtitles.com API key.** Optional; adds a second subtitle source.
- **Watched threshold.** Default 90%, the same as Plex.
- **Start with Windows**, **notifications**, and **keep the PC awake while downloading**.

The player's own settings can be tuned in `data\mpv\mpv.conf`.

## Building from source

The build needs Rust stable and Windows.

```powershell
cargo build --release
powershell -ExecutionPolicy Bypass -File tools\fetch-libmpv.ps1   # puts libmpv-2.dll next to the exes
powershell -ExecutionPolicy Bypass -File tools\package.ps1         # dist\PlexOffline + dist\PlexOffline.zip
cargo test                                                         # unit + mock-server tests
```

Live tests against a real Plex account are marked `#[ignore]`. They read credentials from `dev-secrets/plex.env`, which git ignores.

`tools\chaos\` holds an end-to-end reliability harness: a fake Plex server that injects faults, plus repeated hard kills of the real exe. See its README.

See `ARCHITECTURE.md` for the design.

### CI

`.github/workflows/build.yml` runs on every push to `master` (and by hand from the Actions tab):

1. **Windows:** `cargo test`, then `tools\package.ps1`.
2. **Android:** signed release APKs for arm64 and x86_64.
3. **Release:** publishes everything as release `v0.1.<run number>`, with `SHA256SUMS` and the commit messages since the previous release.

`tools/ci-version.py` stamps the version (the patch number must stay below 1000 because Android's versionCode is derived from it; bump the minor version in `Cargo.toml`, `android/Cargo.toml` and `android/tauri.conf.json` before that). Android signing uses the repository secrets `ANDROID_KEYSTORE_B64` (base64 of `android\keystore\plex-offline-release.jks`), `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS` and `ANDROID_KEY_PASSWORD`. They hold the same key as local release builds, so CI builds install as updates over them.

## Android

The same core runs in an Android app (Tauri 2, in `android/`, package `app.plexoffline`, Android 8 or newer). It shows the same UI. Downloads go to `Android/data/app.plexoffline/files/media`, which needs no storage permission.

- **Background downloads.** Downloads keep running when the app is in the background or the screen is off, with a progress notification such as "Downloading 2 of 5 · 1.2 MB/s". Android 14 and newer use a user-initiated data transfer job; older versions use a foreground service.
- **Wi-Fi only.** By default the app downloads only on unmetered networks (Settings → *Download on Wi-Fi only*). On mobile data, queued downloads show "Waiting for Wi-Fi" and continue when Wi-Fi is back.
- **Sign-in.** The PIN sign-in opens plex.tv in your browser.
- **Built-in player (Media3/ExoPlayer).** Plays downloads, or streams anything that isn't downloaded. It resumes where you left off, reports progress and "watched" like the desktop player, and auto-plays the next episode. It picks audio and subtitles by your preferred languages and shows downloaded subtitle files (SRT, VTT, ASS/SSA) as well as the ones inside the video. Use the buttons to switch audio and subtitle tracks or turn subtitles off. Double-tap left or right to skip 10 s. Leaving the app shows the video in picture-in-picture; otherwise playback pauses. Hardware decoding is used first, with software decoders as fallback. AC-3, E-AC-3, DTS and TrueHD audio is decoded by a bundled FFmpeg audio decoder (Jellyfin's prebuilt Media3 extension, GPL-3.0; build with `-Pplexoffline.ffmpegAudio=false` to leave it out).

### Building the APK

The build needs JDK 17, the Android SDK (platform 36, build-tools, NDK), the Rust Android targets and the Tauri CLI 2. It does not need Node.js.

```powershell
rustup target add aarch64-linux-android x86_64-linux-android armv7-linux-androideabi i686-linux-android
cargo install tauri-cli --version "^2"

$env:JAVA_HOME    = "C:\Program Files\Microsoft\jdk-17.0.14.7-hotspot"
$env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk"
$env:NDK_HOME     = "$env:ANDROID_HOME\ndk\29.0.14206865"
cd android
cargo tauri android build --debug --apk --target x86_64     # emulator
cargo tauri android build --debug --apk --target aarch64    # phones
cargo tauri android build --debug --apk --target aarch64 --target x86_64   # both in one APK
```

`tools\android-build.ps1` does the same: `powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Target aarch64,x86_64 [-Release] [-Install]`. It also copies the result to `android\target\apk\plex-offline-<targets>-<profile>.apk`, so builds for different targets don't overwrite each other.

`cargo tauri android build` always writes `android\gen\android\app\build\outputs\apk\universal\debug\app-universal-debug.apk`, which holds only the ABIs of that build. To install and start it:

```powershell
adb install -r android\gen\android\app\build\outputs\apk\universal\debug\app-universal-debug.apk
adb shell am start -n app.plexoffline/.MainActivity
adb logcat -s PlexOffline        # app log (also written to the log files in the app's data folder)
```

Release builds (`-Release`) produce signed, stripped APKs per ABI (`plex-offline-arm64-v8a-release.apk` for phones, `plex-offline-x86_64-release.apk` for emulators; add `-Aab` for a Play bundle). The first release build creates a signing key in `android\keystore\` (`plex-offline-release.jks` plus `keystore.properties` with its random password; both git-ignored). **Back that folder up**: Android only installs an update over an app signed with the same key, so losing it means users must uninstall (and lose their downloads) to get a new version. A release build can't be installed over a debug build (different keys): uninstall the debug build first.

While the app is closed it keeps content fresh on its own: a periodic background job (every 2 h by default, on Wi-Fi when "Wi-Fi only" is on, optionally only while charging) syncs watch state, applies your rules and downloads in short bursts. Exempting the app from battery optimization (Settings → "Battery settings…", or Android's app battery usage set to "Unrestricted") lets downloads run at full speed in the background on Android 12+.
