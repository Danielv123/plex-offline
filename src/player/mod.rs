//! Built-in player (libmpv loaded dynamically). STUB.
use crate::app::App;
use crate::model::ItemRef;
use anyhow::Result;
use std::sync::Arc;

#[derive(Default)]
pub struct Player {}

impl Player {
    pub fn new() -> Self {
        Self::default()
    }
    /// Play a downloaded item (resumes from local watch state unless `from_start`).
    pub fn play(&self, _app: &Arc<App>, _r: &ItemRef, _from_start: bool) -> Result<()> {
        anyhow::bail!("not implemented")
    }
    pub fn available(&self, _app: &App) -> bool {
        false
    }
}
