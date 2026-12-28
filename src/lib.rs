//! Plex Offline core shared by the Windows, Android and Samsung TV shells.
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
#[cfg(feature = "youtube")]
pub mod youtube;

// The TV's 32-bit ARM target lacks native 64-bit atomics. File sizes,
// transfer counters and session IDs still need their full range.
#[cfg(not(target_has_atomic = "64"))]
pub(crate) use portable_atomic as atomic;
#[cfg(target_has_atomic = "64")]
pub(crate) use std::sync::atomic;
