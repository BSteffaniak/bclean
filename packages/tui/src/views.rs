//! The views of the UI and the state each keeps.
//!
//! Every view but the overview works on one shared scope: the directory the file list is in
//! ([`crate::App::cwd`]). Zooming the map into a folder, then switching to the type view,
//! shows that folder's types; going up in any view goes up in all of them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use bclean_model::{DashboardItem, ItemStatus};

/// A top-level view, switched with the number keys or the view bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum View {
    /// Disk usage, what is safe to clean, and where space goes.
    Overview,
    /// The directory browser.
    #[default]
    Files,
    /// A treemap of the scope.
    Map,
    /// The scope by file type.
    Types,
    /// The scope's children by age.
    Age,
    /// An icicle (flame) chart of the scope.
    Flame,
    /// The scope's size over time.
    Timeline,
    /// What is not safe yet, one decision at a time.
    Review,
}

impl View {
    /// Every view, in bar order (number keys 1–8).
    pub const ALL: [Self; 8] = [
        Self::Overview,
        Self::Files,
        Self::Map,
        Self::Types,
        Self::Age,
        Self::Flame,
        Self::Timeline,
        Self::Review,
    ];

    /// Display name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Files => "Files",
            Self::Map => "Map",
            Self::Types => "Types",
            Self::Age => "Age",
            Self::Flame => "Flame",
            Self::Timeline => "Timeline",
            Self::Review => "Review",
        }
    }

    /// Stable id (remembered between sessions).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Files => "files",
            Self::Map => "map",
            Self::Types => "types",
            Self::Age => "age",
            Self::Flame => "flame",
            Self::Timeline => "timeline",
            Self::Review => "review",
        }
    }

    /// The view with id `id`.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.id() == id)
    }

    /// Position in [`Self::ALL`].
    #[must_use]
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|v| *v == self).unwrap_or(0)
    }

    /// The next (or previous) view.
    #[must_use]
    pub fn cycle(self, backwards: bool) -> Self {
        let n = Self::ALL.len();
        let i = self.index();
        Self::ALL[if backwards {
            (i + n - 1) % n
        } else {
            (i + 1) % n
        }]
    }

    /// Whether the view works on the scope (shows breadcrumbs, zooms).
    #[must_use]
    pub const fn scoped(self) -> bool {
        !matches!(self, Self::Overview)
    }
}

/// What the map and the flame chart color by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorBy {
    /// Safe, in use, recent, needs review, or not reclaimable.
    #[default]
    Status,
    /// File family.
    Type,
    /// Classification kind.
    Kind,
    /// Time since last modified.
    Age,
}

impl ColorBy {
    /// Every mode, in cycle order.
    pub const ALL: [Self; 4] = [Self::Status, Self::Type, Self::Kind, Self::Age];

    /// Display name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Type => "file type",
            Self::Kind => "kind",
            Self::Age => "age",
        }
    }

    /// Stable id (remembered between sessions).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Type => "type",
            Self::Kind => "kind",
            Self::Age => "age",
        }
    }

    /// The mode with id `id`.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.id() == id)
    }

    /// The next mode.
    #[must_use]
    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|c| *c == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }
}

/// Map and flame chart state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapState {
    /// Dense cushions instead of labeled tiles.
    pub dense: bool,
    /// What colors mean.
    pub color: ColorBy,
    /// Levels drawn below the scope.
    pub depth: u8,
    /// Selected tile or bar.
    pub selected: Option<PathBuf>,
    /// Only files of this extension are lit (from the type view).
    pub highlight: Option<String>,
}

impl Default for MapState {
    fn default() -> Self {
        Self {
            dense: false,
            color: ColorBy::Status,
            depth: 3,
            selected: None,
            highlight: None,
        }
    }
}

/// Type view state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TypesState {
    /// Group by family instead of extension.
    pub families: bool,
    /// Selected type.
    pub cursor: usize,
    /// Selected file of the selected type.
    pub file: usize,
    /// The file list has focus.
    pub files_focused: bool,
}

/// Age view state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AgeState {
    /// Selected row (child of the scope; the last may be "N more").
    pub row: usize,
    /// Selected age bucket.
    pub col: usize,
    /// Selected file of the selected cell.
    pub file: usize,
    /// The file list has focus.
    pub files_focused: bool,
}

/// Timeline spans, in days.
pub const TIMELINE_SPANS: [u32; 4] = [7, 30, 90, 365];

/// Timeline state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineState {
    /// Index into [`TIMELINE_SPANS`].
    pub span: usize,
    /// Selected column (`None`: the latest).
    pub cursor: Option<usize>,
    /// Dragged range of columns.
    pub range: Option<(usize, usize)>,
}

impl Default for TimelineState {
    fn default() -> Self {
        Self {
            span: 1,
            cursor: None,
            range: None,
        }
    }
}

impl TimelineState {
    /// Days shown.
    #[must_use]
    pub const fn days(&self) -> u32 {
        TIMELINE_SPANS[if self.span < TIMELINE_SPANS.len() {
            self.span
        } else {
            1
        }]
    }
}

/// Review decisions, remembered between sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewMemory {
    /// Items kept, until the time (Unix seconds) they are asked about again.
    pub kept: BTreeMap<PathBuf, i64>,
    /// Items never to ask about again.
    pub ignored: BTreeSet<PathBuf>,
}

impl ReviewMemory {
    /// How long "keep" hides an item.
    pub const KEEP_SECS: i64 = 30 * 86_400;

    /// Whether `path` was decided on (kept and not yet due, or ignored), at `now`.
    #[must_use]
    pub fn decided(&self, path: &Path, now: i64) -> bool {
        self.ignored.contains(path) || self.kept.get(path).is_some_and(|until| *until > now)
    }

    /// Forgets kept items that are due again, at `now`.
    pub fn expire(&mut self, now: i64) {
        self.kept.retain(|_, until| *until > now);
    }
}

/// Review view state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReviewState {
    /// Position in the queue.
    pub cursor: usize,
    /// Include items in use and used recently, not only those needing a decision.
    pub everything: bool,
}

/// Status of every reclaimable item under a directory (see
/// [`crate::Backend::request_statuses`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatusData {
    /// The directory asked about.
    pub under: PathBuf,
    /// The idle window they were judged at.
    pub safe_after: Option<u64>,
    /// Items, largest first.
    pub items: Vec<DashboardItem>,
    /// Index into `items` by path.
    pub by_path: BTreeMap<PathBuf, usize>,
}

impl StatusData {
    /// Indexes `items`.
    #[must_use]
    pub fn new(under: PathBuf, safe_after: Option<u64>, items: Vec<DashboardItem>) -> Self {
        let by_path = items
            .iter()
            .enumerate()
            .map(|(i, item)| (item.path.clone(), i))
            .collect();
        Self {
            under,
            safe_after,
            items,
            by_path,
        }
    }

    /// The item at `path` or around it (a file inside a `target/`).
    #[must_use]
    pub fn item_at(&self, path: &Path) -> Option<&DashboardItem> {
        path.ancestors()
            .find_map(|p| self.by_path.get(p))
            .map(|&i| &self.items[i])
    }

    /// The status of the largest item inside `path` (a directory holding a `target/`), if any.
    #[must_use]
    pub fn inside(&self, path: &Path) -> Option<ItemStatus> {
        self.by_path
            .range(path.to_path_buf()..)
            .take_while(|(p, _)| p.starts_with(path))
            .take(256)
            .map(|(_, &i)| &self.items[i])
            .max_by_key(|item| item.size)
            .map(|item| item.status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, size: u64, status: ItemStatus) -> DashboardItem {
        DashboardItem {
            path: path.into(),
            size,
            status,
            ..DashboardItem::default()
        }
    }

    #[test]
    fn views_cycle_and_round_trip() {
        assert_eq!(View::Review.cycle(false), View::Overview);
        assert_eq!(View::Overview.cycle(true), View::Review);
        for view in View::ALL {
            assert_eq!(View::from_id(view.id()), Some(view));
        }
        assert_eq!(ColorBy::Age.next(), ColorBy::Status);
    }

    #[test]
    fn statuses_cover_paths_inside_and_around_items() {
        let data = StatusData::new(
            "/r".into(),
            None,
            vec![
                item("/r/p/target", 10, ItemStatus::Safe),
                item("/r/p/node_modules", 5, ItemStatus::Recent),
            ],
        );
        assert_eq!(
            data.item_at(Path::new("/r/p/target/debug/x"))
                .map(|i| i.size),
            Some(10)
        );
        assert_eq!(data.item_at(Path::new("/r/p/src")), None);
        assert_eq!(data.inside(Path::new("/r/p")), Some(ItemStatus::Safe));
        assert_eq!(data.inside(Path::new("/r/q")), None);
    }

    #[test]
    fn review_memory_expires_kept_items() {
        let mut memory = ReviewMemory::default();
        memory.kept.insert("/a".into(), 100);
        memory.ignored.insert("/b".into());
        assert!(memory.decided(Path::new("/a"), 50));
        assert!(!memory.decided(Path::new("/a"), 150));
        assert!(memory.decided(Path::new("/b"), 150));
        memory.expire(150);
        assert!(memory.kept.is_empty());
    }
}
