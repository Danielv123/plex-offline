//! Plex Offline core: everything except the process shell. Used by the Windows desktop binary
//! (`src/main.rs`) and by the Android app (`android/`).
//!
//! OS-specific behaviour goes through [`app::platform::Platform`], which each shell provides.
pub mod app;
pub mod db;
pub mod download;
pub mod model;
pub mod player;
pub mod plex;
pub mod subs;
pub mod sync;
pub mod web;
