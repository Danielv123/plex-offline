# Plex Offline – architecture

A single portable Windows executable (`plex-offline.exe`, Rust) that keeps Plex media
downloaded for offline viewing and plays it with a built-in mpv-based player, syncing watch
history with Plex in both directions.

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
