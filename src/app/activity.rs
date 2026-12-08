//! Download activity monitor: summarises the queue every couple of seconds and hands it to
//! [`Platform::download_activity`](super::platform::Platform::download_activity) when it
//! changes (Android drives its foreground job and progress notification from this).
use super::platform::DownloadActivity;
use crate::app::App;
use crate::model::{AppEvent, Download, DownloadState, ItemRef};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// Re-evaluate at least this often while active (progress / speed updates).
const TICK: Duration = Duration::from_secs(2);

/// Remembers which downloads belong to the current batch ("Downloading 2 of 5").
#[derive(Default, Debug)]
pub struct BatchCounter {
    ids: HashSet<i64>,
}

impl BatchCounter {
    /// Summarise `downloads`. `live(id)` gives (bytes received, speed) of running transfers,
    /// `title(d)` a display name, `blocked` why nothing can transfer right now.
    pub fn summarise(
        &mut self,
        downloads: &[Download],
        live: impl Fn(i64) -> Option<(u64, u64)>,
        title: impl Fn(&Download) -> String,
        blocked: Option<String>,
    ) -> DownloadActivity {
        let running: Vec<&Download> = downloads
            .iter()
            .filter(|d| d.state == DownloadState::Downloading)
            .collect();
        let queued = downloads
            .iter()
            .filter(|d| d.state == DownloadState::Queued)
            .count() as u32;
        let active = !running.is_empty() || queued > 0;
        if !active {
            self.ids.clear();
            return DownloadActivity {
                blocked: None,
                ..Default::default()
            };
        }
        for d in downloads {
            if matches!(d.state, DownloadState::Downloading | DownloadState::Queued) {
                self.ids.insert(d.id);
            }
        }
        // Forget batch members that were removed or paused by the user.
        self.ids.retain(|id| {
            downloads.iter().any(|d| {
                d.id == *id
                    && matches!(
                        d.state,
                        DownloadState::Downloading
                            | DownloadState::Queued
                            | DownloadState::Completed
                    )
            })
        });
        let finished = downloads
            .iter()
            .filter(|d| d.state == DownloadState::Completed && self.ids.contains(&d.id))
            .count() as u32;
        let total = self.ids.len() as u32;
        let (mut done, mut size, mut speed) = (0i64, 0i64, 0u64);
        for d in &running {
            let (b, s) = live(d.id).unwrap_or((d.bytes_done.max(0) as u64, 0));
            done += b as i64;
            size += d.bytes_total.unwrap_or(0);
            speed += s;
        }
        DownloadActivity {
            active,
            downloading: running.len() as u32,
            queued,
            batch_index: (finished + 1).min(total.max(1)),
            batch_total: total,
            title: running.first().map(|d| title(d)),
            bytes_done: done,
            bytes_total: size,
            speed_bps: speed,
            blocked: if running.is_empty() { blocked } else { None },
        }
    }
}

fn snapshot(app: &App, batch: &mut BatchCounter) -> DownloadActivity {
    let Ok(all) = app.db.downloads() else {
        return DownloadActivity::default();
    };
    let blocked = app.downloads.blocked_reason(app).map(str::to_string);
    batch.summarise(
        &all,
        |id| app.downloads.live_progress(id),
        |d| {
            let r = ItemRef {
                server_id: d.server_id.clone(),
                rating_key: d.rating_key.clone(),
            };
            app.db
                .item(&r)
                .ok()
                .flatten()
                .map(|i| i.display_name())
                .unwrap_or_else(|| format!("item {}", d.rating_key))
        },
        blocked,
    )
}

/// Push activity changes to the platform until shutdown (and a final idle state on exit).
pub fn spawn_monitor(app: Arc<App>) {
    tokio::spawn(async move {
        let mut rx = app.events.subscribe();
        let mut batch = BatchCounter::default();
        let mut last: Option<DownloadActivity> = None;
        loop {
            let a = snapshot(&app, &mut batch);
            if last.as_ref() != Some(&a) {
                app.platform.download_activity(&a);
                last = Some(a);
            }
            let deadline = tokio::time::Instant::now() + TICK;
            loop {
                tokio::select! {
                    _ = app.shutdown.cancelled() => {
                        app.platform.download_activity(&DownloadActivity::default());
                        return;
                    }
                    _ = tokio::time::sleep_until(deadline) => break,
                    ev = rx.recv() => match ev {
                        // State changes are shown right away; progress waits for the tick.
                        Ok(AppEvent::DownloadStateChanged { .. }) => break,
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => {
                            tokio::time::sleep_until(deadline).await;
                            break;
                        }
                    },
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dl(id: i64, state: DownloadState, done: i64, total: i64) -> Download {
        Download {
            id,
            server_id: "s".into(),
            rating_key: id.to_string(),
            state,
            priority: id,
            bytes_done: done,
            bytes_total: Some(total),
            etag: None,
            last_modified: None,
            error: None,
            attempts: 0,
            rule_id: None,
            created_at: 0,
            updated_at: 0,
            completed_at: None,
        }
    }

    #[test]
    fn batch_progress_counts_and_resets() {
        use DownloadState::*;
        let mut b = BatchCounter::default();
        let title = |d: &Download| format!("E{}", d.id);
        let mut v = vec![
            dl(1, Downloading, 10, 100),
            dl(2, Queued, 0, 100),
            dl(3, Queued, 0, 100),
            dl(9, Completed, 100, 100), // finished before this batch
        ];
        let a = b.summarise(&v, |_| Some((40, 1000)), title, None);
        assert!(a.active);
        assert_eq!((a.batch_index, a.batch_total), (1, 3));
        assert_eq!((a.downloading, a.queued), (1, 2));
        assert_eq!((a.bytes_done, a.bytes_total, a.speed_bps), (40, 100, 1000));
        assert_eq!(a.title.as_deref(), Some("E1"));

        v[0].state = Completed;
        v[1].state = Downloading;
        let a = b.summarise(&v, |_| None, title, None);
        assert_eq!((a.batch_index, a.batch_total), (2, 3));
        assert_eq!(a.bytes_done, 0);

        // Blocked: nothing running, queue waiting.
        v[1].state = Queued;
        let a = b.summarise(&v, |_| None, title, Some("Waiting for Wi-Fi".into()));
        assert!(a.active);
        assert_eq!(a.blocked.as_deref(), Some("Waiting for Wi-Fi"));
        assert_eq!(a.title, None);

        v[1].state = Completed;
        v[2].state = Completed;
        let a = b.summarise(&v, |_| None, title, Some("x".into()));
        assert_eq!(a, DownloadActivity::default());
        // A new batch starts from 1 again.
        v.push(dl(4, Queued, 0, 5));
        let a = b.summarise(&v, |_| None, title, None);
        assert_eq!((a.batch_index, a.batch_total), (1, 1));
    }
}
