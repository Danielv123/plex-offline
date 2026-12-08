//! Batched, rate-limited user notifications (download finished/failed, subtitles ready),
//! shown through [`Platform::notify`](super::platform::Platform::notify).
use super::platform::Notification;
use crate::app::App;
use std::sync::Arc;
use std::time::Duration;

/// Events collected into one notification.
#[derive(Default, Debug, PartialEq)]
pub struct Batch {
    pub done: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub subs: Vec<String>,
}

impl Batch {
    pub fn is_empty(&self) -> bool {
        self.done.is_empty() && self.failed.is_empty() && self.subs.is_empty()
    }

    /// (title, text, warning) for one balloon.
    pub fn render(&self) -> (String, String, bool) {
        let plural = |n: usize, one: &str, many: &str| {
            if n == 1 {
                one.to_string()
            } else {
                format!("{n} {many}")
            }
        };
        let mut parts = Vec::new();
        if !self.done.is_empty() {
            parts.push(plural(
                self.done.len(),
                "Download finished",
                "downloads finished",
            ));
        }
        if !self.failed.is_empty() {
            parts.push(plural(
                self.failed.len(),
                "Download failed",
                "downloads failed",
            ));
        }
        if !self.subs.is_empty() {
            parts.push(plural(
                self.subs.len(),
                "Subtitles ready",
                "subtitles ready",
            ));
        }
        let title = parts.join(", ");
        let mut lines: Vec<String> = Vec::new();
        let list = |v: &[String]| {
            let mut s = v.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            if v.len() > 3 {
                s.push_str(&format!(" and {} more", v.len() - 3));
            }
            s
        };
        if !self.done.is_empty() {
            lines.push(list(&self.done));
        }
        for (name, err) in self.failed.iter().take(2) {
            lines.push(format!("Failed: {name} ({err})"));
        }
        if !self.subs.is_empty() {
            lines.push(format!("Subtitles: {}", list(&self.subs)));
        }
        let mut text = lines.join("\n");
        if text.chars().count() > 250 {
            text = text.chars().take(247).collect::<String>() + "...";
        }
        (title, text, !self.failed.is_empty())
    }
}

/// Wait this long after the first event to batch others ("3 downloads finished").
const BATCH_WINDOW: Duration = Duration::from_secs(8);
/// Minimum gap between two notifications.
const MIN_GAP: Duration = Duration::from_secs(30);

fn item_name(app: &App, r: &crate::model::ItemRef) -> String {
    app.db
        .item(r)
        .ok()
        .flatten()
        .map(|i| i.display_name())
        .unwrap_or_else(|| format!("item {}", r.rating_key))
}

fn subtitle_counts(app: &App) -> std::collections::HashMap<(String, String), i64> {
    app.db
        .with(|c| {
            let mut st =
                c.prepare("SELECT server_id, rating_key, COUNT(*) FROM subtitles GROUP BY 1, 2")?;
            let rows = st.query_map([], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?;
            rows.collect()
        })
        .unwrap_or_default()
}

/// Watch the event bus and show batched, rate-limited notifications through the platform.
pub fn spawn_notifier(app: Arc<App>) {
    use crate::model::{AppEvent, DownloadState, ItemRef};
    tokio::spawn(async move {
        let mut rx = app.events.subscribe();
        let mut counts = subtitle_counts(&app);
        let mut batch = Batch::default();
        let mut flush_at: Option<tokio::time::Instant> = None;
        let mut last_shown: Option<tokio::time::Instant> = None;
        loop {
            let wait = async {
                match flush_at {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = app.shutdown.cancelled() => break,
                _ = wait => {
                    flush_at = None;
                    let b = std::mem::take(&mut batch);
                    if app.settings().notifications && !b.is_empty() {
                        let (title, text, warn) = b.render();
                        let n = Notification { title, text, warning: warn };
                        if app.platform.notify(&n) {
                            last_shown = Some(tokio::time::Instant::now());
                        } else {
                            tracing::debug!("notification not shown: {}: {}", n.title, n.text);
                        }
                    }
                }
                r = rx.recv() => {
                    let ev = match r {
                        Ok(ev) => ev,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    };
                    let added = match ev {
                        AppEvent::DownloadStateChanged { server_id, rating_key, state: DownloadState::Completed, .. } => {
                            batch.done.push(item_name(&app, &ItemRef { server_id, rating_key }));
                            true
                        }
                        AppEvent::DownloadStateChanged { server_id, rating_key, state: DownloadState::Failed, error, .. } => {
                            match error.as_deref() {
                                Some("removed") => false,
                                e => {
                                    let name = item_name(&app, &ItemRef { server_id, rating_key });
                                    batch.failed.push((name, e.unwrap_or("error").to_string()));
                                    true
                                }
                            }
                        }
                        AppEvent::SubtitlesChanged { server_id, rating_key } => {
                            let r = ItemRef { server_id, rating_key };
                            let downloaded = app.db.item(&r).ok().flatten().is_some_and(|i| i.local_path.is_some());
                            let n = app.db.subtitles(&r).map(|v| v.len() as i64).unwrap_or(0);
                            let key = (r.server_id.clone(), r.rating_key.clone());
                            let before = counts.insert(key, n).unwrap_or(0);
                            if downloaded && n > before {
                                batch.subs.push(item_name(&app, &r));
                                true
                            } else {
                                false
                            }
                        }
                        _ => false,
                    };
                    if added && flush_at.is_none() {
                        let mut t = tokio::time::Instant::now() + BATCH_WINDOW;
                        if let Some(l) = last_shown {
                            t = t.max(l + MIN_GAP);
                        }
                        flush_at = Some(t);
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn notification_batch_text() {
        let mut b = super::Batch::default();
        assert!(b.is_empty());
        b.done = vec!["A".into(), "B".into(), "C".into(), "D".into()];
        let (t, x, w) = b.render();
        assert_eq!(t, "4 downloads finished");
        assert_eq!(x, "A, B, C and 1 more");
        assert!(!w);
        b.failed.push(("E".into(), "HTTP 404".into()));
        b.subs.push("A".into());
        let (t, x, w) = b.render();
        assert_eq!(t, "4 downloads finished, Download failed, Subtitles ready");
        assert!(x.contains("Failed: E (HTTP 404)") && x.contains("Subtitles: A"));
        assert!(w);
    }

}
