use crate::{
    Home, ListEntry,
    catalog::{Action, Art, Page, Row},
    youtube::browse::{self, Page as TubePage},
};
use slint::{ModelRc, VecModel};

pub const VISIBLE: usize = 6;
pub const YOUTUBE: i32 = 3;

pub struct Frame {
    pub page: Page,
    pub title: String,
    pub rows: Vec<Row>,
    pub cursor: usize,
}

impl Frame {
    pub fn grid(&self) -> bool {
        self.page.youtube()
            && self
                .rows
                .iter()
                .any(|r| matches!(r.action, Action::Open(Page::Tube(TubePage::Detail(..)))))
    }

    pub fn visible(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter().skip(self.start()).take(VISIBLE)
    }
    fn new(page: Page, title: String) -> Self {
        Self {
            page,
            title,
            rows: vec![],
            cursor: 0,
        }
    }
    fn start(&self) -> usize {
        if self.grid() {
            return (self.cursor / 3).saturating_sub(1) * 3;
        }
        self.cursor
            .saturating_sub(2)
            .min(self.rows.len().saturating_sub(VISIBLE))
    }

    pub fn current(&self) -> Option<&Row> {
        self.rows.get(self.cursor)
    }

    pub fn replace(&mut self, rows: Vec<Row>) {
        // Keep focus on the same media when the previous download finishes.
        let previous = self.current().and_then(|r| r.film.as_ref());
        if self.page == Page::Updates {
            // When the download starts or finishes, focus the status instead
            // of moving an OK repeat onto Cancel.
            self.cursor = self
                .current()
                .and_then(|focused| rows.iter().position(|r| r.title == focused.title))
                .unwrap_or(0);
        } else if let Some(Action::Video(video)) = self.current().map(|r| &r.action) {
            self.cursor = rows
                .iter()
                .position(|r| matches!(&r.action, Action::Video(v) if v.path == video.path))
                .unwrap_or(0);
        } else if let Some(Action::Open(Page::Tube(TubePage::Detail(clip, _)))) =
            self.current().map(|r| &r.action)
        {
            self.cursor = rows
                .iter()
                .position(|r| {
                    matches!(&r.action,
                Action::Open(Page::Tube(TubePage::Detail(c,_))) if c.id==clip.id)
                })
                .unwrap_or(0);
        } else if matches!(self.page, Page::Queue | Page::Home)
            && let Some(old) = previous
            && let Some(index) = rows
                .iter()
                .position(|r| r.film.as_ref().is_some_and(|f| f.id == old.id))
        {
            self.cursor = index;
        }
        self.rows = rows;
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
    }
}

pub struct Navigation {
    pub tab: i32,
    pub selected: i32,
    pub sidebar: bool,
    pub frame: Frame,
    history: Vec<Frame>,
}

impl Default for Navigation {
    fn default() -> Self {
        Self {
            tab: 0,
            selected: 0,
            sidebar: false,
            frame: Frame::new(Page::Home, "Home".into()),
            history: vec![],
        }
    }
}

impl Navigation {
    pub fn root(&mut self, tab: i32) {
        let (page, title) = match tab {
            1 => (Page::Browse, "Browse"),
            2 => (Page::Queue, "Downloads"),
            YOUTUBE => (Page::YouTube, "YouTube"),
            4 => (Page::Settings, "Settings"),
            _ => (Page::Home, "Home"),
        };
        self.tab = tab;
        self.selected = tab;
        self.sidebar = false;
        self.history.clear();
        self.frame = Frame::new(page, title.into());
    }

    pub fn open(&mut self, page: Page, title: String) {
        // Replacing consecutive section pages would strand the user on large
        // libraries, so preserve the cursor on each previous "Next page".
        let title = if matches!(page, Page::Section {start, ..} if start > 0)
            || matches!(&page,Page::Tube(TubePage::Search(_,t)|TubePage::Subscriptions(t)|TubePage::Playlist(_,t)) if !t.is_empty())
        {
            self.frame.title.clone()
        } else {
            title
        };
        let old = std::mem::replace(&mut self.frame, Frame::new(page, title));
        self.history.push(old);
        self.sidebar = false;
    }

    pub fn back(&mut self) -> bool {
        if let Some(parent) = self.history.pop() {
            self.frame = parent;
            self.sidebar = false;
            true
        } else {
            false
        }
    }

    pub fn step(&mut self, delta: isize) {
        if self.sidebar {
            self.selected = (self.selected + delta as i32).clamp(0, 4);
        } else {
            self.frame.cursor = self
                .frame
                .cursor
                .saturating_add_signed(delta)
                .min(self.frame.rows.len().saturating_sub(1));
        }
    }

    pub fn grid_key(&mut self, key: &str) -> bool {
        if self.sidebar || !self.frame.grid() {
            return false;
        }
        let i = self.frame.cursor;
        match key {
            "left" if i.is_multiple_of(3) => {
                self.sidebar = true;
                self.selected = self.tab;
            }
            "left" => self.step(-1),
            "right" if i % 3 < 2 => self.step(1),
            "up" if i >= 3 => self.step(-3),
            "down" if (i / 3 + 1) * 3 < self.frame.rows.len() => self.step(3),
            "right" | "up" | "down" => {}
            _ => return false,
        }
        true
    }

    pub fn point_at(&mut self, index: usize, sidebar: bool) -> bool {
        if sidebar {
            if index > 4 {
                return false;
            }
            self.selected = index as i32;
        } else {
            let at = self.frame.start() + index;
            if index >= VISIBLE || at >= self.frame.rows.len() {
                return false;
            }
            self.frame.cursor = at;
        }
        self.sidebar = sidebar;
        true
    }

    #[cfg(test)]
    pub fn draw(&self, ui: &Home) -> Option<Art> {
        self.draw_with(ui, |_| None)
    }

    pub fn draw_with(
        &self,
        ui: &Home,
        thumbnail: impl Fn(&str) -> Option<slint::Image>,
    ) -> Option<Art> {
        let frame = &self.frame;
        ui.set_release_qr(frame.page == Page::Updates);
        let start = frame.start();
        let grid = frame.grid();
        ui.set_video_grid(grid);
        ui.set_show_shortcuts(
            grid && !self.sidebar
                && matches!(
                    self.action(),
                    Some(Action::Open(Page::Tube(TubePage::Detail(..))))
                ),
        );
        ui.set_sidebar(self.sidebar);
        ui.set_tab(self.tab);
        ui.set_selected_tab(self.selected);
        ui.set_heading(frame.title.clone().into());
        ui.set_selected((frame.cursor - start) as i32);
        ui.set_count(if frame.rows.is_empty() {
            "".into()
        } else {
            format!("{} / {}", frame.cursor + 1, frame.rows.len()).into()
        });
        let entries = frame
            .visible()
            .map(|r| ListEntry {
                video: matches!(r.action, Action::Open(Page::Tube(TubePage::Detail(..)))),
                thumb: match browse::thumb(&r.action) {
                    Some(Art::YouTube(id)) if grid => thumbnail(&id).unwrap_or_default(),
                    _ => Default::default(),
                },
                title: r.title.clone().into(),
                note: r.note.clone().into(),
                progress: r.progress,
            })
            .collect::<Vec<_>>();
        ui.set_entries(ModelRc::new(VecModel::from(entries)));
        let row = frame.current();
        if frame.page == Page::Updates {
            ui.set_youtube_preview(false);
            ui.set_preview(true);
            ui.set_feature_title("GitHub releases".into());
            ui.set_feature_meta("Scan for release notes and downloads".into());
            ui.set_description(row.map_or("", |r| r.description.as_str()).into());
            return Some(Art::GitHubRelease);
        }
        if frame.page.pairing() {
            ui.set_youtube_preview(false);
            ui.set_preview(true);
            ui.set_feature_title("Scan with your phone".into());
            ui.set_feature_meta("".into());
            ui.set_description("".into());
            return None;
        }
        let youtube = if self.sidebar {
            self.selected == YOUTUBE
        } else {
            frame.page.youtube()
                || matches!(
                    self.action(),
                    Some(Action::YouTube | Action::Open(Page::YouTube | Page::Tube(_)))
                )
        };
        ui.set_youtube_preview(youtube);
        if youtube {
            ui.set_preview(true);
            let row = row.filter(|_| !self.sidebar);
            let title = match &frame.page {
                Page::Tube(TubePage::Detail(clip, _)) if !self.sidebar => clip.title.as_str(),
                _ => row
                    .filter(|r| matches!(r.action, Action::Open(Page::Tube(TubePage::Detail(..)))))
                    .map_or("", |r| r.title.as_str()),
            };
            ui.set_feature_title(title.into());
            ui.set_feature_meta("".into());
            ui.set_description(row.map_or("", |r| r.description.as_str()).into());
            if grid {
                return None;
            }
            if let Page::Tube(TubePage::Detail(c, _)) = &frame.page
                && !self.sidebar
                && c.id != "tv_test_001"
            {
                return Some(Art::YouTube(c.id.clone()));
            }
            return row.and_then(|r| browse::thumb(&r.action));
        }
        let film = row.and_then(|r| r.film.as_ref());
        ui.set_preview(film.is_some());
        let (title, meta) = if let Some(f) = film {
            (f.title.as_str(), f.meta.as_str())
        } else if let Some(r) = row {
            (r.title.as_str(), r.note.as_str())
        } else {
            ("", "")
        };
        let description = row
            .filter(|r| !r.description.is_empty())
            .map(|r| &r.description)
            .or_else(|| film.map(|f| &f.description));
        ui.set_feature_title(title.into());
        ui.set_feature_meta(meta.into());
        ui.set_description(description.cloned().unwrap_or_default().into());
        film.and_then(|f| f.art.clone())
    }

    pub fn action(&self) -> Option<Action> {
        self.frame.current().map(|r| r.action.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_navigation_and_back_preserve_selection() {
        let mut n = Navigation::default();
        n.step(1);
        assert_eq!(n.frame.cursor, 0);
        n.sidebar = true;
        n.step(10);
        assert_eq!(n.selected, 4);
        n.root(1);
        n.frame.replace(
            (0..30)
                .map(|i| Row::new(i.to_string(), "", Action::Back))
                .collect(),
        );
        n.step(10);
        assert_eq!(n.frame.start(), 8);
        assert!(n.point_at(4, false));
        assert_eq!(n.frame.cursor, 12);
        assert!(!n.point_at(6, false));
        n.open(Page::Server("abc".into()), "Server".into());
        assert!(n.back());
        assert_eq!(n.frame.cursor, 12);
        assert!(!n.back());
        n.step(50);
        assert_eq!(n.frame.start(), 24);
        n.frame.replace(vec![]);
        assert_eq!(n.frame.cursor, 0);
    }
}
