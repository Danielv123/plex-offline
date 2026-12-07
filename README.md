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

1. Unzip `PlexOffline.zip` anywhere and run `plex-offline.exe`. A tray icon appears and the UI opens in your browser.
2. Sign in, either with a PIN at plex.tv or with your username and password.
3. In **Library**, click *Keep my Continue Watching downloaded*, or go to **Browse**, open a show and pick *Keep next N downloaded*.
4. Play from **Library**. Progress syncs to Plex automatically.

Open the UI again by clicking the tray icon. Right-click the tray icon for pause/resume all, sync now, open the media folder, and quit.

### Portable mode

If a folder named `data` (or a file named `portable.txt`) sits next to the exe, all settings, the database, the cache and logs are stored there. Otherwise they live in `%LOCALAPPDATA%\PlexOffline`. The default media folder is `Videos\Plex Offline`, or `data\media` in portable mode, and you can change it in Settings.

### Command line

| Flag | Meaning |
|---|---|
| `--headless` | No tray icon; runs until Ctrl+C. |
| `--data-dir <path>` | Use a specific data folder. |
| `--autostart` | Used by the "Start with Windows" entry. Starts without opening the browser. |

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
