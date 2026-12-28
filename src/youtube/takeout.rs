//! Import Google's watch-history.json as viewing activity. An export has a
//! date, but no playhead or completion flag. Keep those facts separate.
use super::{now, Clip};
use crate::db::Db;
use anyhow::{ensure, Context, Result};
use rusqlite::params;
use serde::{
    de::{SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    io::{BufReader, Read},
};

pub const MAX_BYTES: u64 = 128 * 1024 * 1024;
const LIMIT: usize = 500;

#[derive(Debug, Clone)]
pub struct Activity(Vec<(String, String, i64)>);

#[derive(Deserialize)]
struct Record {
    #[serde(default)]
    header: Option<String>,
    #[serde(rename = "titleUrl")]
    url: Option<String>,
    title: Option<String>,
    time: Option<String>,
}

struct Views;
impl<'de> Visitor<'de> for Views {
    type Value = Activity;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a Google Takeout history array")
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Activity, S::Error> {
        // Keep only the newest distinct videos, even for an unordered export.
        let mut items = HashMap::new();
        let mut order = BTreeSet::new();
        let ceiling = now() + 300_000;
        while let Some(row) = seq.next_element::<Record>()? {
            if row.header.as_deref().is_some_and(|h| h != "YouTube") {
                continue;
            }
            let (Some(url), Some(time), Some(title)) = (row.url, row.time, row.title) else {
                continue;
            };
            if !url.starts_with("https://") || url.len() > 2048 || title.is_empty() {
                continue;
            }
            let Ok(clip) = Clip::parse(&url) else {
                continue;
            };
            let Ok(date) = chrono::DateTime::parse_from_rfc3339(&time) else {
                continue;
            };
            let seen = date.timestamp_millis();
            if !(1..=ceiling).contains(&seen) {
                continue;
            }
            if let Some((_, old)) = items.get(&clip.id) {
                if *old >= seen {
                    continue;
                }
                order.remove(&(*old, clip.id.clone()));
            }
            let title = title.strip_prefix("Watched ").unwrap_or(&title);
            let title = title
                .split_whitespace()
                .take(200)
                .collect::<Vec<_>>()
                .join(" ");
            let title = if title.is_empty() || title.starts_with("https://") {
                clip.id.clone()
            } else {
                title.chars().take(200).collect()
            };
            order.insert((seen, clip.id.clone()));
            items.insert(clip.id, (title, seen));
            if order.len() > LIMIT {
                if let Some((_, id)) = order.pop_first() {
                    items.remove(&id);
                }
            }
        }
        Ok(Activity(
            items
                .into_iter()
                .map(|(id, (title, time))| (id, title, time))
                .collect(),
        ))
    }
}

impl Activity {
    pub fn read(reader: impl Read) -> Result<Self> {
        let mut input = BufReader::new(reader).take(MAX_BYTES + 1);
        let mut parser = serde_json::Deserializer::from_reader(&mut input);
        let activity = parser
            .deserialize_seq(Views)
            .context("Choose watch-history.json from Google Takeout")?;
        parser.end().context("Invalid YouTube history file")?;
        ensure!(input.limit() > 0, "Choose a history file under 128 MiB");
        ensure!(
            !activity.0.is_empty(),
            "No YouTube videos found in this history file"
        );
        Ok(activity)
    }

    pub fn count(&self) -> usize {
        self.0.len()
    }

    /// Parsing and confirmation happen before this transaction. No clock,
    /// native playback permission, Drive change or playlist entry is created.
    pub fn import(&self, db: &Db) -> Result<usize> {
        db.with(|c| {
            let tx = c.unchecked_transaction()?;
            let mut updated = 0;
            for (id, title, seen) in &self.0 {
                updated += tx.execute(
                    "INSERT INTO yt_activity(id,title,seen) VALUES(?1,?2,?3)
                     ON CONFLICT(id) DO UPDATE SET title=excluded.title,seen=excluded.seen
                     WHERE yt_activity.seen<excluded.seen",
                    params![id, title, seen],
                )?;
            }
            tx.execute(
                "DELETE FROM yt_activity WHERE id NOT IN
                (SELECT id FROM yt_activity ORDER BY seen DESC,id LIMIT ?1)",
                [LIMIT as i64],
            )?;
            tx.commit()?;
            Ok(updated)
        })
    }
}
