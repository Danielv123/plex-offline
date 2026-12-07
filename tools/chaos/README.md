# Chaos test harness

This harness runs end-to-end reliability tests of the real `plex-offline.exe` against a fake Plex Media Server. The fake server injects faults: dropped connections, stalls longer than the read timeout, 503 errors, a bandwidth cap, and a file whose content changes in the middle of a download. While that runs, the app is repeatedly hard-killed and restarted. The harness needs Python 3 (standard library only) and makes no plex.tv or real-server traffic.

1. `cargo build`, then copy `target\debug\plex-offline.exe` into `tools\chaos\bin\`.
2. `python fakepms.py`. This serves a fake show and movie on 127.0.0.1:32555. Its state and log go to `srv\`.
3. Start the app once with `--headless --data-dir tools\chaos\data` to create the database, then stop it.
4. `python setupdb.py`. This injects a dummy sign-in, the fake server and test settings.
5. Create a Show rule through the app API, or use `appctl.py`, then run `python chaosloop.py [min_cycles] [max_cycles]`.
6. `python verify.py`. This checks sha256 for every file against the generator, the file names, the subtitle files, and that no `.part` files are left.

`data\`, `media\`, `srv\` and `bin\` are generated and git ignores them.
