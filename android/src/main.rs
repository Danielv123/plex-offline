// The Android app is built as a library (`cargo tauri android build`); this binary only lets
// `cargo check` / `cargo run` work on a desktop host during development.
fn main() {
    plex_offline_android_lib::run()
}
