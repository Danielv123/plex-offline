# Plex Offline

Plex Offline downloads your Plex shows and movies for offline playback on Windows and [Android](#android). Your watch history stays in sync with Plex in both directions.

On Windows it's one portable `plex-offline.exe`, plus `libmpv-2.dll` for the player. Nothing needs installing.

The [Samsung S95C prototype](tizen/README.md) and [Android app](#youtube-on-android) have native YouTube feeds, in-app playback and offline viewing. The 0.4 development line adds a shared Rust InnerTube client for discovery and experimental account history. You can also sync Plex Offline bookmarks across devices and add completed videos to a private YouTube playlist. Day-to-day use needs no computer at home. The TizenForge build still needs a physical S95C test.

## Windows features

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

## Getting started on Windows

1. Download `plex-offline-windows-x64.zip` from the [latest release](https://github.com/Danielv123/plex-offline/releases/latest), unzip it anywhere and run `plex-offline.exe`. A tray icon appears and the UI opens in your browser.
2. Sign in, either with a PIN at plex.tv or with your username and password.
3. In **Library**, click *Keep my Continue Watching downloaded*, or go to **Browse**, open a show and pick *Keep next N downloaded*.
4. Play from **Library**. Progress syncs to Plex automatically.

Open the UI again by clicking the tray icon. Right-click the tray icon for pause/resume all, sync now, open the media folder, and quit.

### Updates

Open **Settings → App updates** to check [GitHub Releases](https://github.com/Danielv123/plex-offline/releases/latest). The page checks for stable releases on first use and after an hour. **Check for updates** refreshes it immediately.

On Android and Windows, choose **Update to prerelease** to look for a newer test build for your device. Review the tag and download size before confirming. This is a one-time choice. Normal checks continue to offer stable releases. A release with the same or a lower app version cannot replace your installation. Both paths verify the package and checksum, share the download bandwidth limit and respect Wi-Fi only. You can cancel a download in progress.

- **Windows:** downloads the new `plex-offline.exe`, checks its SHA-256 against the release's `SHA256SUMS`, swaps it in next to the old one and restarts. The UI opens in a new browser tab. The folder must be writable; otherwise download the zip by hand. `libmpv-2.dll` is kept.
- **Android** downloads the APK for the phone's CPU and checks the file, package ID, version and release signing certificate. Confirm in Android's installer. If asked, allow installs from Plex Offline and try again. A verified APK can be reused. Your settings and downloads stay in place.
- **Android Preview** offers **Install regular app** or **Update regular app** with a separate confirmation. The GitHub APK uses `app.plexoffline`. Preview keeps its own downloads, bookmarks and sign-in under `app.plexoffline.preview`. To update Preview in place, use a matching Preview APK signed with the original key.
- **Samsung S95C** can [save the verified installer kit to USB](tizen/README.md#app-updates). Finish on a Linux laptop with the same TizenForge author certificate. The TV also displays a QR code for the release page.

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

## Building for Windows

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

`.github/workflows/build.yml` runs on pushes to `master` that change more than Markdown, or by hand from the Actions tab.

1. **Windows** runs Rust and JavaScript tests and packages the app.
2. **Android** builds signed release APKs for arm64 and x86_64, runs unit tests and checks the signer and version.
3. **Samsung** runs the ARM tests, builds the unsigned TPK and verifies the video runtime and offline S95C installation kit.
4. **Release** publishes the six packages, `SHA256SUMS` and the commit messages since the previous release on `master`. A manual run on another branch produces the same test artifacts, including signed APKs, and leaves the latest release unchanged.

`tools/ci-version.py` stamps the same version into all three Cargo manifests, their lockfiles and the Tauri configuration. Run 42 on the 0.3 line produces `v0.3.42`. Run 1000 rolls over to `v0.4.0` so Android's version code keeps increasing.

Android signing uses the repository secrets `ANDROID_KEYSTORE_B64` (base64 of `android\keystore\plex-offline-release.jks`), `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS` and `ANDROID_KEY_PASSWORD`. The public signing certificate fingerprint in `AppUpdate.kt` matches the published APKs. A newly generated local key cannot update a GitHub installation. Samsung signing happens on the installer laptop. Keep its certificates private.

## Android

The same core runs in an Android app (Tauri 2, in `android/`, package `app.plexoffline`, Android 8 or newer). It shows the same UI. Downloads go to `Android/data/app.plexoffline/files/media`, which needs no storage permission.

- **Background downloads.** Downloads keep running when the app is in the background or the screen is off, with a progress notification such as "Downloading 2 of 5 · 1.2 MB/s". Android 14 and newer use a user-initiated data transfer job; older versions use a foreground service.
- **Wi-Fi only.** By default the app downloads only on unmetered networks (Settings → *Download on Wi-Fi only*). On mobile data, queued downloads show "Waiting for Wi-Fi" and continue when Wi-Fi is back.
- **Sign-in.** The PIN sign-in opens plex.tv in your browser.
- **Built-in player (Media3/ExoPlayer).** Plays downloads, or streams anything that isn't downloaded. It resumes where you left off, reports progress and "watched" like the desktop player, and auto-plays the next episode. It picks audio and subtitles by your preferred languages and shows downloaded subtitle files (SRT, VTT, ASS/SSA) as well as the ones inside the video. Use the buttons to switch audio and subtitle tracks or turn subtitles off. Double-tap left or right to skip 10 s. Leaving the app shows the video in picture-in-picture; otherwise playback pauses. Hardware decoding is used first, with software decoders as fallback. AC-3, E-AC-3, DTS and TrueHD audio is decoded by a bundled FFmpeg audio decoder (Jellyfin's prebuilt Media3 extension, GPL-3.0; build with `-Pplexoffline.ffmpegAudio=false` to leave it out).

### YouTube on Android

Open **YouTube** in the header or long-press the app icon and choose **YouTube** on a supported launcher. No Plex login is needed. Android can offer the app for individual YouTube links. If available, choose the domains under **App info → Open by default**. A link opens video options. **Share → Plex Offline** still opens the download form.

#### Live feeds without Google Cloud

1. Open **YouTube → Live feeds → Open YouTube**. Complete Google's sign-in inside the built-in browser. Its profile is separate from Chrome and the official YouTube app.
2. Check that YouTube shows your own videos, then tap **Use live feeds**. If Google returns to a different page, tap **Open Subscriptions**. If you have no subscriptions, close the reader and start from **History** or **Picks** instead. Use **Sign in** if YouTube asks you to reconnect.
3. Open **Subscriptions**, **Home** or **History**. The selected YouTube page opens in the foreground. Once video cards load, the app returns to its native list in YouTube's order. Tap **Refresh** to check again. Within 90 seconds, switching back to a tab reuses the list. To include more videos, tap the video count, scroll the page and tap **Show … videos**. The reader handles up to 120 distinct videos per page.
4. Tap a card to play or **⋮** to choose a player or save an eligible video. **On device** returns to local follows, Picks and device history. **Live feeds** switches back. **Account → Clear YouTube browser data…** clears the built-in profile and live lists. Local bookmarks and saved videos remain.

The reader uses the video links, titles, channel labels, durations and progress bars displayed on those three pages. It keeps the lists in memory while the hub is open. It does not verify which account YouTube selected. Google may decline sign-in, a page may be empty, or a YouTube layout change may prevent reading a list. Closing a failed refresh keeps the previous list marked **Cached** if one is available.

To check a connection, open each tab and compare its first few cards with your YouTube account. **Settings → Copy diagnostics** includes a **YouTube native feeds** line with each tab's last result and card count for this app session. It omits video IDs, titles and account details. **YouTube API connected** refers only to the optional Google API setup below.

For playback with your YouTube account, choose **Account → Online player → YouTube web**. With live feeds connected, this uses the built-in browser profile. A single card's **⋮ → Resume on YouTube web** sends the video ID and whole seconds. YouTube manages its own history there. A displayed progress bar gives an approximate resume time. An exact local bookmark or reset takes priority. Native downloads and playback receive no browser credentials or Premium access. Offline plays stay local unless you separately set up a sync option below.

**Account → Other browser…** opens a separate browser profile. In a supported Custom Tab use **⋮ → Open in Plex Offline** on a video page to open its Stream and Download form. Ordinary browser sharing works too. Signing into that browser does not connect live feeds.

#### On-device library

Search for a public video and tap **⋮** for **Related videos**, **More from** or **Follow**. Search, related videos and public channel pages use the shared Rust client without a Google account. For your own channels, choose **Account → Import subscriptions… → Takeout** and export the subscriptions from [YouTube and YouTube Music](https://takeout.google.com/settings/takeout/custom/youtube). Choose JSON for history if you want to import views too.

- **Subscriptions** refreshes uploads from locally followed or imported channels. With optional API sync it shows available account results in YouTube order first. **Channels** filters the list. The app caches up to 8 MiB of thumbnails and checks up to three public channel feeds at a time.
- **Picks** ranks uploads, public search results and popular videos using local history. It skips viewed and in-progress videos. With optional API sync, **Home** appears when YouTube returns recommendations.
- **Watch later** and **Liked videos** are available under **Account → Other browser…**. Native tabs appear after connecting a channel through API sync. They refresh when opened. Swipe across the tab row on a narrow screen. The app opens cached results first. **Refresh** requests up to three pages of an API feed, with a limit of 200 videos. A failed refresh keeps the last successful copy for up to 30 days.
- **Continue** resumes unfinished videos. **History** shows the most recent 500 entries. Use **⋮** to mark watched, mark unwatched or reset a position. A saved copy takes priority when you tap a card.
- **Account → Import subscriptions… → Choose file** accepts a Takeout ZIP or `subscriptions.csv`. Import up to 5,000 channels in a 2 MiB CSV. Repeating the import adds missing channels. Local follows stay on this device and leave your Google subscriptions unchanged.
- **Account → Import watch history…** accepts a Takeout ZIP or `watch-history.json` up to 128 MiB. The last 500 distinct views help rank recommendations locally. A **Viewed on YouTube** entry has a date but no reliable completion or position. Importing preserves existing bookmarks and sends no watch events.

The two imports are independent. You can select the same ZIP twice. For large archives or localized filenames, extract and choose the individual CSV or JSON file. Keep exports private.

#### Playback and downloads

Tap a card to play, or use **⋮** for player choices. **Stream in player** asks InnerTube for a compatible public MP4, then tries yt-dlp if needed. Media3 can play separate H.264 video and AAC audio tracks together. On a 3 Mbit/s connection, try **Video quality → 360p** first. This setting also applies to downloads. Stream quality tops out at 1080p. If lookup is slow, you can switch to the official embedded player.

**YouTube player** opens the official [IFrame player](https://developers.google.com/youtube/iframe_api_reference) inside Plex Offline. Entries available only through the YouTube Data API use that path. Embedding depends on YouTube, the creator and WebView support. Google API authorization and the embedded player's sign-in are separate.

- **Open in YouTube** and **Premium downloads** hand off to the official app, with a browser fallback. Use the Google account with Premium there. Some versions open YouTube's home screen instead of the downloads page. [Premium files](https://support.google.com/youtube/answer/11977233?hl=en) remain in YouTube.
- **Download…** opens **Saved** with the link filled in. You can also use **Share → Plex Offline** on a single video. Choose 360p, 720p (default), 1080p or Best available and confirm **Download**. Use the independent [yt-dlp](https://github.com/yt-dlp/yt-dlp) resolver only for public videos you are authorized to access this way. It receives no login cookies or API grants. Live, protected and sign-in-only streams are unsupported. Some public videos may also be unavailable.
- **On this device** shows progress, rate and time remaining for the current video or audio stream. Android schedules one transfer at a time through WorkManager. Pause, resume or retry an interrupted job. Playback becomes available after the download and any merge finish. Saved files and resume points stay separate from Plex history.
- The queue respects the app's Wi-Fi-only setting and bandwidth limit. Plex and yt-dlp each apply that limit independently. Pause one queue if both together saturate a slow line. Keep enough space for separate video and audio streams and the merged file. The storage check reserves at least 512 MiB or the configured minimum, whichever is larger.
- **Export** copies a saved file through Android's system file picker. For the TV, choose a folder named `Plex Videos` at the top level of a USB drive and keep the suggested filename. Follow the [TV guide](tizen/README.md#videos-from-android). Removing the app deletes its private library. Exported copies remain.

#### Optional Google API sync

Only follow these steps for the separate API library, device sync or playback reporting. Live feeds and Takeout imports work without this setup. Open **YouTube → Account → Advanced API sync… → Google setup**. Google Play services can show the account picker before it checks the app's OAuth registration.

1. Create or select one [Google Cloud project](https://console.cloud.google.com/). Enable [YouTube Data API v3](https://console.cloud.google.com/apis/library/youtube.googleapis.com). Enable Google Drive API only if you want device sync. Configure Google Auth Platform and add your account under [Audience → Test users](https://console.cloud.google.com/auth/audience) if the project is in testing. Testing grants can expire after seven days. Use the same project for [the TV client](tizen/README.md#connect-a-youtube-account).
2. Create an [Android OAuth client](https://console.cloud.google.com/auth/clients). Copy the package name and certificate SHA-1 from **Google setup**. The GitHub release uses `app.plexoffline` and `42:52:13:E2:8E:02:D5:FF:D0:01:42:DE:15:ED:6D:E1:75:03:17:19`. Preview uses `app.plexoffline.preview` and a different certificate. Google Play services looks up the client automatically. No client secret, config file or rebuild is needed on the phone.
3. Select **YouTube → Account → Advanced API sync… → Connect API** and grant `youtube.readonly` to refresh subscription membership. Both devices must use the same YouTube channel for sync. Local follows and Takeout imports stay separate.
4. To exchange positions, choose **Account → Sync with TV…** and allow `drive.appdata`. Then enable **Sync with Android…** on the TV. The [private Drive app folder](https://developers.google.com/workspace/drive/api/guides/appdata) holds up to 500 recent changes per installation, including video ID, title, position, duration, completion, timestamp and device ID. Only new plays and manual changes after opt-in are sent. A newer change wins, even when you replay from an earlier point. Keep both clocks accurate.
5. To see future completions in YouTube, separately enable **Account → Sync finished videos…**. This requires Google's broader `youtube` permission. The app creates or reuses **Plex Offline · Watched**, checks ownership and privacy, and checks for a previous insertion before retrying. Only videos actually finished on a device with playlist sync on are queued. Imported views, manual marks and remote bookmarks never populate the playlist.

If Google returns without connecting, check that the selected account has a YouTube channel and that the OAuth client, test user and YouTube API are in the same project. Then retry **Connect API**. **Copy diagnostics** reports API connection and authorization separately from browser launch, stream and player results. These entries omit account details and media URLs.

Offline changes survive restarts. Android schedules retries with WorkManager using your Wi-Fi-only preference and checks periodically while sync is enabled. Use **Sync now** or **Sync watched playlist** to check immediately. If needed, reconnect the same account to keep pending work.

**Turn off device sync** and **Turn off playlist sync** each discard their own pending changes. **Clear device history** removes imported views, search results and local bookmarks and turns off device sync and YouTube history sharing. **Disconnect** removes API account feeds, remote progress and pending reports. Local follows, imported views, saved videos and browser sign-in remain. Remove the grant under [Google Account connections](https://myaccount.google.com/connections). Previously stored Drive data and playlist entries remain until removed through Google.

#### YouTube history through InnerTube

These features use an undocumented interface. YouTube can reject the app's OAuth grant, return a different layout or ignore a progress report. Public discovery works without sign-in. Signed-in feeds and history require a live account test. Premium does not grant additional API permissions.

1. Choose **Account → Show YouTube history…** to cache recent views and available resume points. A percentage marker gives an approximate position. An existing Plex Offline bookmark or explicit reset takes priority.
2. Optionally choose **Share playback with YouTube…** and approve Google's broader `youtube` permission. Only future viewing in the native player is eligible. This can affect your account history and recommendations. Manual marks, Takeout imports, embedded playback and Drive updates never queue a report.
3. Play part of an authorized saved video offline. Reopen the app after reconnecting, then tap **Account → YouTube history**. **Pending** means a report is still queued. **Unconfirmed** means YouTube accepted the HTTP request. **Matched** means a later history read showed a corresponding position or completion. Verify the result in YouTube. If the account endpoint is unavailable, device sync through Drive still works independently.

The app queues the latest playback interval per video for up to 500 videos and discards reports older than 30 days at sync. **Stop sharing playback…** clears pending reports. **Hide YouTube history…** also removes cached YouTube views and resume markers. Neither deletes history on Google. Review the [API policies](https://developers.google.com/youtube/terms/developer-policies) and [YouTube terms](https://www.youtube.com/t/terms) before use or distribution.

#### Android video runtime

The built-in browser uses [Mozilla GeckoView](https://mozilla.github.io/geckoview/) under the [Mozilla Public License 2.0](https://www.mozilla.org/MPL/2.0/). The [notice and source links](android/gen/android/app/src/main/assets/licenses/geckoview/NOTICE) ship in the APK. Update the dependency, license notice and extension version together when changing the reader engine or scripts.

The Android build includes [youtubedl-android](https://github.com/yausername/youtubedl-android) and its FFmpeg package, version 0.18.1. Gradle fetches a [pinned yt-dlp release](https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12) and checks its SHA-256 before packaging. Update the version and checksum together in `android/gen/android/app/build.gradle.kts`. The app does not self-update yt-dlp.

The FFmpeg package contains WebP libraries built with 4 KiB alignment. For arm64 and x86_64, `FfmpegRuntimeTask` rebuilds them from checksum-verified [libwebp 1.6.0](https://chromium.googlesource.com/webm/libwebp/+/refs/tags/v1.6.0) with 16 KiB alignment. Set `NDK_HOME` to an Android NDK with flexible page size support (tested with r29). These libraries are separate from the optional Media3 FFmpeg audio extension. Review GPL and corresponding source obligations before distributing builds.

### Building the APK

The build needs JDK 17, Android SDK platforms 36 and 37.2, build-tools, the NDK, the Rust Android targets and the Tauri CLI 2. It does not need Node.js.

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

To try a development build alongside an existing release without replacing its data, run this from the repository root.

```powershell
powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Target aarch64 -Preview
```

**Plex Offline Preview** is a debug APK with the separate ID `app.plexoffline.preview` and its own app-private storage. The file is `android\target\apk\plex-offline-aarch64-preview.apk`. Do not uninstall the regular app to install Preview. Normal debug and release builds still use `app.plexoffline`.

For a regular debug build, the universal APK at `android\gen\android\app\build\outputs\apk\universal\debug\app-universal-debug.apk` holds only the ABIs of that build. To install and start it:

```powershell
adb install -r android\gen\android\app\build\outputs\apk\universal\debug\app-universal-debug.apk
adb shell am start -n app.plexoffline/.MainActivity
adb logcat -s PlexOffline        # app log (also written to the log files in the app's data folder)
```

Release builds (`-Release`) produce signed, stripped APKs per ABI (`plex-offline-arm64-v8a-release.apk` for phones, `plex-offline-x86_64-release.apk` for emulators; add `-Aab` for a Play bundle). The first release build creates a signing key in `android\keystore\` (`plex-offline-release.jks` plus `keystore.properties` with its random password; both git-ignored). **Back that folder up**: Android only installs an update over an app signed with the same key, so losing it means users must uninstall (and lose their downloads) to get a new version. A release build can't be installed over a debug build (different keys): uninstall the debug build first.

While the app is closed it keeps content fresh on its own: a periodic background job (every 2 h by default, on Wi-Fi when "Wi-Fi only" is on, optionally only while charging) syncs watch state, applies your rules and downloads in short bursts. Exempting the app from battery optimization (Settings → "Battery settings…", or Android's app battery usage set to "Unrestricted") lets downloads run at full speed in the background on Android 12+.

### Android video tests

After building an arm64 or x86_64 APK, run `python tools/android-verify-video.py <path-to-apk>` from the checkout root. CI runs this on the optimized APKs. It compares the packaged yt-dlp file with Gradle's verified download, checks for the worker and downloader code after shrinking, and checks 16 KiB alignment inside the Python and FFmpeg archives as well as the top-level libraries.

Build the x86_64 Preview first so Tauri prepares its native library. With a dedicated x86_64 emulator running, use the following PowerShell commands from the checkout root. The connected tests install and remove test packages on the emulator.

```powershell
powershell -ExecutionPolicy Bypass -File tools\android-build.ps1 -Target x86_64 -Preview
cd android\gen\android
$env:PLEX_OFFLINE_PREVIEW = "1"
.\gradlew.bat :app:testUniversalDebugUnitTest :app:connectedUniversalDebugAndroidTest -x :app:rustBuildUniversalDebug -PabiList=x86_64 -ParchList=x86_64 -PtargetList=x86_64
Remove-Item Env:PLEX_OFFLINE_PREVIEW
```

The default tests use local fixtures to check imports, authorization scopes, bookmarks, resolver selection, Media3 playback with separate tracks, resumable HTTP transfers, QuickJS and FFmpeg merging. Add `-Pandroid.testInstrumentationRunnerArguments.publicLookup=true` for an optional public search, thumbnail and metadata lookup without playing a YouTube stream. For a 16 KiB emulator, add `-Pandroid.testInstrumentationRunnerArguments.requirePageSize=16384` to verify the actual page size.

Run `cargo test --locked --lib --features youtube youtube` for shared mock API, consent, replay and offline conflict tests. Run `cargo test --locked --lib --features youtube public_web_protocol -- --ignored --nocapture` for a live metadata check that uses no account and fetches no media. It prints the player status even if playback is unavailable. Run `node --test tools/youtube-player.test.mjs tools/youtube-reader.test.mjs` for embedded player controls, the reader's page scope and refresh behavior without contacting YouTube. Recreate equivalent assets with FFmpeg in `android/gen/android/app/src/androidTest/assets`.

```sh
ffmpeg -f lavfi -i testsrc=size=192x108:rate=10 -t 15 -an -c:v libx264 -pix_fmt yuv420p pattern.mp4
ffmpeg -f lavfi -i anullsrc=r=44100:cl=mono -t 15 -vn -c:a aac -b:a 32k silence.m4a
```
