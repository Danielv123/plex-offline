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

The app's API needs a per-launch session cookie. Debug builds (only) take the secret from `PLEX_OFFLINE_DEV_API_SECRET` or `data\dev-api-secret.txt`; `appctl.py start` sets both, and `appctl.api()`/`appctl.headers()` send the matching cookie `po_s_<port>=<secret>`. For an app you start by hand, run `appctl.py start` once first or write the secret to `data\dev-api-secret.txt` yourself. Release builds ignore both, so the harness needs a debug build.

On Git Bash, set `MSYS_NO_PATHCONV=1` before `appctl.py api ... /api/...`, or the path gets rewritten.

`data\`, `media\`, `srv\` and `bin\` are generated and git ignores them.
