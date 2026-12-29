# Plex Offline – architecture

A single portable Windows executable (`plex-offline.exe`, Rust) that keeps Plex media
downloaded for offline viewing and plays it with a built-in mpv-based player, syncing watch
history with Plex in both directions. The same core also runs inside an Android app
(`android/`, Tauri 2), see "Crates" and "Android" below.

## Crates
- Repo root, package `plex_offline`:
  - library `plex_offline_core` (`src/lib.rs`): everything platform-neutral (all services, db,
    web UI/API) plus the Windows integration behind `cfg(windows)`.
  - binary `plex-offline` (`src/main.rs`): the Windows desktop shell (tray, single instance,
    autostart, keep-awake). `build.rs` embeds the icon/version resources (Windows targets only).
  - Windows-only dependencies (`windows-sys`, `windows`, `tray-icon`, `tao`, `open`) are
    target-specific; `libc` is unix-only.
- `android/`, package `plex-offline-android` (its own cargo workspace, so the desktop build never
  compiles Tauri): the Android shell. `gen/android/` is the Gradle project (Kotlin code in
  `app/src/main/java/app/plexoffline/`).
- `tizen/` builds the Samsung TV shell with TizenForge and Slint. Android and TV enable
  the shared core's `youtube` feature. Both can open the video library without signing into Plex.

## Goals (user's mandatory requirements)
1. **Downloads that actually finish**: resume after network drops, app crash, sleep, PC shutdown.
   No progress is ever lost beyond the last flushed chunk. Never restart from zero unless the
   remote file changed.
2. **Episodes in order**: rules download the *next N unwatched* episodes of a show strictly in
   (season, episode) order, and the queue runs in that order.
3. **Subtitles on weak connections**: subtitles are tiny. Get sidecar subtitles from Plex with the
   download; search for missing ones (server-side search through Plex, OpenSubtitles fallback),
   queue wanted subtitles and retry whenever there is connectivity – also for items downloaded long ago.
4. **Windows**, portable exe (+ `libmpv-2.dll` next to it for playback).
5. **Bidirectional watch sync with Plex**: offline progress/watched flags are stored locally and
   pushed when online; changes made on other Plex clients are pulled.

No transcoding: original files only (for now).

## Process layout
- `main.rs`: open data dir + SQLite, build `App`, start services on a tokio runtime, start web
  server, run the tray loop on the main thread.
- `app/` – `App` context (`Arc<App>`): db, paths, event bus (`broadcast<AppEvent>`), services,
  shutdown token. `paths.rs` (portable mode: `data/` next to exe), `tray.rs`, `system.rs`.
- `db.rs` – the only persistence layer. All durable state. Schema is the contract.
- `model.rs` – shared types (contract).
- `plex/` – HTTP API client for plex.tv and PMS.
- `download/` – download scheduler + resumable transfer.
- `sync/` – watch-state sync + rule planner (what to download/delete) + cleanup.
- `subs/` – subtitle acquisition.
- `player/` – libmpv player window (libmpv loaded at runtime with libloading; app works without it,
  falling back to the system default player with no position tracking).
- `web/` – axum JSON API + embedded single-page UI (served on 127.0.0.1:<web_port>).

## Local web security (`web/mod.rs` guard, `web/auth.rs`)
Loopback is not a trust boundary: any local process (another Android app with INTERNET, another
Windows user, a sandboxed program) can find the port and send any header. So:
- **Per-launch secret.** `web::serve` makes 256 random bits per process; it is never written to
  disk or logged. Every route, the UI files included, needs the cookie
  `po_s_<port>=<secret>` (constant-time compare; the port is in the name because cookies are not
  port-scoped). Without it: `GET /` and `/index.html` get a small landing page with no data and
  no script ("open it from the tray icon" / "open the app again"), everything else 401.
- **Bootstrap links.** `web::bootstrap_url(&app) -> Option<String>` mints
  `http://127.0.0.1:<port>/?k=<code>`: 128-bit code, single use, valid 60 s (at most 32 pending).
  `GET /?k=<code>` consumes it, answers `303 → /` with
  `Set-Cookie: po_s_<port>=…; HttpOnly; SameSite=Strict; Path=/` (a session cookie: kept until the
  browser restarts; the tray can always mint a new link). A stale code in an already signed-in
  window just redirects to `/`. fetch, EventSource and `<img>` are same-origin and send the
  cookie by themselves.
- **Who mints links.** Desktop: tray click / "Open", `open_ui_on_start`, and a second launch:
  it reads `instance-url.txt` (plain `http://127.0.0.1:<port>/`, no secret) and sends
  `POST /api/instance/show` (no cookie needed; needs the CSRF header; desktop/tray only; one per
  2 s), and the running instance opens a fresh link in the default browser itself, so the caller
  learns nothing. Android: the shell opens its webview on `web::bootstrap_url(&app)`.
- **Kept from before:** Host must be `127.0.0.1:<port>`/`localhost:<port>` (DNS rebinding);
  Origin must match when present; `/api/` requests the browser labels cross-site are rejected;
  mutations need `X-Requested-With: plex-offline`; CSP `default-src 'self'`, `nosniff`,
  `X-Frame-Options: DENY`, `no-referrer`.
- **Residual risk.** Cookies are scoped by host, not port, so a local process that listens on
  another 127.0.0.1 port and gets the user's desktop browser to open it could read the cookie.
  That needs control of the user's own browser session, i.e. the same Windows user, who can
  already read the data dir. Android webview cookies are private to the app.
- **Test harnesses (debug builds only).** `PLEX_OFFLINE_DEV_API_SECRET`, else
  `<data_dir>/dev-api-secret.txt` (32+ chars `[A-Za-z0-9-]`) replaces the random secret; release
  builds never read either (`cfg(debug_assertions)`). `tools/chaos/appctl.py` uses this.

## Platform seam (`app/platform.rs`)
`App.platform: Arc<dyn Platform>` is the only way the core reaches user-facing OS integration:
`kind()`, `features()` (what the UI may offer), `notify()`, `download_activity()` (+
`wants_activity()`), `open_url()`, `open_path()`, `pick_folder()`, `set_autostart()`,
`native_player()`. `App::new` uses the build's default (`DesktopPlatform` on Windows,
`HeadlessPlatform` elsewhere); shells inject their own with `App::with_platform`.
- `app/notify.rs`: batched, rate-limited notifications (was in tray.rs) → `platform.notify`.
- `app/activity.rs`: when `wants_activity()`, summarises the queue (`DownloadActivity`: running,
  queued, "n of m" in the current batch, bytes, speed, `blocked` reason) every ~2 s / on state
  changes and pushes it to `platform.download_activity` (Android: background job + progress
  notification). Desktop keeps its own keep-awake thread (`SetThreadExecutionState` is per thread).
- File-system differences are plain `cfg` functions: `system::free_space` (GetDiskFreeSpaceEx /
  statvfs), `transfer::move_no_replace` (MoveFileEx without REPLACE_EXISTING / unix:
  `renameat2(RENAME_NOREPLACE)` → link+unlink → exists-check+rename on FUSE storage that
  supports neither), positioned writes (`seek_write` / `write_at`).
- Network gating (`download/network.rs`): the platform reports `NetworkState {known, connected,
  metered}` via `app::network_changed`. With `Settings.wifi_only` (default on for Android,
  hidden on desktop) a metered network stops running transfers (back to `queued`, `.part` kept)
  and starts nothing; `status.downloads.blocked` / `DownloadActivity.blocked` say "Waiting for
  Wi-Fi" (or "Waiting for a network connection"). Desktop never reports a network, so nothing is
  gated there.
- Web API additions (existing shapes unchanged): `GET /api/platform` →
  `{kind, features{tray, folder_picker, autostart, libmpv_install, keep_awake, open_folders,
  choose_media_dir, wifi_only, open_ui_on_start, web_port, open_url_via_api}, network,
  downloads_blocked}`; the same object as `status.platform`; `status.downloads.blocked`;
  `POST /api/open-url {url}` (https only) for UIs inside an app webview; SSE event
  `network_changed`. The UI hides settings whose feature is false.

## Player seam (`player/native.rs`)
When `platform.native_player()` returns a `NativePlayer`, `Player::play` uses it instead of
libmpv. The request is built exactly as for mpv (local file if downloaded else stream, resume
offset from the watch state, sidecar subtitles, token headers) and converted to JSON:

```text
NativePlayRequest {
  session_id: u64,            // echo in every event; autoplay re-uses it with a new request
  server_id, rating_key, title: String,
  source: "local" | "stream",
  uri: String,                // absolute file path, or http(s) URL of the original file
  headers: {String: String},  // X-Plex-Token etc. for the stream AND remote subtitles; never log
  start_ms: i64, duration_ms: i64 (0 = unknown),
  subtitles: [{uri, language?, title, forced, hearing_impaired, selected,  // local paths or URLs
               codec?}],     // "srt" | "ass" | "vtt" ...: Plex's codec, else the file extension
  audio_languages: [String], subtitle_languages: [String],  // preference order (ISO 639-1/2)
  message: String?            // show briefly once playing ("Next: S01E03 - ...")
}
trait NativePlayer { name(); available() -> Result<()>; play(&req) -> Result<()>;
                     stop(session_id); set_paused(session_id, bool); seek(session_id, ms);
                     closed(session_id) /* session over, no autoplay follows: close the UI */ }
```

Events go back through `Player::native_event(session_id, NativePlayerEvent)` (JSON, `type` tag):
`loaded {duration_ms}`; `progress {position_ms, duration_ms, paused}` every few seconds while
playing, after seeks and on every pause/resume; `ended {position_ms, duration_ms, reason:
eof|stopped|error, error?}` exactly once per `play` (also after `stop`). Call `native_event` from
one ordered worker thread, never the OS UI thread (an `eof` may block a few seconds while the
next episode is looked up), and never synchronously from inside `play`.
`NativeSession` maps the events onto the same `Reporter` the mpv session uses: progress to
`sync.record_progress` every 10 s and on pause, stop position to `record_stop`, an `eof` that
reached the real end (logic::reached_real_end) reports the full duration (= watched) and autoplays
the next episode (prefetched ~60 s before the end) in the same session; an early `eof`/`error`
keeps the position and warns. Stream reconnects are the platform player's job (ExoPlayer retries).
If `stop` gets no `ended` within 5 s, the last known position is reported anyway. `stop` also
cancels the session's autoplay: the check sits under a lock right before the next `play`, so a
stop during the next-episode lookup (the player already sent its `eof`) never opens an item the
core no longer tracks.
When the session is over (stopped, error, or an `eof` with nothing to autoplay) `closed` is called
so the platform can close its player UI; between autoplayed episodes it is not.

Android: `AndroidPlayer` → JNI → Kotlin `PlayerBridge` → `PlayerActivity` (Media3 ExoPlayer +
PlayerView, `media3Version` in `app/build.gradle.kts`):
- `PlayerBridge.play/command` return at once and post to the main thread. If the activity is open
  the new request replaces the media in place (autoplay: no flicker, shows "Next: ..."), else the
  activity is started (from the application context) and picks the request up in `onCreate`; a
  request no activity picks up within 15 s ends as `error`. Events go out through one
  single-thread executor → `NativeBridge.nativeOnPlayerEvent` → the Rust `player-events` worker.
  After `stop`/`close`/`eof` the activity closes ~1 s later unless a new request arrives (so
  "play another item" while open reuses it); after an `eof` it waits up to 30 s for the next one.
  `PlayerBridge` remembers sessions whose player was closed (Back on "Up next", PiP dismissed):
  a later autoplay `play` for one is dropped and answered with `ended stopped`.
- Local files via `file://`; streams via Media3's OkHttp data source with the request headers
  (the token is never logged; `PlayRequest.toString` omits headers), 12 load retries with
  backoff. Redirects are followed, but a hop to another host or from https to http goes without
  `X-Plex-Token` (`PlayerHttp`, a network interceptor). Cleartext HTTP is allowed by the network security config because LAN Plex servers are
  often plain http (the WebView can still only navigate to the local UI).
- Tracks: preferred audio/subtitle languages from the request; the core's `selected` sidecar is
  forced with a track-selection override once tracks are known; otherwise ExoPlayer's rules
  (preferred language, default flag, forced tracks matching the audio language). Sidecar
  SRT/VTT/ASS/SSA/TTML (image sidecars are skipped). "Audio" / "Subtitles" in the player's top
  bar open Media3's track selection dialog with tracks named by their titles (PlayerView's own
  subtitle button would show only "English", "English"); "None" turns subtitles off.
  Subtitles are drawn white with an outline on a translucent box, SSA positions/styles kept.
- Decoding: hardware first with decoder fallback; after a decoder error mid-playback the player
  is rebuilt once with software decoders first at the same position. Unplayable video (no
  supported decoder) ends as `error` "This video's format can't be played on this device:
  <codec>"; unplayable audio shows a warning. The FFmpeg audio extension (Jellyfin's prebuilt
  `org.jellyfin.media3:media3-ffmpeg-decoder`, GPL-3.0, optional via
  `-Pplexoffline.ffmpegAudio=false`) adds AC-3/E-AC-3/DTS/TrueHD audio (and an FFmpeg video
  renderer); ExoPlayer loads them by reflection (`EXTENSION_RENDERER_MODE_ON`: only for formats
  no device decoder handles).
- Lifecycle: back / closing PiP / destroy = `ended stopped` at the current position;
  backgrounding pauses unless in picture-in-picture (Android 8+: entered on home while playing,
  auto-enter on 12+); audio focus and becoming-noisy pause it; the screen stays on while
  playing; sensor-landscape, immersive; double-tap left/right third = -/+10 s; a MediaSession
  gives lock-screen/Bluetooth controls while the player is open.

## Android (`android/`)
- `src/lib.rs` (`#[tauri::mobile_entry_point] run`): starts the core once per process
  (`src/core.rs`: data = app data dir, cache = app cache dir, media =
  `getExternalFilesDir(null)/media` = `Android/data/app.plexoffline/files/media`, no storage
  permission), serves the UI on 127.0.0.1 (settings.web_port or the next free port) and opens one
  webview window on `WebviewUrl::External(http://127.0.0.1:<port>/)`. Navigation to anything
  else is cancelled and https links open in the browser (Tauri opener). `ExitRequested` without
  an exit code is prevented so closing the activity does not stop downloads. Logs go to logcat
  (tag `PlexOffline`) and the usual rolling log file.
- The core outlives the activity. It is started either by Tauri (`setup`) or **headless** by
  the download job/service (`NativeBridge.ensureCore` → `nativeStartHeadless(appContext, dirs)`)
  when Android restarts them in a fresh process (process killed, or after a reboot: the job is
  persisted, RECEIVE_BOOT_COMPLETED). Both paths call `core::start_with` (idempotent, one per
  process). If the activity is destroyed (BACK) while the process lives, a relaunch arrives as
  `RunEvent::ActivityRequested` and a new window is attached to that activity.
- Web security: the webview's Host/Origin are `127.0.0.1:<port>`, and it cannot navigate
  anywhere else. It must be opened on `web::bootstrap_url(&app)` (single-use link that sets the
  session cookie; see "Local web security"), never on the bare URL, which only shows a landing
  page; other apps that find the port get 401s. The network security config permits cleartext for the Media3 player
  (LAN servers on http://<ip>:32400); release builds are not debuggable (no WebView remote
  debugging) and are signed with the key in `android/keystore/` (git-ignored, see README).
- Edge-to-edge (`MainActivity`, `WebShell.kt`): transparent bars with light icons over the dark
  UI; the page draws behind them and gets the insets as CSS variables `--sat/--sab/--sal/--sar`
  (CSS px; `--sab` is 0 while the keyboard is open, the page is resized above it instead) because
  Android WebView often reports `env(safe-area-inset-*)` as 0. `configChanges` keeps the activity
  through rotation/font size/dark mode/locale changes; the system font scale maps to the
  WebView text zoom.
- `src/bridge.rs` (JNI) ↔ `NativeBridge.kt`: Rust calls static Kotlin methods through the
  application context's class loader (works without an activity); Kotlin calls
  `nativeOnNetwork`, `nativeKick`, `nativeIsCoreRunning`, `nativeStartHeadless`,
  `nativeOnPlayerEvent`.
- `PlexOfflinePlugin.kt` (Tauri plugin registered from Rust): asks for POST_NOTIFICATIONS
  (Android 13+) and (re)starts background work when the app is visible.
- Background downloads (`DownloadWork.kt`): Android 14+ uses a **user-initiated data transfer
  job** (`JobInfo.setUserInitiated`, RUN_USER_INITIATED_JOBS, network ANY): not subject to the
  Android 15 dataSync 6 h/24 h cap, shows the progress notification ("Downloading 2 of 5 ·
  1.2 MB/s" / "Waiting for Wi-Fi"), runs while the app is in the background. It can only be
  scheduled while the app is visible; otherwise (and on Android 8–13) a **dataSync foreground
  service** is used, whose `onTimeout` stops it gracefully (the core keeps its byte-exact resume
  point) and it is restarted the next time the app is visible. Both stop when the queue is idle.
  Wi-Fi lock while running (+ partial wake lock for the service; jobs hold one already).
  Completion notifications come from `app/notify.rs` → `Notifications.showEvent`.
- `NetworkMonitor.kt`: `registerDefaultNetworkCallback` → connected/metered → core
  (`app::network_changed`: Wi-Fi-only gating, kick downloads/sync/subtitles). A network that is
  blocked for the app (Doze, data saver: `onBlockedStatusChanged`) counts as disconnected.
- While the app is closed (`Background.kt`, `BackgroundJobService.kt`): transfers may run only
  while an activity is visible, the user-initiated job / foreground service runs, or a
  *background window* job runs; otherwise Kotlin calls `nativeSetDownloadsAllowed(false)` and the
  core holds them (`DownloadManager::hold_and_checkpoint`: running transfers stop gracefully at
  their byte-exact resume point; status "Continues in the background in short bursts; open the
  app for full speed"). Windows are regular JobScheduler jobs (~10 min each, we use 9):
  `JOB_PERIODIC` 4712 every `background_sync_hours` (default 2) starts the core headless, runs a
  sync pass (`app::sync_now`: pull watch state, push pending, rules → enqueue) and downloads;
  `JOB_WINDOW` 4713 is a one-off "continue soon" (expedited on 12+) scheduled when work is left,
  plus a 15-min safety net kept pending while downloads run (restarts the core if the process
  dies). Both need an unmetered network when Wi-Fi-only is on, optionally charging
  (`background_charging_only`), are persisted, and are re-planned by `BootReceiver` on
  BOOT_COMPLETED / MY_PACKAGE_REPLACED. Inside a window `DownloadWork` tries to promote to the
  foreground job/service: Android allows that from the background on 8–11, and on 12+ only for
  apps exempt from battery optimizations; otherwise progress comes in windows. The dataSync
  service is START_STICKY, so a killed process is restarted by the system on 8–11.
- Battery: `/api/platform` → `power {ignoring_battery_optimizations, background_restricted,
  power_save_mode, device_idle}`, `POST /api/battery-settings` opens the system "let app always
  run in background" prompt (or the app's settings page when restricted/exempt).
- Back button: the webview history (hash routes) via Wry's back handler.

## Play while downloading (`download/live.rs`, `download/segmented.rs`, `web/media.rs`)
The player reads a file that is still downloading through a local range server; the download
itself stays the only fetch from Plex (every byte once).
- **`LiveFile`** (one per item, `DownloadManager::live_file`): total size, the `.part` path (then
  the final path once renamed), the written ranges (`Ranges`; includes written-but-not-yet-fsynced
  bytes, reported by the transfer's flush via `wrote`), the open readers and their positions, the
  play focus and a seek counter. Built from durable state after a restart (`bytes_done` prefix +
  `download.ranges.*`), or from the completed file. Readers block on holes (never serve zeros from
  a sparse file), re-check after reading (version/epoch, so a restart or a changed server file ends
  them with an error), and follow the rename on completion.
- **Range server**: `GET/HEAD /media/{token}/{name}` with full `Range` support and the full
  `Content-Length`. Headers go out at once; the body waits for missing bytes (no timeout while the
  download moves). The token (128 bits, constant-time compare, `MediaTokens`) is issued per player
  session for one item and revoked when the session ends; the route skips the session cookie
  (players can't send it) but keeps the Host/Origin checks, GET/HEAD only, and rejects cross-site
  `Sec-Fetch-Site`. Bound to 127.0.0.1 like the rest.
- **Engine order** (`segmented.rs`, used for a watched file or a sparse partial): just ahead of the
  newest reader (playback-sized segments) → head (4 MiB) and tail (1% of the file, 1–16 MiB: MKV
  Cues / MP4 moov) → onward from the reader → the first remaining gap. A new seek preempts
  in-flight segments far from the target (what they already received is kept). Writing beyond
  the contiguous prefix first records `download.sparse.*` durably, so a restart never trusts a
  hole as data.
- **Scheduler**: a watched item (`watch(app, r, session, on)`, by the player while it plays)
  runs first and alone: other transfers are preempted, the same-show and concurrency limits and
  the yield-to-browsing pause don't apply, and a user-paused/failed/backed-off download is resumed.
  Wi-Fi-only still holds unless the user said yes to "download the rest over mobile data"
  (remembered per item for the run). Watched-file cleanup and `remove_unfinished` skip an item in use.
- **Readiness** (`live::estimate`): average bitrate (size / duration) vs. measured speed (×0.85):
  the wait before starting so no byte is needed before it arrives (the tail and, when resuming,
  the head count as start-up); "ready" when that is at most a few seconds.
- **Player**: `Source::Partial` (mpv: `network-timeout=0`, cache on, reconnect); `paused-for-cache`
  sets `PlayerStatus.buffering`; `osd-msg1` shows the download line (buffering, paused, little
  buffered, or why the download is stuck). `PlaybackInfo` feeds that line, `/api/player`
  (`download`) and the Android buffer bar; "ready ahead" counts from where the player reads, not
  only from the playhead's bitrate estimate. Android plays the same URL through Media3 with an
  OkHttp source without a read timeout. A changed server file stops playback with a message
  (`Player::source_changed`) and the download restarts.

## Native YouTube library

The Rust client in `src/youtube/innertube/` owns protocol requests, renderer parsing,
account caches and playback reporting. The phone calls it through the typed requests in
`youtube/mobile.rs`. The Samsung shell calls it directly from `tizen/src/youtube/`.
The client version and public Videos tab selector live together in `innertube/mod.rs`.
Use the ignored `public_web_protocol` test to check protocol drift without sending
account information or requesting media.

- Android's opt-in Live feeds use a dedicated GeckoView browser in the private
  `VideoReaderActivity`. Only a visible, verified HTTPS top-level tab matching the
  requested Home, Subscriptions or History page can supply cards. A bundled
  extension reads rendered video tiles after native approval. It has no code on
  Google sign-in pages, no network requests and no access to browser credentials
  through its message interface. Authentication and YouTube web playback stay in
  Gecko. Its renderer processes skip application startup for Plex and downloads.
- The reader passes a bounded list of video IDs, titles, channel metadata, durations
  and progress percentages to the hub. `VideoFeeds` retains the three snapshots
  for the hub lifetime. An account change or disconnect invalidates pending results.
  `mobile::reader_cards` checks the schema, deduplicates in order and prefers native
  bookmarks and resets over estimates. It makes no writes to search, history or
  sync queues. Reader artwork is excluded from new SQLite thumbnail writes.
- The separate `VideoWeb` shortcuts use an external browser.
  A generic HTTPS intent identifies the user's preferred browser before the app
  targets its package. Custom Tabs add an explicit action for the page the user
  selects. A non-exported activity validates the URL with `VideoLink` and builds
  a fresh share intent containing only the canonical video link. Ordinary browser
  sharing reaches the same form. A web resume link carries the local video ID and
  whole seconds. It creates no local play event.
- `VideoTakeout` handles subscriptions and JSON watch history independently.
  It bounds ZIP scans to 4,096 entries and 256 MiB of inflated data and writes
  no archive paths. Zipped history and non-seekable pipes reach the streaming Rust
  parser through an unlinked private file descriptor. Seekable JSON goes directly
  to the parser.
- Public search, channel uploads, related results and direct MP4 lookup are anonymous.
  The optional native account integration uses the app's own Google grant for
  Home, subscriptions, Watch later, Liked videos and history. The client refuses
  redirects and signed-out answers to account requests. Each shelf preserves
  server order and has a separate refresh time
  and failure state. A connection generation guards against late replies after sign-out.
- `feed.rs` keeps Data API membership, Atom uploads and local ranking available
  independently. A selected channel can refresh its public Videos tab without changing
  membership. The media resolver and the official embedded player receive no API grants.
  The direct player accepts only compatible public HTTPS Googlevideo MP4 URLs.
- `yt_inner_history` exposes cached resume points while read consent is active.
  A real bookmark or explicit reset in `tv_video_history` always wins. YouTube gives an
  order without reliable view timestamps, so the history screen interleaves the two lists.
- With separate sharing consent, the native decoder starts a fresh sample at play,
  resume and seek. Only plausible advancing samples can queue an interval. A local
  bookmark and its queued interval commit together. The latest interval per video
  survives restart. Each send uses a fresh account player response, checks the video ID,
  duration and destination, then rechecks consent and the queued revision. A successful
  HTTP response stays unconfirmed until a subsequent history read matches. The queue
  never stores access tokens or tracking URLs. Android WorkManager and the TV worker
  retry independently of Drive and playlist sync.
- `drive.rs` exchanges Plex Offline bookmarks through private Drive app data.
  `playlist.rs` optionally adds completions to a private playlist. Neither service
  submits plays to YouTube history. Takeout imports and manual marks never create
  watch reports.

## App updates (`app/update.rs`, `.github/workflows/build.yml`)

- `tools/ci-version.py` stamps every Cargo package and workspace lockfile plus the Tauri
  configuration. The same version appears in the Tizen manifest, Android version name and
  GitHub tag. The patch rolls over at 1000 to keep Android version codes monotonic.
- The release contains `plex-offline.exe`, `plex-offline-windows-x64.zip`,
  `plex-offline-arm64-v8a.apk`, `plex-offline-x86_64.apk`, `plex-offline-tv-unsigned.tpk`,
  `plex-offline-samsung-s95c.zip` and `SHA256SUMS`. CI checks the Android signing fingerprint,
  TV manifest, kit contents and checksums before publishing.
- Opening App updates checks GitHub `releases/latest` when the last successful stable
  check is over an hour old. Only debug builds can override that endpoint with
  `PLEX_OFFLINE_UPDATE_URL`. Stable tags use `vMAJOR.MINOR.PATCH`.
- Explicit prerelease checks read up to 100 recent releases. They select the highest
  newer numeric version marked as a prerelease with a package for this target. Tags
  such as `android-v0.4.7-rc1` keep their full spelling in GitHub URLs and confirmations.
  Only the numeric version goes into local filenames. Each new build needs a higher
  numeric version, even when only the release candidate suffix changes.
- A prerelease check preserves the stable offer. Starting a prerelease transfer requires
  the exact tag in the current offer. Both channels reject unexpected asset URLs,
  duplicates and invalid sizes. A failed check clears the offer for that channel.
- A single mutex protects the offer, progress and cancellation token. The transfer checks
  the Wi-Fi policy and uses the same rate limiter as media. It publishes a temporary file
  only after confirming the size, SHA-256 from `SHA256SUMS` and GitHub's asset digest when
  present. Existing files are rehashed before reuse. Checksums establish integrity relative
  to the GitHub release. They do not independently authenticate its publisher.
- Windows stages the new executable alongside the current one. It renames the running exe
  to `.old`, moves the new one into place and rolls back if the second rename fails. The
  new process waits for the old PID, deletes the backup at startup and opens a new tab.
- Android verifies the APK identity, version and signing certificate before handing a
  FileProvider URI under `cache/updates/` to the system installer. Preview explicitly
  confirms installation of the regular app. The two package IDs keep separate data.
  A regular debug build shares the release ID but uses a different key, so it has no updater.
- Samsung rechecks the paired USB drive before writing and publishing the versioned kit.
  Existing files with different contents are refused. The native Settings view reports
  `kit_saved` and shows a release QR code. The bundled laptop script verifies the kit and
  invokes TizenForge to sign and install the TPK with the owner's certificate.
- The authenticated web API exposes `GET /api/update` and POST operations under
  `/api/update/` for `check`, `check-prerelease`, `install`, `install-regular`,
  `install-prerelease` and `cancel`. Samsung uses the shared Rust updater directly
  without exposing these routes on the TV.

## Contracts
- Services are fields of `App`; each has `start(app: Arc<App>)` spawning its loops; public methods
  take `&Arc<App>` when they need other services.
- Every background loop must exit when `app.shutdown` is cancelled.
- Emit `AppEvent`s for anything the UI should refresh on.
- Never block the tokio runtime: use `spawn_blocking` for heavy file IO / long DB work.
- Errors are logged with `tracing`, never panic in services.

## Plex facts verified against the user's real server (PMS 1.43)
- Sign in: `POST https://plex.tv/users/sign_in.json` (form `user[login]`, `user[password]`), headers
  `X-Plex-Client-Identifier`, `X-Plex-Product`, `X-Plex-Version`, `Accept: application/json`.
  PIN flow: `POST https://plex.tv/api/v2/pins?strong=true`, poll `GET /api/v2/pins/{id}`.
- Servers: `GET https://plex.tv/api/v2/resources?includeHttps=1&includeRelay=1` → entries with
  `provides` containing `server`, `clientIdentifier`, `accessToken` (per-server token! use it, not the
  account token), `owned`, `connections[{uri, local, relay}]`. Some listed connections are dead –
  probe `GET {uri}/identity` in parallel with short timeouts.
- The account has two servers: `vm-plex-win10` (owned) and `Plextreme` (shared from a friend).
- Part download: `GET {base}{part.key}?download=1` with `X-Plex-Token` supports `Range` → `206` with
  `Content-Range: bytes a-b/total`, and returns `ETag` + `Last-Modified`.
- `/library/metadata/{key}` returns `Media[].Part[].Stream[]` (streamType 3 = subtitle; sidecar
  subtitles have a `key` like `/library/streams/{id}`; embedded ones have no key and are in the file).
- `/library/metadata/{show}/allLeaves` gives all episodes in order with `viewCount`, `viewOffset`,
  `lastViewedAt`.
- Server-side subtitle search: `GET /library/metadata/{key}/subtitles?language=en` → `Stream[]`
  candidates (provider OpenSubtitles, score, perfectMatch). Candidate keys are *not* directly
  downloadable (404); they must be selected with
  `PUT /library/metadata/{key}/subtitles?key=<candidate key>&...` which makes the server fetch it and
  attach it as a sidecar stream; then download that stream's key.
- Watch: `GET /:/timeline?ratingKey=&key=/library/metadata/{k}&state=playing|paused|stopped&time=&duration=`
  (needs X-Plex-Client-Identifier, X-Plex-Product, X-Plex-Device-Name), `GET /:/scrobble?identifier=com.plexapp.plugins.library&key={k}`,
  `/:/unscrobble`, `/:/progress?key=&identifier=com.plexapp.plugins.library&time=`.

## Testing
- Unit tests next to code; integration tests against a mock PMS (axum on 127.0.0.1:0) for
  downloader resume/interruptions and sync conflict logic.
- Live tests against the real account are `#[ignore]` and read credentials from
  `dev-secrets/plex.env` (git-ignored). Never commit credentials or tokens.
- Live tests that change watch state must restore the original state afterwards.
