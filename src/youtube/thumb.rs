//! Small private JPEG cache shared by the TV and Android feed renderers.
use super::{bounded, now, valid_id};
use crate::{app::App, db::Db};
use anyhow::{ensure, Context, Result};
use reqwest::Client;
use rusqlite::{params, OptionalExtension};
use std::{sync::OnceLock, time::Duration};

const MAX_AGE: i64 = 30 * 86_400_000;
const MAX_FILE: usize = 512 * 1024;
const BUDGET: i64 = 8 * 1024 * 1024;

pub(super) fn init(db: &Db) -> Result<()> {
    db.with(|c| {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS yt_thumbnails(
        id TEXT PRIMARY KEY, fetched INTEGER NOT NULL, jpeg BLOB NOT NULL
    );CREATE INDEX IF NOT EXISTS yt_thumbnails_time ON yt_thumbnails(fetched DESC);",
        )
    })
}

fn cached(db: &Db, id: &str) -> Result<Option<Vec<u8>>> {
    db.with(|c|c.query_row(
        "SELECT jpeg FROM yt_thumbnails WHERE id=?1 AND fetched BETWEEN ?2 AND ?3 AND length(jpeg)<=?4",
        params![id,now()-MAX_AGE,now(),MAX_FILE as i64], |r|r.get(0)).optional())
}

fn store(db: &Db, id: &str, bytes: &[u8]) -> Result<()> {
    db.with(|c|{
        let tx=c.unchecked_transaction()?;
        let t=now();
        tx.execute("INSERT OR REPLACE INTO yt_thumbnails(id,fetched,jpeg) VALUES(?1,?2,?3)",params![id,t,bytes])?;
        tx.execute("DELETE FROM yt_thumbnails WHERE fetched<?1 OR fetched>?2",params![t-MAX_AGE,t])?;
        // SQLite reads BLOB lengths from the record header, without copying
        // all cached images into memory to calculate the byte budget.
        tx.execute("DELETE FROM yt_thumbnails WHERE id IN (
            SELECT id FROM (SELECT id, SUM(length(jpeg)) OVER (ORDER BY fetched DESC,rowid DESC) AS total
            FROM yt_thumbnails) WHERE total>?1)",[BUDGET])?;
        tx.commit()
    })
}

/// No arbitrary URLs, redirects, cookies or account headers. An offline
/// restart can use the same images as the last online visit.
pub async fn load(app: &App, id: &str) -> Result<Vec<u8>> {
    load_card(app, id, true).await
}

/// A private feed may reuse existing artwork but must not leave a new list
/// of viewed card IDs in the public thumbnail cache.
pub async fn load_card(app: &App, id: &str, persist: bool) -> Result<Vec<u8>> {
    ensure!(valid_id(id) && id != "tv_test_001", "Invalid video");
    if let Ok(Some(data)) = cached(&app.db, id) {
        return Ok(data);
    }
    let net = app.downloads.network();
    ensure!(!net.known || net.connected, "Offline");
    static CLIENT: OnceLock<Option<Client>> = OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .ok()
        })
        .as_ref()
        .context("Image service unavailable")?;
    let response = client
        .get(format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"))
        .send()
        .await?;
    ensure!(response.status().is_success(), "Image unavailable");
    let data = bounded(response, MAX_FILE).await?;
    ensure!(data.starts_with(&[0xff, 0xd8, 0xff]), "Invalid thumbnail");
    if persist {
        let _ = store(&app.db, id, &data);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_cache_survives_restart_expires_and_clears() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("thumb.db");
        let db = Db::open(&path)?;
        crate::youtube::init(&db)?;
        let data = vec![7; MAX_FILE];
        for i in 0..18 {
            store(&db, &format!("local{i:06}"), &data)?;
        }
        drop(db);
        let db = Db::open(&path)?;
        assert!(cached(&db, "local000001")?.is_none());
        assert_eq!(cached(&db, "local000017")?.unwrap(), data);
        db.with(|c| {
            c.execute(
                "UPDATE yt_thumbnails SET fetched=0 WHERE id='local000017'",
                [],
            )
        })?;
        assert!(cached(&db, "local000017")?.is_none());
        assert!(cached(&db, "local000010")?.is_some());
        crate::youtube::history::clear(&db)?;
        assert!(cached(&db, "local000010")?.is_none());
        Ok(())
    }
}
