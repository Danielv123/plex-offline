# Plex Offline for Samsung TV

This prototype targets the 2023 Samsung S95C. The app runs as a 32-bit ARM Rust library with Slint, TizenForge's loader and the TV's own decoder. It works as a remote-controlled home screen with Home, Browse, Downloads, YouTube and Settings. You can browse uploads and recommendations, play or save authorized public videos and share resume points with Plex Offline on Android. Version 0.4 adds experimental InnerTube account feeds and history. No server at the house is required.

**Try a normal install first.** The S95C still needs a hardware check. TizenForge documents its tests on an [S90C with Tizen 7](https://github.com/TizenForge/tizenforge/blob/main/docs/compatibility.md). Firmware, developer certificates, USB access, the remote and supported media formats can differ.

## Before leaving for the house

- Bring a laptop running Linux (x86_64 or aarch64) for installation and updates. Use the same local network as the TV. Day-to-day use needs no PC at the house. The x86_64 CLI also starts in Ubuntu under WSL2. TV connectivity from WSL still needs testing.
- Extract `plex-offline-samsung-s95c.zip` onto the laptop. The kit includes `plex-offline-tv-unsigned.tpk` and a short, silent H.264 test pattern under `Plex Videos`. No Plex or Google account is needed for that test.
- Bring a USB drive with enough free space for original files plus at least 2 GiB of reserve. Prefer a compatible writable exFAT drive for large files. FAT32 has a 4 GiB per-file limit. Back up existing data before changing formats.
- For Plex downloads, make sure your existing Plex server is reachable remotely. The TV downloads from that server. You can watch completed files with the internet disconnected.
- For automatic subscription updates from your YouTube account, Android watch sync or a private playlist, prepare the optional [Google TV client file](#connect-a-youtube-account). For a local library, you can bring [Takeout exports](#import-from-google-takeout) or just follow channels on the TV.

### Prepare the installer

Run these commands in the extracted kit on an x86_64 Linux laptop. The full kit includes the [TizenForge 0.2.3 CLI and its licenses](https://github.com/TizenForge/tizenforge/releases/tag/v0.2.3). The first checksum covers every file listed in the kit. The second checks the installer against its upstream release. Stop if either check fails.

```sh
sha256sum -c SHA256SUMS
echo '73daa2b624233297cd3491858ff2fc09e28a393b0b5a0e3977a90bf563714ac6  linux-x86_64/tizenforge' | sha256sum -c -
chmod +x linux-x86_64/tizenforge
export PATH="$PWD/linux-x86_64:$PATH"
tizenforge --version
```

The `PATH` change lasts for this terminal session. Repeat it from the extracted folder if you open another terminal. On a USB drive that disallows running programs, copy the extracted kit to your Linux home directory first.

For a kit without the CLI, use the [Linux x86_64 download](https://github.com/TizenForge/tizenforge/releases/download/v0.2.3/tizenforge-x86_64-linux) and save it as `linux-x86_64/tizenforge`. On an ARM Linux laptop, download [the aarch64 CLI](https://github.com/TizenForge/tizenforge/releases/download/v0.2.3/tizenforge-aarch64-linux) before leaving, verify it against the [release checksums](https://github.com/TizenForge/tizenforge/releases/download/v0.2.3/SHA256SUMS) and follow [TizenForge's CLI instructions](https://github.com/TizenForge/tizenforge#getting-started). The laptop architecture has no effect on the TV package.

## Install

1. On the TV, open **Apps** and enter **1 2 3 4 5** with the remote. Set **Developer Mode** to **On**. Enter the laptop's LAN address as **Host PC IP**. With WSL2, use the Windows LAN address shown by `ipconfig`. Select **OK** and hold the remote's power button until the logo appears. See [TizenForge's setup instructions](https://github.com/TizenForge/tizenforge/blob/v0.2.3/docs/setup.md#before-you-start) if the menus differ.
2. Look up the TV's IP under **Network → Network Status → IP Settings**. Run `tizenforge check` on the laptop. Enter the TV's LAN address when prompted. The check installs, runs and removes a small probe. Read any warnings and stop if the result is unsupported.
3. From the folder containing the TPK, run the following command.

```sh
tizenforge run ./plex-offline-tv-unsigned.tpk
```

This installs and launches `app.plexoffline.tv`. It needs no root or Android runtime. TizenForge signs the TPK during installation. A successful check cannot confirm certificate acceptance. If the TV rejects the development certificate, use a [Samsung TV developer certificate for this TV](https://github.com/TizenForge/tizenforge/blob/main/docs/run.md#certificates) and point `TV_SIGN_DIR` at the private certificate folder on the laptop. Keep that folder out of the checkout. Use the same author certificate for updates.

Reopen the installed app from the TV or run `tizenforge run app.plexoffline.tv --installed`. The normal install leaves Samsung Home and startup unchanged.

## App updates

Open **Settings → App updates**. The TV checks [the latest stable GitHub release](https://github.com/Danielv123/plex-offline/releases/latest) when you open the page, at most once an hour unless you check manually. The QR code opens the same page on your phone. If the release has no Samsung kit, keep the installed version.

For a test build, select **Check for prereleases**. If a newer Samsung kit is available, review the tag and size and select **Save prerelease kit to USB**. The same verification and laptop installation steps apply. Automatic checks stay on stable releases.

1. Choose a drive under **Settings → USB storage**. When a newer kit is available, choose **Save update kit to USB**. The download shares the bandwidth limit. Allow about two minutes for 33 MB at 320 KiB/s. You can cancel from this page.
2. Wait for **saved to USB**. The TV checks the published size and SHA-256 before making the ZIP available in the drive's `Plex Offline TV` folder. The TV is still running the installed version. Stop playback, pause other transfers and exit Plex Offline before disconnecting USB.
3. Extract `v<version>-plex-offline-samsung-s95c.zip` to a fresh folder on a Linux laptop. Use the same installer laptop and author certificate used for the initial install. If you use `TV_SIGN_DIR`, set it to the same private folder. From the extracted folder, run the following command.

```sh
bash install-tv.sh
```

The script checks the kit, runs TizenForge and launches the updated app. Use `bash install-tv.sh --verify-only` to test the kit without contacting the TV. The full ZIP includes the x86_64 Linux CLI. On ARM Linux, put the matching TizenForge CLI on your PATH. The installer needs access to the TV on the local network. The ZIP already contains the entire update.

Check the installed version under **Settings → App updates** and reconnect the same USB drive. Keep the previous kit until you have verified playback. If signing fails, check the certificate and Developer Mode host IP. **Do not uninstall to update.** Uninstalling erases the TV's database, local bookmarks and drive pairing.

The [TizenForge System installation API](https://github.com/TizenForge/system/blob/main/docs/client.md) handles Android APKs. This native TV app ships as a TPK, so the laptop performs the signing and installation step. You can also download the kit directly to your laptop or use the standalone `plex-offline-tv-unsigned.tpk` with your existing CLI.

## First test on the S95C

1. Select **Settings → Test video runtime**. This checks the bundled Python, yt-dlp format selection, JavaScript engine, TLS roots and FFmpeg offline. It needs no Google sign-in or separate TV tools.
2. Copy the kit's `Plex Videos` folder to the top level of the USB drive. Plug it into the TV and open **YouTube → Saved videos → Refresh USB videos**. Choose **Offline test pattern → Play**. Check motion, pause, stop and resume. The clip is silent and excluded from sync.
3. Try **YouTube → Open video link** with a short public video you control. Choose **Stream in player**. Test playback, seeking and Back, then resume from **YouTube → Watch history**. Also try **Play in YouTube** to check the embedded player on this firmware. Use **Search YouTube** to find a channel you like. Open a result with **OK**, choose **Follow on this TV** and check **Subscriptions** after the feed refreshes.
4. Choose **Settings → USB storage** and select a writable drive. The app creates a new `Plex Offline TV` folder with a small installation marker. Leave both intact. An existing unknown folder will be refused. The app also refuses to move an existing queue to a different drive.
5. Choose **Save to USB** on the same video. Pause and resume it in **Downloads**. After it finishes, disconnect the network and play it from **YouTube → Saved videos**. Stop partway through, restart the app and verify the resume time.
6. Choose **YouTube → Open YouTube app** and sign in to Samsung's YouTube app with the account that has Premium. Check your account there. Reopen Plex Offline afterwards. **Settings → Samsung Home** launches Samsung's home screen.
7. For Plex, choose **Sign in to Plex**, scan the QR code with your phone and approve the login on Plex's site. Open **Browse**, refresh the servers if necessary, then pick a small episode or movie and select **Download**. Play the completed title from **Home** while offline. Restore the network and use **Settings → Sync with Plex** to check Plex watch history.
8. Try a large original, different audio tracks, subtitles and playback during download. The TV decoder determines the usable container, video, audio and subtitle formats. This build does no transcoding. Partial Plex playback uses a session-specific, loopback-only HTTP range server. A decoder may time out if it needs bytes the server has not delivered yet.

Pause transfers and stop playback before ejecting a drive. Reconnect the same drive to the same port. The queue and local bookmarks live in the app's internal database. **Disconnect Plex** clears local Plex credentials and pauses Plex transfers, keeping the local library and watch history. Reconnect to the same account to resume sync. This is a single-user library.

## Remote

| On the home screen | Action |
|---|---|
| Left | Focus the sidebar |
| Up / Down | Move selection |
| OK | Open or confirm |
| Right | Open the selected tab or subpage |
| Back | Return to the previous page, then Home, then the sidebar, then exit |

In the YouTube grid, use the arrows to move between the six visible cards. Left from the first column focuses the sidebar. **OK** opens the video details, where you can choose the player, follow a channel or edit progress. **Play** or **Play/Pause** starts the selected video directly. The app prefers a saved USB copy when available.

| During playback | Action |
|---|---|
| OK | Pause / resume |
| Left / Right | Back 10 seconds / forward 30 seconds |
| Up | Cycle audio tracks |
| Down | Toggle the selected downloaded sidecar subtitle |
| Back / Stop | Save position and close the player |

**Browse** includes search, Continue watching and your movie and TV sections. On a show, **Download next 3 unwatched** creates a rule. Watched files are kept. Change rules in **Settings → Automatic downloads**. **Home** lists local titles, with partially watched titles first. **Downloads** shows unfinished transfers and lets you pause, retry, prioritize or remove them. Removing a Plex download requires confirmation.

## Using a 3 Mbit/s connection

New TV installs start at **320 KiB/s** (about 2.62 Mbit/s) with one Plex transfer and two connections. At that speed, allow about 51 minutes for 1 GB or 4 hours 15 minutes for 5 GB. **Settings → Download limit** cycles through unlimited, 128, 256 and 320 KiB/s. Choose 256 KiB/s to leave more room for other traffic. The app keeps your choice across restarts and updates.

Plex transfers, native video streams and USB downloads share the limiter. Native YouTube downloads wait for active Plex transfers. Starting a native stream or the embedded player holds both download queues. The embedded player and Samsung app control their own streaming rate. On a slow link, start with 360p or save a higher-quality copy in advance. Native transfers retry temporary network failures after 15 seconds, one minute, five minutes and 15 minutes. After that, choose **Retry download**. A changed source requires removing the partial copy first.

When Plex reports a file size and a limit is set, **Download** shows the time for that title at the selected speed, rounded up to the next minute. Slowdowns and titles already in the queue can add time. During the transfer, **Downloads** uses the measured rate. For higher-bitrate media, wait for completion or check the estimate on the Play row.

**Downloads → Picture off…** or **Settings → Picture off…** optionally turns off the panel while the TV stays on. Confirm explicitly and press a direction key to wake it. Test this first on the specific firmware. The app leaves the sleep timer and energy-saving settings alone. Standby eventually stops networking, and Samsung may suspend the app when you switch to YouTube. Keep Plex Offline in the foreground for long transfers.

## YouTube on the TV

**Subscriptions** keeps YouTube's order when a signed-in feed is available and adds missing uploads from followed channels. Local follows, Takeout imports and public channel feeds also work without a Google account. Choose a creator on a video's detail page to see their recent uploads. **Follow on this TV** and **Unfollow on this TV** change the local list. Manage Google subscriptions in YouTube.

**YouTube Home** shows signed-in recommendations when YouTube returns them. **Recommended** appears when the app ranks videos locally using watch history, uploads, searches and popular videos. Local ranking skips viewed or unfinished videos. Connecting an account also adds **Watch later** and **Liked videos**. Open either list to refresh it.

Cached feeds open right away. The TV requests one page per account feed in the background. **Refresh videos** checks up to three pages per feed and refreshes local uploads in batches of up to 36 channels, three requests at a time. Account feeds keep up to 200 videos each for up to 30 days. The TV keeps up to 8 MiB of thumbnails. Playback offline needs a saved copy.

### Import from Google Takeout

Export **YouTube and YouTube Music** at [Google Takeout](https://takeout.google.com/). Select subscriptions or history, choosing JSON for history. Extract the files you want and put them at the top level of a USB drive. Open **YouTube** on the TV and confirm each import separately.

- **Import subscriptions…** reads `subscriptions.csv` up to 2 MiB and 5,000 channels. Repeating the import adds missing channels.
- **Import watch history…** reads `watch-history.json` up to 128 MiB. It uses the latest 500 distinct views for local history and recommendations. **Viewed on YouTube** has a date only. Takeout does not give a reliable resume time or completion. Existing Plex Offline positions take priority.

Keep the exports private. Importing leaves your Google account unchanged and sends no views to Drive or the playlist. You can remove the files from USB afterwards.

### Playback and downloads

**Search YouTube** uses the Rust InnerTube client for public videos and can fall back to yt-dlp. **Related videos** requests suggestions for the selected video. **Open video link** accepts a video URL or the 11-character ID. These work without an account. Press Back to cancel a lookup.

- **Stream in player** tries a compatible direct public MP4 from InnerTube, then yt-dlp if needed. The TV decoder reads a seekable H.264/AAC MP4 through a temporary loopback address. It can start before the file finishes downloading and needs no USB drive. A combined stream with audio is required, often available only at 360p. Some videos have no compatible stream. The app discards the temporary media URL when playback stops.
- **Save to USB** uses the selected drive. **Download quality** cycles through 360p, 720p and 1080p ceilings, with 720p as the default. Higher qualities can use separate audio and video tracks. The TV's bundled FFmpeg joins them without transcoding. Allow roughly twice the final file size in free space during this step, plus the reserve. Find completed items under **Saved videos**.
- **Play in YouTube** uses the [official IFrame player](https://developers.google.com/youtube/iframe_api_reference) inside Plex Offline. Some creators disable embedding. The TV browser may also block autoplay, embedded cookies or playback. Try OK to start, or use **Open in YouTube app**. The embedded player uses its own session. Signing into the Samsung app or connecting the Data API does not sign in this player.
- **Open in YouTube app** hands a watch URL to Samsung's YouTube app, including the local resume time if available. Firmware may ignore the link or timestamp. **Continue on phone** displays the same URL as a QR code. Sign in to YouTube with your Premium account and enable Watch History there for YouTube's own recommendations, account history and resume behavior.

**Continue watching** lists unfinished videos. **Watch history** shows the last 500 entries. Streamed videos, saved copies and Android exports share the same bookmark by video ID. Use **Mark watched**, **Mark unwatched** or **Reset progress** in the video details to correct a bookmark. The TV cannot observe playback in the separate Samsung or phone app.

**Clear history…** removes local bookmarks, imported views, cached thumbnails and recent search results. It turns off device sync, hides YouTube history and discards pending progress and playlist updates. Saved files, Plex history, existing Drive files and YouTube playlist entries remain.

Only use the resolver for videos you are authorized to access this way. Live, protected and sign-in-only content are unsupported. The resolver never receives account tokens or browser cookies. YouTube may change or restrict public access. Premium benefits and [official offline downloads](https://support.google.com/youtube/answer/11977233?hl=en) stay with YouTube. Review the [YouTube Terms](https://www.youtube.com/t/terms) and [API policies](https://developers.google.com/youtube/terms/developer-policies) before use or distribution. The API policies restrict downloading and storing audiovisual content. This private prototype has no YouTube approval.

### Connect a YouTube account

This is optional. The TV can read subscriptions, browse channel uploads and search with your Google account. Videos found through the YouTube Data API use the official player options. The app never passes Google authorization to the media resolver.

1. Create or select a [Google Cloud project](https://console.cloud.google.com/). Enable **YouTube Data API v3**. For Android watch sync also enable **Google Drive API**. Configure Google Auth Platform and add your account as a test user if needed. Testing grants can expire after seven days.
2. Create a **TVs and Limited Input devices** OAuth client following [Google's device authorization guide](https://developers.google.com/identity/protocols/oauth2/limited-input-device). Use `youtube.readonly` for browsing. Playback sharing and the watched playlist require YouTube management access. Device sync uses Drive app data.
3. Download the client JSON with an `installed` object. Place it at the top level of a trusted USB drive as `Plex Offline YouTube.json`. Keep it private and outside the checkout and test kit. No account credentials ship in the build.
4. Choose **YouTube → YouTube account → Connect YouTube**. Scan the Google link on your phone, enter the code and check the project, channel and permissions. Approve read-only access. Back cancels a pending login. After the correct channel appears, remove the JSON from the drive. The TV stores the client configuration and refresh token in its private database. Treat the device and its backups as signed in.

#### YouTube history through InnerTube

InnerTube is undocumented. Google may decline the TV app's OAuth grant, and YouTube may ignore progress reports. Signed-in feeds and watch history need verification on your account. The public YouTube Data API cannot provide these features. A Premium subscription adds no API permissions.

1. Choose **YouTube account → Show YouTube history…** and confirm. Open **Watch history**. A percentage marker can give an approximate resume point. A view without a time appears as **Viewed on YouTube**. Existing Plex Offline bookmarks and explicit resets take priority.
2. To send future progress, choose **Share playback with YouTube…**. If asked, approve YouTube management on your phone, then select **Share future playback** on the TV. Only the native player's actual viewing intervals qualify. Seeking, manual marks, embedded playback and imported history never generate reports.
3. Watch part of a saved video you control offline, stop and reconnect. Choose **YouTube account → Sync YouTube history**. A pending report still needs delivery. **Unconfirmed** means the request was accepted. A matching position or completion in a later YouTube history response clears that status. Verify in YouTube on another device. The kit's test pattern is excluded.

The TV keeps the latest playback interval per video for up to 500 videos and discards reports older than 30 days at sync. **Stop sharing playback…** discards pending reports. **Hide YouTube history…** also removes the account's cached views and progress markers. Neither changes history already on Google. The following two sync options work independently of InnerTube.

#### Sync watch state with Android

1. In the **same Google Cloud project**, create a separate **Android** OAuth client with the phone app's package name and signing certificate SHA-1. Preview builds use `app.plexoffline.preview` and regular builds use `app.plexoffline`. Check the fingerprint with `apksigner verify --print-certs path-to.apk` in the Android SDK build tools. No TV JSON is needed on the phone.
2. On Android choose **YouTube → Account → Connect YouTube**. Select the **same YouTube channel** as on the TV. Then choose **Account → Sync with TV…** and approve access.
3. On the TV choose **YouTube → YouTube account → Sync with Android… → Allow Drive app data**. After granting `drive.appdata`, return to **Sync with Android…** and select **Enable device sync**.

Each installation stores up to 500 recently changed bookmarks in the [private Drive app folder](https://developers.google.com/workspace/drive/api/guides/appdata). The data includes video ID, title, position, duration, completion, timestamp and device ID. Only new plays and manual edits after opt-in are sent. The latest edit wins, even if it moves a position backwards. Keep both clocks accurate. Media files and local channel follows stay on each device.

To test it, stop partway through a saved video while offline. Use an authorized video of your own, since the kit's test pattern is excluded. Restart Plex Offline, reconnect and choose **YouTube account → Sync with Android** on the TV and **Account → Sync now** on the phone. Check **Continue** on the phone. Finish it there and sync again to check **Watch history** on the TV. Offline changes survive a restart. The TV checks for changes while open. Android schedules retries and hourly checks subject to network settings.

#### Optional private playlist

Choose **YouTube account → Sync finished videos… → Allow playlist access**. Authorize the same channel with Google's broader `youtube` permission. Return to **Sync finished videos…** and select **Enable automatic sync**. Enable this separately on each device you want to contribute.

The app creates or reuses **Plex Offline · Watched**, a private YouTube playlist. Finish a saved video offline, reconnect with the app open, then wait or choose **Sync watched playlist**. Check the pending count and verify the video appears once. The app checks ownership, privacy and existing entries before adding a video. Only actual local completions after opt-in are queued. Imported views, manual marks and bookmarks from other devices never trigger an addition.

The playlist holds completed video IDs. For resume positions across your devices, use **Sync with Android**.

#### Disconnect or change permissions

Choose **Reconnect YouTube** with the same channel to renew an expired grant and preserve pending updates. **Turn off device sync…** and **Turn off playlist sync…** each discard their own pending changes. Previously stored Drive files and playlist entries remain until you remove them through Google.

**Disconnect YouTube…** removes the TV's Google credentials, Google subscriptions and remote bookmarks and requests revocation. Local follows, imported views, local playback, saved videos and Samsung's separate YouTube sign-in remain. If the TV is offline or revocation fails, remove the grant from [Google Account connections](https://myaccount.google.com/connections).

## Videos from Android

In the Android app, open **YouTube** or share a single YouTube link to Plex Offline. Save only public videos you own or are authorized to download. Choose **Export** on a completed item and select or create `Plex Videos` at the root of a USB drive in Android's file picker. Keep the suggested filename, including the bracketed 11-character video ID.

```text
USB/
  Plex Videos/
    Offline test pattern [tv_test_001].mp4
  Plex Offline TV/
    .plex-offline-volume
    …
```

The TV reads MP4, MKV, WebM and MOV exports directly in `Plex Videos`, including on a separate read-only drive. Open **YouTube → Saved videos** to play them. These files do not require Plex setup and never enter Plex sync or file cleanup. The export transfers the file and video ID. Enable [watch sync](#sync-watch-state-with-android) on both devices to share resume points. Without it, each device keeps its own progress.

## Optional startup and rollback

After testing normal launch, playback and return to Samsung Home, you can choose to open Plex Offline at power-on. TizenForge documents [separate startup and Home button settings](https://github.com/TizenForge/tizenforge/blob/main/docs/tv-access.md#home-app-vconf-and-power). The startup option requires [SSH (User) and Python 3](https://github.com/TizenForge/tizenforge/blob/main/docs/setup.md#set-up-without-root) on the TV. The normal TPK install does not install those tools.

```sh
tizenforge home set --boot app.plexoffline.tv
```

To restore Samsung startup, run the following **before removing Plex Offline** if you enabled startup.

```sh
tizenforge home set --boot samsung
```

The physical Home button still opens Samsung Home. Reassigning it requires root according to TizenForge. No firmware changes, root services or Home-key remapping are part of this port.

To uninstall, use `tizenforge uninstall app.plexoffline.tv`. Uninstalling clears the TV's app data, including the queue, bookmarks and drive pairing. Preserve wanted files first. A fresh installation will not adopt the old marked folder automatically.

## Build and verify from source

Run from the checkout root on x86_64 Linux with Bash, Nix with flake support and Python 3. The first build downloads the pinned toolchain and dependencies. The script stages only the TV app and shared Rust sources in a temporary Cargo workspace. The TV's lockfiles and release profile stay independent of Windows and Android.

```sh
bash tools/tizen-build.sh test
bash tools/tizen-build.sh build
python3 tools/tizen-package.py
bash tools/tizen-build.sh smoke
python3 tools/tizen-package.py --kit --with-linux-cli
```

The test target executes the ARM tests under QEMU. The build writes `dist/plex-offline-tv-unsigned.tpk`. The verifier checks ZIP integrity, the loader, app ID, privileges, offline launch metadata, ARM libraries, bundled SQLite and pinned runtime files. The `smoke` target requires unzip and FFmpeg. It extracts the actual packaged loader and runtime, runs the offline check through an ARM test host, joins the synthetic Android test tracks with ARM FFmpeg and decodes both tracks on Linux. It never signs in or contacts a video service.

The optional kit command uses FFmpeg to combine and verify the synthetic video and silent audio from the Android tests. Pass `--ffmpeg PATH` to select an executable. The `--with-linux-cli` flag downloads the x86_64 Linux CLI and licenses and verifies both SHA-256 hashes. Omit this flag for a smaller kit built entirely offline from a local TPK. Hardware checks above remain essential.

The slow-link integration test uses a loopback Plex fixture and a sparse file. It downloads the last 2 MiB of a file larger than 4 GiB at a 320 KiB/s limit. It pauses, reopens the database, verifies the exact resume offset and checks the resulting bytes. With the server disconnected, it checks that the app requests local playback and resumes at the saved position. The test ends at the native player interface. Only the TV can verify its hardware decoder.

This is a private development build. [TizenForge Platform](https://github.com/TizenForge/platform) and [Loader](https://github.com/TizenForge/loader) are GPL-3.0-only. The TPK includes third-party notices under `res/licenses`. Review licensing and corresponding source obligations before distributing binaries.
