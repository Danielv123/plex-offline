# Chaos test harness

This harness runs end-to-end reliability tests of the real `plex-offline.exe` against a fake Plex Media Server. The fake server injects faults: dropped connections, stalls longer than the read timeout, 503 errors, a bandwidth cap, and a file whose content changes in the middle of a download. While that runs, the app is repeatedly hard-killed and restarted. The harness needs Python 3 (standard library only) and makes no plex.tv or real-server traffic.

1. `cargo build`, then copy `target\debug\plex-offline.exe` into `tools\chaos\bin\`.
2. `python appctl.py pms-start` (or `python fakepms.py 32555 srv`). This serves a fake show and movie on 127.0.0.1:32555. Its state and log go to `srv\`. `appctl.py pms-kill` stops only the fake server it started (pidfile), `appctl.py kill` only the app it started. Control endpoints: `/_ctl/faults?on=0|1&rate_bps=N`, `/_ctl/served` (live served-bytes counters), `/_ctl/shrink?rk=..&size=..&at_fraction=..` (arm an in-place shrink: same part key, new size and ETag), `/_ctl/watch?rk=..`.
3. Start the app once with `--headless --data-dir tools\chaos\data` to create the database, then stop it.
4. `python setupdb.py`. This injects a dummy sign-in, the fake server and test settings.
5. Create a Show rule through the app API, or use `appctl.py`, then run `python chaosloop.py [min_cycles] [max_cycles]`.
6. Extra scenarios (`scenarios.py`, results in `srv\scenarios.json`):
   - `throughput 60 0.3`: served throughput without and with UI activity (GET `/api/servers/<id>/sections` every 0.3 s); passes at >= 70%.
   - `userfile-pre <rk>` / `userfile-mid <rk>`: a user file at the exact target path, before enqueue or while downloading. It must stay untouched, and the item must land under another name.
   - `lowspace 120`: raises `min_free_space_mb` above the free space, waits for the first pause, watches 120 s (exactly one low-space notice, no pause/resume flapping), then restores the value and checks the resume.
7. `python verify.py --expect RK,.. --deleted RK,.. --scrobble-once RK`. This checks sha256 for every file against the generator (current version and size), the file names, the subtitle files, the user files, watched cleanup, scrobble counts, episode start order, and that no `.part` files are left.

8. Interrupted-transfer durability (`durability.py`, results in `srv\durability.json`): `kills N 10 30` (hard kills; after each, the durable bytes, meaning `bytes_done` + the `download.ranges.*` ranges, must hold the right content and must grow; durable bytes must not be requested again), `graceful pause|shutdown`, `switchconn` (connections per file 4/1 alternating across pause/resume), `resent` (served bytes vs file size). `stoploss.py pause|shutdown|kill` reports, per stop, the bytes the server sent that were not durable afterwards (needs the fake server's `SENT` log lines). `appctl.py stop` shuts the app down gracefully (Ctrl+C to its own hidden console).

9. Play while downloading (`playdl.py [realmedia_dir]`, results in `srv\playdl.json`): needs `bin\libmpv-2.dll` and the playable test videos from `mkrealmedia.py` (default `realmedia\`). From a fresh `data\`/`media\`/`srv\` it starts the fake server with `--real` and a 100 KB/s cap (below the video's bitrate), queues the movie and E06, plays E06 at 5% downloaded, seeks forward past the downloaded part, pauses 20 s (the download must keep the full rate), hard-kills the app mid-play, restarts and plays on from the partial file, drops the cap to 30 KB/s (the player must buffer, not fail), lets the download finish while playing, then checks the file's sha256 and that the movie was held while E06 played and continues after. The mpv window is real (muted through `data\mpv\mpv.conf`); `PLAYDL_SHOTS=<dir>` + `PLAYDL_WINCAP=<capture script>` save a screenshot per phase. `appctl.py pms-start --real <dir>` starts the fake server with real media by hand.

The app's API needs a per-launch session cookie. Debug builds (only) take the secret from `PLEX_OFFLINE_DEV_API_SECRET` or `data\dev-api-secret.txt`; `appctl.py start` sets both, and `appctl.api()`/`appctl.headers()` send the matching cookie `po_s_<port>=<secret>`. For an app you start by hand, run `appctl.py start` once first or write the secret to `data\dev-api-secret.txt` yourself. Release builds ignore both, so the harness needs a debug build.

On Git Bash, set `MSYS_NO_PATHCONV=1` before `appctl.py api ... /api/...`, or the path gets rewritten.

Android (emulators with a userdebug image, so `adb root` works; the app must accept API calls through an `adb forward`, i.e. a build from before the per-launch API secret or one wired for it):
- `android.py <serial> inject <pms_port>` writes the dummy sign-in, the fake server (`http://10.0.2.2:<pms_port>`) and test settings into the app's database (like `setupdb.py`); `block-tls on` rejects the app's outgoing port 443 so plex.tv is unreachable (re-apply after a reboot); `fwd`, `api`, `shot`, `ui`, `tap`, `files`, `sha` are helpers.
- `achaos.py <statedir> <serial>:<pms_port>:<host_port> ...` runs the chaos cycles per device (kill -9, force-stop, `am kill`, screen off, Wi-Fi off with cellular up, airplane mode, Doze, battery saver, `adb reboot` without reopening the app, low storage), with an offline-watched item (server down) and a remotely watched item. One fake server per device (`fakepms.py <port> <statedir>/pms<port>`).
- `averify.py <serial> <statedir>/pms<port> --expect .. --deleted .. --scrobble-once ..` is `verify.py` for the device (sha256 on the device, sidecars, cleanup, scrobbles, order, crashes).

`data\`, `media\`, `srv\` and `bin\` are generated and git ignores them.
