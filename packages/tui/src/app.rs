//! Application state machine: everything except drawing.
//!
//! [`App`] owns the [`Backend`], applies [`BackendEvent`]s, and handles input. It is fully
//! testable without a terminal; the runtime glue in `program.rs` only forwards events to it and
//! asks `render.rs` to draw it.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bclean_model::{
    ActionSpec, AlertEvent, Classification, DashboardSummary, SAFE_AFTER_STEPS, SizeHistory,
    VolumeStats,
};
use bclean_tree::{EntryKind, NodeFlags, NodeId, SizeMode, Tree};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui_components::panel_group::PanelDividerMode;
use bmux_tui_components::panel_layout::{
    Fallback, Member, PanelLayout, PanelLayoutOptions, PanelSpec, Size, panel, row,
};
use bmux_tui_components::uniform_list::UniformListState;

use crate::analysis::{Analysis, AnalysisKey};
use crate::backend::{
    ActionOverride, Backend, BackendEvent, BackendStatus, CleanPlan, CleanReport, EventSink,
    ExecutionEvent, ItemOutcome, PlanRequest, SafeSelection, ScanProgress,
};
use crate::dashboard::{DashGroup, DashPanel, DashState};
use crate::hits::{Hits, Split, Target};
use crate::listing::{
    ClassStore, Lens, LensFilter, ListingCache, ListingKey, SortBy, SortSpec, top_level_paths,
};
use crate::views::{
    AgeState, MapState, ReviewMemory, ReviewState, StatusData, TimelineState, TypesState,
};

/// Where to land in a tree requested with [`Backend::open_root`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingPosition {
    root: PathBuf,
    cwd: PathBuf,
    selected: Option<PathBuf>,
}

/// Start-up options for the UI.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // independent start-up switches
pub struct TuiOptions {
    /// Title shown in the header.
    pub title: String,
    /// Start in apparent-size mode instead of allocated.
    pub apparent: bool,
    /// Show dotfiles.
    pub show_hidden: bool,
    /// Initial lens.
    pub lens: Lens,
    /// Initial sort.
    pub sort: SortSpec,
    /// Start on the dashboard instead of the browser.
    pub start_on_dashboard: bool,
    /// Directory to open once the first tree arrives (inside the scan root), if not the root.
    pub initial_path: Option<PathBuf>,
    /// Treat mount points as boundaries instead of opening their drives (`-x`).
    pub one_filesystem: bool,
    /// Minimum interval between frames (`None` = unthrottled).
    pub frame_interval: Option<Duration>,
    /// Idle window "safe to clean" starts with (`None`: each rule's thresholds); callers
    /// remember the last one ([`crate::TuiExit::safe_after`]).
    pub safe_after: Option<u64>,
    /// View to start in (overrides `start_on_dashboard`); callers remember the last one.
    pub view: Option<View>,
    /// Map and flame chart settings to start with (style, colors); callers remember them.
    pub map: MapState,
    /// Review decisions made in earlier sessions.
    pub review: ReviewMemory,
    /// The last complete dashboard summary of an earlier session, shown (marked as such)
    /// until a current one arrives; callers remember [`crate::TuiExit::dashboard`].
    pub dashboard: Option<Box<DashboardSummary>>,
}

impl Default for TuiOptions {
    fn default() -> Self {
        Self {
            title: "bclean".to_owned(),
            apparent: false,
            show_hidden: true,
            lens: Lens::All,
            sort: SortSpec::default(),
            start_on_dashboard: false,
            initial_path: None,
            one_filesystem: false,
            frame_interval: Some(Duration::from_millis(16)),
            safe_after: None,
            view: None,
            map: MapState::default(),
            review: ReviewMemory::default(),
            dashboard: None,
        }
    }
}

pub use crate::views::View;

/// Severity of the transient status message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageLevel {
    /// Informational.
    Info,
    /// Something went well.
    Success,
    /// Something needs attention.
    Warning,
    /// Something failed.
    Error,
}

/// Live state of a plan execution (and its final report).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecState {
    /// The plan being executed.
    pub plan: CleanPlan,
    /// Dry run?
    pub dry_run: bool,
    /// Outcome per plan item, once finished.
    pub outcomes: Vec<Option<ItemOutcome>>,
    /// Item in progress.
    pub current: Option<usize>,
    /// Entries removed so far by the item in progress, and how many it holds (if known).
    pub current_progress: Option<(u64, Option<u64>)>,
    /// Final report.
    pub report: Option<CleanReport>,
    /// Cancellation requested.
    pub cancel_requested: bool,
}

impl ExecState {
    fn new(plan: CleanPlan, dry_run: bool) -> Self {
        let outcomes = vec![None; plan.items.len()];
        Self {
            plan,
            dry_run,
            outcomes,
            current: None,
            current_progress: None,
            report: None,
            cancel_requested: false,
        }
    }

    /// Number of finished items.
    #[must_use]
    pub fn finished(&self) -> usize {
        self.outcomes.iter().filter(|o| o.is_some()).count()
    }

    /// Estimated bytes of the items completed so far, plus the share of the item in progress
    /// already removed (by entry count).
    #[must_use]
    pub fn done_estimated_bytes(&self) -> u64 {
        let finished = self
            .outcomes
            .iter()
            .zip(&self.plan.items)
            .filter(|(o, _)| matches!(o, Some(ItemOutcome::Done { .. })))
            .map(|(_, item)| item.estimated_bytes)
            .fold(0, u64::saturating_add);
        finished.saturating_add(self.current_estimated_bytes())
    }

    /// Estimated bytes already removed by the item in progress.
    fn current_estimated_bytes(&self) -> u64 {
        let (Some(index), Some((removed, Some(entries)))) = (self.current, self.current_progress)
        else {
            return 0;
        };
        let Some(item) = self.plan.items.get(index) else {
            return 0;
        };
        let removed = removed.min(entries);
        u64::try_from(
            u128::from(item.estimated_bytes) * u128::from(removed) / u128::from(entries.max(1)),
        )
        .unwrap_or(u64::MAX)
    }
}

/// Modal overlays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modal {
    /// Key bindings.
    Help {
        /// Scroll offset.
        scroll: usize,
    },
    /// Waiting for the backend to build a plan.
    PlanPending {
        /// Request id.
        request_id: u64,
        /// Requested paths.
        paths: Vec<PathBuf>,
        /// Requested action override.
        action: ActionOverride,
        /// Items left out of the plan being rebuilt, carried over to it.
        excluded: BTreeSet<PathBuf>,
    },
    /// Choosing the clean-safe idle window, each with what it would clean.
    WindowPicker {
        /// Highlighted entry of [`SAFE_AFTER_STEPS`].
        cursor: usize,
    },
    /// Plan review: a list of the items, the highlighted one's details, and confirmation.
    PlanPreview {
        /// The plan.
        plan: CleanPlan,
        /// Paths it was built from (to rebuild with another action).
        paths: Vec<PathBuf>,
        /// Action override used.
        action: ActionOverride,
        /// Highlighted item.
        cursor: usize,
        /// Items left out (space toggles); only the others run.
        excluded: BTreeSet<PathBuf>,
    },
    /// Execution progress, then the report.
    Execution(ExecState),
    /// Actions for one path, opened with a right click.
    Menu(Menu),
}

/// The context menu (see [`Modal::Menu`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    /// The path it acts on.
    pub path: PathBuf,
    /// Where it was opened (terminal cell).
    pub at: (u16, u16),
    /// Its entries.
    pub items: Vec<crate::mouse::MenuAction>,
    /// Highlighted entry.
    pub cursor: usize,
}

/// Outcome of handling one input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handled {
    /// Nothing changed.
    Ignored,
    /// State changed; redraw.
    Redraw,
    /// Leave the UI.
    Quit,
}

/// The whole UI state.
#[allow(clippy::struct_excessive_bools)] // independent view toggles, not a state machine
pub struct App<B: Backend> {
    pub(crate) backend: B,
    pub(crate) options: TuiOptions,
    pub(crate) tree: Option<Arc<Tree>>,
    pub(crate) tree_gen: u64,
    pub(crate) pending_tree: Option<(Arc<Tree>, Option<ClassStore>)>,
    pub(crate) progress: Option<ScanProgress>,
    pub(crate) classes: ClassStore,
    pub(crate) cache: ListingCache,
    pub(crate) view: View,
    pub(crate) lens: Lens,
    pub(crate) sort: SortSpec,
    pub(crate) apparent: bool,
    pub(crate) show_hidden: bool,
    pub(crate) filter: String,
    pub(crate) filter_editing: bool,
    pub(crate) cwd: NodeId,
    pub(crate) rows: UniformListState,
    pub(crate) lens_rows: BTreeMap<Lens, UniformListState>,
    pub(crate) marked: BTreeSet<PathBuf>,
    pub(crate) modal: Option<Modal>,
    pub(crate) volumes: Vec<VolumeStats>,
    pub(crate) alerts: Vec<AlertEvent>,
    pub(crate) dashboard: Option<Box<DashboardSummary>>,
    /// The summary shown is from an earlier session (no current one has arrived yet).
    pub(crate) dash_cached: bool,
    /// Roots the backend is still loading; while the summary shown covered them, it is kept
    /// instead of the partial one.
    pub(crate) dash_loading: Vec<PathBuf>,
    pub(crate) dash: DashState,
    /// Idle time after which the dashboard counts items as unused (`None`: the rules'
    /// thresholds), chosen with `i`.
    pub(crate) safe_after: Option<u64>,
    /// The open (or pending) plan is the clean-safe plan, rebuilt for a new `safe_after`.
    pub(crate) safe_plan: bool,
    /// The open clean-safe plan covers only what is under this directory.
    pub(crate) safe_under: Option<PathBuf>,
    /// Kind/category restriction of flat lenses (from a dashboard drill-down).
    pub(crate) lens_filter: Option<LensFilter>,
    initial_path: Option<PathBuf>,
    /// Roots browsed before the current one, each with the mount point that was opened from it
    /// (go up from a drive's top returns there).
    root_stack: Vec<(PathBuf, PathBuf)>,
    /// Position to take once the tree rooted at `.root` arrives (after [`Backend::open_root`]).
    pending_position: Option<PendingPosition>,
    pub(crate) status: Option<BackendStatus>,
    pub(crate) message: Option<(String, MessageLevel)>,
    pub(crate) expanding: BTreeSet<PathBuf>,
    pub(crate) enter_after_expand: Option<PathBuf>,
    requested: BTreeSet<PathBuf>,
    next_request_id: u64,
    /// Rows available to the list in the last frame (for paging).
    pub(crate) viewport_rows: usize,
    /// Where the browser rows were painted, in terminal coordinates (set by the renderer).
    pub(crate) list_area: Rect,
    /// Animation counter.
    pub(crate) tick: u64,
    /// The UI's own event sink (for its worker threads).
    pub(crate) sink: EventSink,
    /// Mouse targets of the frame being painted.
    pub(crate) hits: RefCell<Hits>,
    /// Mouse targets of the last painted frame (input is routed against these).
    pub(crate) frame_hits: Hits,
    /// Layer of the interaction regions being painted (modals paint above).
    pub(crate) hit_layer: Cell<i16>,
    /// Target under the mouse pointer.
    pub(crate) hover: Option<Target>,
    /// Last click (for double clicks).
    pub(crate) last_click: Option<(Target, Instant)>,
    /// Drag in progress.
    pub(crate) drag: Option<crate::mouse::Drag>,
    /// Row a shift-click range starts from.
    pub(crate) anchor: Option<usize>,
    /// Divider positions (percent of the width left of them).
    pub(crate) splits: Splits,
    pub(crate) map: MapState,
    pub(crate) types: TypesState,
    pub(crate) age: AgeState,
    pub(crate) timeline: TimelineState,
    pub(crate) review: ReviewState,
    pub(crate) memory: ReviewMemory,
    /// Type and age breakdown of the scope.
    pub(crate) analysis: Option<Arc<Analysis>>,
    /// Breakdown being computed, and when it started.
    pub(crate) analysis_pending: Option<(AnalysisKey, Instant)>,
    /// Status of every reclaimable item under the browsed root.
    pub(crate) statuses: Option<StatusData>,
    /// When statuses were last requested, and for which window.
    pub(crate) statuses_requested: Option<(Instant, Option<u64>, PathBuf)>,
    /// Size history for the timeline, and what was asked for.
    pub(crate) history: Option<Box<SizeHistory>>,
    pub(crate) history_requested: Option<(Vec<PathBuf>, i64, Instant)>,
    /// Tiles or bars of the last map or flame chart drawn (for moving with the arrow keys).
    pub(crate) node_layout: Vec<(Rect, PathBuf)>,
    /// Columns of the last timeline drawn.
    pub(crate) node_layout_width: usize,
}

/// A panel on one side of a draggable divider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PanelKey {
    /// The overview's left column (largest items, growth).
    OverviewLeft,
    /// The overview's right column (projects, activity).
    OverviewRight,
    /// The file list.
    Listing,
    /// The explain panel docked beside the file list.
    Explain,
    /// The type view's list of types.
    TypeList,
    /// The type view's largest files.
    TypeFiles,
}

/// The resizable splits, one panel layout per divider: sizes, minimum widths and the explain
/// panel's narrow-terminal fallback come from bmux's `panel_layout`.
#[derive(Debug, Clone)]
pub struct Splits {
    /// Overview columns.
    pub overview: PanelLayout<PanelKey>,
    /// File list vs explain panel. The explain panel is present while it is open, docks on
    /// terminals at least 120 columns wide and is an overlay (a modal) below that.
    pub explain: PanelLayout<PanelKey>,
    /// Type list vs its files.
    pub types: PanelLayout<PanelKey>,
}

/// Minimum terminal width at which the explain panel docks to the right instead of a modal.
const DOCK_EXPLAIN_WIDTH: u16 = 120;

impl Splits {
    /// The layout behind `split`.
    pub const fn layout_mut(&mut self, split: Split) -> &mut PanelLayout<PanelKey> {
        match split {
            Split::Overview => &mut self.overview,
            Split::Explain => &mut self.explain,
            Split::Types => &mut self.types,
        }
    }

    /// Whether the explain panel is open (docked or as a modal).
    #[must_use]
    pub fn explain_open(&self) -> bool {
        self.explain.is_present(&PanelKey::Explain)
    }

    /// Opens or closes the explain panel.
    pub fn set_explain_open(&mut self, open: bool) {
        self.explain.set_present(&PanelKey::Explain, open);
    }

    /// Moves `split`'s divider to column `x` of `area` (where it was drawn), within both
    /// sides' minimum widths. Returns whether it moved.
    pub fn drag(&mut self, split: Split, area: Rect, x: u16) -> bool {
        let layout = self.layout_mut(split);
        let Some(at) = layout.arrange_in(area).dividers.first().map(|d| d.rect.x) else {
            return false;
        };
        let moved = layout
            .resize_divider(0, i32::from(x) - i32::from(at))
            .is_ok();
        // Nothing reads the events: sizes are not saved.
        let _ = layout.drain_events();
        moved
    }
}

impl Default for Splits {
    fn default() -> Self {
        let mut explain = side_by_side(
            panel(PanelKey::Listing).fill(),
            panel(PanelKey::Explain).size(Size::percent(40)),
        )
        .with_spec(&PanelKey::Listing, PanelSpec::new().min_width(40))
        .with_spec(
            &PanelKey::Explain,
            PanelSpec::new()
                .min_width(30)
                .hide_below(DOCK_EXPLAIN_WIDTH)
                .fallback(Fallback::Overlay),
        );
        explain.set_present(&PanelKey::Explain, false);
        Self {
            overview: side_by_side(
                panel(PanelKey::OverviewLeft).size(Size::percent(55)),
                panel(PanelKey::OverviewRight).fill(),
            )
            .with_spec(&PanelKey::OverviewLeft, PanelSpec::new().min_width(24))
            .with_spec(&PanelKey::OverviewRight, PanelSpec::new().min_width(24)),
            explain,
            types: side_by_side(
                panel(PanelKey::TypeList).size(Size::percent(55)),
                panel(PanelKey::TypeFiles).fill(),
            )
            .with_spec(&PanelKey::TypeList, PanelSpec::new().min_width(24))
            .with_spec(&PanelKey::TypeFiles, PanelSpec::new().min_width(24)),
        }
    }
}

/// Two bordered panels side by side; the divider is the right panel's left border.
fn side_by_side(left: Member<PanelKey>, right: Member<PanelKey>) -> PanelLayout<PanelKey> {
    PanelLayout::new(row([left, right])).with_options(PanelLayoutOptions {
        divider_mode: PanelDividerMode::Overlay {
            before: 0,
            after: 1,
        },
        ..PanelLayoutOptions::default()
    })
}

impl<B: Backend> App<B> {
    /// Creates the app and starts the backend with `sink`.
    pub fn new(mut backend: B, options: TuiOptions, sink: EventSink) -> Self {
        let ui_sink = sink.clone();
        backend.start(sink);
        backend.set_safe_after(options.safe_after);
        backend.refresh_dashboard();
        let initial_path = options.initial_path.clone();
        let safe_after = options.safe_after;
        let map = options.map.clone();
        let cached_dashboard = options.dashboard.clone();
        let mut memory = options.review.clone();
        memory.expire(crate::analysis::unix_now());
        let view = options.view.unwrap_or(if options.start_on_dashboard {
            View::Overview
        } else {
            View::Files
        });
        Self {
            backend,
            view,
            lens: options.lens,
            sort: options.sort,
            apparent: options.apparent,
            show_hidden: options.show_hidden,
            options,
            tree: None,
            tree_gen: 0,
            pending_tree: None,
            progress: None,
            classes: ClassStore::default(),
            cache: ListingCache::default(),
            filter: String::new(),
            filter_editing: false,
            cwd: NodeId::ROOT,
            rows: UniformListState::new(),
            lens_rows: BTreeMap::new(),
            marked: BTreeSet::new(),
            modal: None,
            volumes: Vec::new(),
            alerts: Vec::new(),
            dash_cached: cached_dashboard.is_some(),
            dashboard: cached_dashboard,
            dash_loading: Vec::new(),
            safe_after,
            safe_plan: false,
            safe_under: None,
            dash: DashState::default(),
            lens_filter: None,
            initial_path,
            root_stack: Vec::new(),
            pending_position: None,
            status: None,
            message: None,
            expanding: BTreeSet::new(),
            enter_after_expand: None,
            requested: BTreeSet::new(),
            next_request_id: 1,
            viewport_rows: 20,
            list_area: Rect::new(0, 0, 0, 0),
            tick: 0,
            sink: ui_sink,
            hits: RefCell::new(Hits::default()),
            frame_hits: Hits::default(),
            hit_layer: Cell::new(0),
            hover: None,
            last_click: None,
            drag: None,
            anchor: None,
            splits: Splits::default(),
            map,
            types: TypesState::default(),
            age: AgeState::default(),
            timeline: TimelineState::default(),
            review: ReviewState::default(),
            memory,
            analysis: None,
            analysis_pending: None,
            statuses: None,
            statuses_requested: None,
            history: None,
            history_requested: None,
            node_layout: Vec::new(),
            node_layout_width: 0,
        }
    }

    /// Map and flame chart settings (to remember between sessions).
    #[must_use]
    pub const fn map_state(&self) -> &MapState {
        &self.map
    }

    /// Review decisions (to remember between sessions).
    #[must_use]
    pub const fn review_memory(&self) -> &ReviewMemory {
        &self.memory
    }

    /// The clean-safe idle window (`None`: each rule's thresholds).
    #[must_use]
    pub const fn safe_after(&self) -> Option<u64> {
        self.safe_after
    }

    /// The backend (for tests and integration).
    pub const fn backend(&self) -> &B {
        &self.backend
    }

    /// Mutable backend access.
    pub const fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Current tree, if any has arrived.
    #[must_use]
    pub fn tree(&self) -> Option<&Tree> {
        self.tree.as_deref()
    }

    /// Current directory.
    #[must_use]
    pub const fn cwd(&self) -> NodeId {
        self.cwd
    }

    /// Current lens.
    #[must_use]
    pub const fn lens(&self) -> Lens {
        self.lens
    }

    /// Current view.
    #[must_use]
    pub const fn view(&self) -> View {
        self.view
    }

    /// Open modal, if any.
    #[must_use]
    pub const fn modal(&self) -> Option<&Modal> {
        self.modal.as_ref()
    }

    /// Marked paths.
    #[must_use]
    pub const fn marked(&self) -> &BTreeSet<PathBuf> {
        &self.marked
    }

    /// Size mode in effect.
    #[must_use]
    pub const fn size_mode(&self) -> SizeMode {
        if self.apparent {
            SizeMode::Apparent
        } else {
            SizeMode::Allocated
        }
    }

    /// Classification of a node, if known.
    #[must_use]
    pub fn classification(&self, id: NodeId) -> Option<&Classification> {
        self.classes.get(id).map(AsRef::as_ref)
    }

    pub(crate) fn listing_key(&self) -> ListingKey {
        let class_sensitive = self.lens.is_flat() || self.sort.by == SortBy::Score;
        ListingKey {
            dir: self.cwd,
            lens: self.lens,
            sort: self.sort,
            apparent: self.apparent,
            show_hidden: self.show_hidden,
            filter: self.filter.clone(),
            class_filter: if self.lens.is_flat() {
                self.lens_filter.clone()
            } else {
                None
            },
            tree_gen: self.tree_gen,
            class_gen: if class_sensitive {
                self.classes.generation()
            } else {
                0
            },
        }
    }

    /// Rows of the current list (cached).
    pub fn listing(&mut self) -> Arc<Vec<NodeId>> {
        let Some(tree) = self.tree.clone() else {
            return Arc::new(Vec::new());
        };
        let key = self.listing_key();
        self.cache.get(&key, &tree, &self.classes)
    }

    /// Selected node of the current list.
    pub fn selected(&mut self) -> Option<NodeId> {
        let listing = self.listing();
        listing.get(self.rows.selected).copied()
    }

    pub(crate) fn clamp_rows(&mut self) {
        let len = self.listing().len();
        self.rows.clamp(len, self.viewport_rows);
    }

    pub(crate) fn select_node(&mut self, id: NodeId) {
        let listing = self.listing();
        if let Some(index) = listing.iter().position(|n| *n == id) {
            self.rows.selected = index;
        }
        self.clamp_rows();
    }

    pub(crate) fn info(&mut self, text: impl Into<String>, level: MessageLevel) {
        self.message = Some((text.into(), level));
    }

    // ----- backend events ---------------------------------------------------------------------

    /// Applies one backend event.
    pub fn apply(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::Tree(tree) => self.receive_tree(tree, None),
            BackendEvent::Reloaded { tree, classes } => self.receive_tree(tree, Some(classes)),
            BackendEvent::Progress(progress) => {
                if !progress.running {
                    self.expanding.clear();
                }
                self.progress = Some(progress);
            }
            BackendEvent::Expanded { path, subtree } => self.apply_expanded(&path, &subtree),
            BackendEvent::Classifications(items) => {
                self.classes.insert(self.tree.as_deref(), items);
            }
            BackendEvent::Plan(plan) => self.apply_plan(plan),
            BackendEvent::Execution(event) => self.apply_execution(event),
            BackendEvent::Dashboard(summary) => self.receive_dashboard(summary),
            BackendEvent::Volumes(volumes) => self.volumes = volumes,
            BackendEvent::Alerts(alerts) => self.alerts = alerts,
            BackendEvent::Status(status) => self.status = Some(status),
            BackendEvent::Statuses {
                under,
                safe_after,
                items,
            } => self.statuses = Some(StatusData::new(under, safe_after, items)),
            BackendEvent::History(history) => self.history = Some(history),
            BackendEvent::Analysis(analysis) => {
                if self
                    .analysis_pending
                    .as_ref()
                    .is_some_and(|(key, _)| Some(key) == analysis.key.as_ref())
                {
                    self.analysis_pending = None;
                }
                self.analysis = Some(analysis);
            }
            BackendEvent::Error(error) => {
                if let Some(Modal::PlanPending { .. }) = self.modal {
                    self.modal = None;
                }
                self.info(error, MessageLevel::Error);
            }
        }
        self.clamp_rows();
        self.request_visible_classifications();
        self.sync_view_data();
    }

    /// Takes a new dashboard summary, unless it is partial (roots still loading) and the
    /// one shown covers what it misses: then the shown numbers stay, marked as updating, and
    /// the dashboard no longer empties for the minute a restarted daemon takes to load.
    pub(crate) fn receive_dashboard(&mut self, summary: Box<DashboardSummary>) {
        self.dash_loading.clone_from(&summary.loading);
        let keep = self.dashboard.as_deref().is_some_and(|shown| {
            summary
                .loading
                .iter()
                .any(|root| shown.roots.iter().any(|r| &r.path == root))
        });
        if keep {
            return;
        }
        self.dash_cached = false;
        self.dash.clamp(&summary);
        self.dashboard = Some(summary);
    }

    /// The last complete summary (to show at the next start).
    #[must_use]
    pub fn complete_dashboard(&self) -> Option<&DashboardSummary> {
        self.dashboard
            .as_deref()
            .filter(|d| d.loading.is_empty() && !self.dash_cached)
    }

    pub(crate) const fn defer_tree_updates(&self) -> bool {
        matches!(
            self.modal,
            Some(Modal::PlanPreview { .. } | Modal::Execution(_) | Modal::PlanPending { .. })
        )
    }

    /// Applies a new tree (with its classifications, already indexed against it), or keeps
    /// it for later while a plan or execution is shown.
    pub(crate) fn receive_tree(&mut self, tree: Arc<Tree>, classes: Option<ClassStore>) {
        if !self.defer_tree_updates() {
            self.replace_tree(tree, classes);
            return;
        }
        // Classifications held back with an older tree are indexed against this one.
        let classes = classes.or_else(|| {
            let (_, mut held) = self.pending_tree.take()?;
            held.as_mut()?.reindex(&tree);
            held
        });
        self.pending_tree = Some((tree, classes));
    }

    pub(crate) fn replace_tree(&mut self, tree: Arc<Tree>, classes: Option<ClassStore>) {
        let (cwd_path, selected_path) = match self.pending_position.take() {
            Some(pending) if pending.root == tree.root_path() => {
                if self
                    .message
                    .as_ref()
                    .is_some_and(|(text, _)| text.starts_with("opening "))
                {
                    self.message = None;
                }
                self.lens_rows.clear();
                (Some(pending.cwd), pending.selected)
            }
            pending => {
                // A late update of the previous root: keep waiting for the requested one.
                self.pending_position = pending;
                self.capture_position()
            }
        };
        let current = Arc::clone(&tree);
        self.tree = Some(tree);
        let indexed = classes.is_some();
        if let Some(classes) = classes {
            let previous = self.classes.adopt(classes);
            // Freeing `/`'s classifications takes ~25ms: not on the UI thread.
            if !previous.is_empty() {
                std::thread::spawn(move || drop(previous));
            }
            self.requested.clear();
        }
        self.on_tree_changed(cwd_path, selected_path, indexed);
        let tree = current;
        if let Some(path) = self.initial_path.take()
            && let Some((id, _)) = tree.find_nearest(&path)
        {
            let id = if tree.kind(id) == EntryKind::Dir {
                id
            } else {
                tree.parent(id).unwrap_or(NodeId::ROOT)
            };
            self.enter_dir(id);
        }
        self.resolve_expansions();
    }

    /// Settles expansions that a new tree completed. The daemon backend reports an expansion
    /// only by publishing the updated tree (no [`BackendEvent::Expanded`]), so without this the
    /// directory stayed "expanding…" forever and was never entered.
    pub(crate) fn resolve_expansions(&mut self) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let before = self.expanding.len();
        self.expanding.retain(|path| {
            tree.find(path).is_some_and(|id| {
                tree.flags(id).contains(NodeFlags::SUMMARIZED) && !tree.has_children(id)
            })
        });
        if self.expanding.len() == before {
            return;
        }
        if self
            .message
            .as_ref()
            .is_some_and(|(text, _)| text.starts_with("expanding "))
        {
            self.message = None;
        }
        if let Some(path) = self.enter_after_expand.take() {
            if self.expanding.contains(&path) {
                self.enter_after_expand = Some(path);
            } else if let Some(id) = tree.find(&path)
                && tree.kind(id) == EntryKind::Dir
            {
                self.filter.clear();
                self.enter_dir(id);
            }
        }
    }

    pub(crate) fn capture_position(&mut self) -> (Option<PathBuf>, Option<PathBuf>) {
        let selected = self.selected();
        let Some(tree) = self.tree.as_deref() else {
            return (None, None);
        };
        let cwd = tree.contains(self.cwd).then(|| tree.path(self.cwd));
        let selected = selected
            .filter(|id| tree.contains(*id))
            .map(|id| tree.path(id));
        (cwd, selected)
    }

    /// Re-establishes the position after the tree changed, re-indexing the classifications
    /// against it unless they came `indexed` with it.
    pub(crate) fn on_tree_changed(
        &mut self,
        cwd_path: Option<PathBuf>,
        selected_path: Option<PathBuf>,
        indexed: bool,
    ) {
        self.tree_gen += 1;
        self.cache.clear();
        let Some(tree) = self.tree.clone() else {
            return;
        };
        if !indexed {
            self.classes.reindex(&tree);
        }
        self.cwd = cwd_path
            .and_then(|p| tree.find_nearest(&p))
            .map_or(NodeId::ROOT, |(id, _)| id);
        if tree.kind(self.cwd) != EntryKind::Dir {
            self.cwd = tree.parent(self.cwd).unwrap_or(NodeId::ROOT);
        }
        if let Some(id) = selected_path.and_then(|p| tree.find(&p)) {
            self.select_node(id);
        } else {
            self.clamp_rows();
        }
    }

    pub(crate) fn apply_expanded(&mut self, path: &Path, subtree: &Arc<Tree>) {
        self.expanding.remove(path);
        let (cwd_path, selected_path) = self.capture_position();
        let Some(tree_arc) = self.tree.as_mut() else {
            return;
        };
        let tree = Arc::make_mut(tree_arc);
        match tree.find(path) {
            Some(NodeId::ROOT) => {
                *tree_arc = Arc::clone(subtree);
            }
            Some(id) => {
                let parent = tree.parent(id).unwrap_or(NodeId::ROOT);
                tree.remove_subtree(id);
                tree.graft(parent, subtree);
            }
            None => {
                self.info(
                    format!("expanded path not in tree: {}", path.display()),
                    MessageLevel::Warning,
                );
                return;
            }
        }
        self.on_tree_changed(cwd_path, selected_path, false);
        if self.enter_after_expand.as_deref() == Some(path) {
            self.enter_after_expand = None;
            if let Some(id) = self.tree.as_deref().and_then(|t| t.find(path)) {
                self.enter_dir(id);
            }
        }
    }

    pub(crate) fn apply_plan(&mut self, plan: CleanPlan) {
        let Some(Modal::PlanPending {
            request_id,
            paths,
            action,
            excluded,
        }) = self.modal.take()
        else {
            return; // cancelled or stale
        };
        if plan.request_id != request_id {
            self.modal = Some(Modal::PlanPending {
                request_id,
                paths,
                action,
                excluded,
            });
            return;
        }
        // A clean-safe plan was asked for by window, not paths: rebuilding it with another
        // action keeps exactly these items.
        let paths = if self.safe_plan {
            plan.items.iter().map(|i| i.path.clone()).collect()
        } else {
            paths
        };
        self.modal = Some(Modal::PlanPreview {
            plan,
            paths,
            action,
            cursor: 0,
            excluded,
        });
    }

    pub(crate) fn apply_execution(&mut self, event: ExecutionEvent) {
        let Some(Modal::Execution(exec)) = self.modal.as_mut() else {
            return;
        };
        match event {
            ExecutionEvent::Started { .. } => {}
            ExecutionEvent::ItemStarted { index } => {
                exec.current = Some(index);
                exec.current_progress = None;
            }
            ExecutionEvent::ItemProgress {
                index,
                removed,
                entries,
            } => {
                if exec.current == Some(index) {
                    exec.current_progress = Some((removed, entries));
                }
            }
            ExecutionEvent::ItemFinished { index, outcome } => {
                let done = matches!(outcome, ItemOutcome::Done { .. }) && !exec.dry_run;
                let path = exec.plan.items.get(index).map(|item| item.path.clone());
                if let Some(slot) = exec.outcomes.get_mut(index) {
                    *slot = Some(outcome);
                }
                if exec.current == Some(index) {
                    exec.current = None;
                    exec.current_progress = None;
                }
                if done && let Some(path) = path {
                    self.remove_path_locally(&path);
                }
            }
            ExecutionEvent::Finished(report) => {
                exec.current = None;
                exec.current_progress = None;
                exec.report = Some(report);
                self.backend.refresh_dashboard();
                self.statuses_requested = None;
            }
        }
    }

    /// Removes a cleaned path from the local tree so the UI reflects it immediately.
    pub(crate) fn remove_path_locally(&mut self, path: &Path) {
        self.marked.retain(|m| !m.starts_with(path));
        let (cwd_path, selected_path) = self.capture_position();
        let Some(tree_arc) = self.tree.as_mut() else {
            return;
        };
        let Some(id) = tree_arc.find(path) else {
            return;
        };
        if id == NodeId::ROOT {
            return;
        }
        Arc::make_mut(tree_arc).remove_subtree(id);
        self.on_tree_changed(cwd_path, selected_path, false);
    }

    // ----- input ------------------------------------------------------------------------------

    /// Handles one terminal event.
    pub fn handle_event(&mut self, event: &Event) -> Handled {
        match event {
            Event::Key(stroke) => {
                let handled = self.handle_key(*stroke);
                self.request_visible_classifications();
                self.sync_view_data();
                handled
            }
            Event::Mouse(mouse) => {
                let handled = self.handle_mouse(mouse, event);
                self.request_visible_classifications();
                self.sync_view_data();
                handled
            }
            Event::Resize(_) => {
                self.clamp_rows();
                Handled::Redraw
            }
            Event::Paste(text) if self.filter_editing => {
                self.filter.push_str(text.trim());
                self.on_filter_changed();
                Handled::Redraw
            }
            _ => Handled::Ignored,
        }
    }

    /// Advances animations; returns `true` if a redraw is useful.
    pub fn on_tick(&mut self) -> bool {
        self.tick = self.tick.wrapping_add(1);
        self.sync_view_data();
        let scanning = self.progress.as_ref().is_some_and(|p| p.running);
        let executing = matches!(&self.modal, Some(Modal::Execution(e)) if e.report.is_none());
        scanning || executing || matches!(self.modal, Some(Modal::PlanPending { .. }))
    }

    /// Handles one key stroke.
    pub fn handle_key(&mut self, stroke: KeyStroke) -> Handled {
        let key = Key::from(stroke);
        if key.ctrl && key.code == KeyCode::Char('c') {
            return Handled::Quit;
        }
        // Any key dismisses the transient message; handlers may set a new one.
        self.message = None;
        if self.filter_editing
            && let Some(handled) = self.handle_filter_key(&key)
        {
            return handled;
        }
        if self.modal.is_some() {
            return self.handle_modal_key(&key);
        }
        if let Some(handled) = self.handle_global_key(&key) {
            return handled;
        }
        match self.view {
            View::Overview => self.handle_dashboard_key(&key),
            View::Files => self.handle_browser_key(&key),
            View::Map => self.handle_map_key(&key, false),
            View::Flame => self.handle_map_key(&key, true),
            View::Types => self.handle_types_key(&key),
            View::Age => self.handle_age_key(&key),
            View::Timeline => self.handle_timeline_key(&key),
            View::Review => self.handle_review_key(&key),
        }
    }

    /// Keys that work in every view: the number keys and `[` `]` switch views.
    pub(crate) fn handle_global_key(&mut self, key: &Key) -> Option<Handled> {
        match key.ch() {
            Some(c @ '1'..='8') => {
                let index = c as usize - '1' as usize;
                self.set_view(View::ALL[index]);
            }
            Some('[') => self.set_view(self.view.cycle(true)),
            Some(']') => self.set_view(self.view.cycle(false)),
            _ => return None,
        }
        Some(Handled::Redraw)
    }

    /// Switches to `view`, asking for whatever it shows.
    pub(crate) fn set_view(&mut self, view: View) {
        if view == self.view {
            return;
        }
        self.view = view;
        self.drag = None;
        if view == View::Overview {
            self.backend.refresh_dashboard();
        }
        self.sync_view_data();
    }

    /// Sets the scope (the directory every scoped view shows) to `id`.
    pub(crate) fn set_scope(&mut self, id: NodeId) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let id = if tree.kind(id) == EntryKind::Dir {
            id
        } else {
            tree.parent(id).unwrap_or(NodeId::ROOT)
        };
        if self.lens.is_flat() {
            self.lens_rows.insert(self.lens, self.rows);
            self.lens = Lens::All;
            self.lens_filter = None;
        }
        self.filter.clear();
        self.enter_dir(id);
    }

    /// Opens the scope's parent; returns `false` at the top.
    pub(crate) fn scope_up(&mut self) -> bool {
        let Some(tree) = self.tree.clone() else {
            return false;
        };
        let Some(parent) = tree.parent(self.cwd) else {
            return false;
        };
        let child = self.cwd;
        self.set_scope(parent);
        self.map.selected = Some(tree.path(child));
        self.select_node(child);
        true
    }

    /// Requests what the current view shows and is missing or stale: statuses for the map,
    /// flame chart and review queue, a breakdown for types and age, history for the timeline.
    pub(crate) fn sync_view_data(&mut self) {
        match self.view {
            View::Map | View::Flame | View::Review => self.ensure_statuses(),
            View::Types | View::Age => self.ensure_analysis(),
            View::Timeline => self.ensure_history(),
            View::Overview | View::Files => {}
        }
    }

    pub(crate) fn ensure_statuses(&mut self) {
        let Some(root) = self.tree.as_deref().map(|t| t.root_path().to_path_buf()) else {
            return;
        };
        let fresh = self
            .statuses_requested
            .as_ref()
            .is_some_and(|(at, window, under)| {
                *window == self.safe_after
                    && *under == root
                    && at.elapsed() < Duration::from_secs(15)
            });
        if fresh {
            return;
        }
        self.statuses_requested = Some((Instant::now(), self.safe_after, root.clone()));
        self.backend.request_statuses(root);
    }

    pub(crate) fn ensure_analysis(&mut self) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let key = AnalysisKey {
            tree_gen: self.tree_gen,
            dir: tree.path(self.cwd),
            apparent: self.apparent,
        };
        if self.analysis.as_ref().and_then(|a| a.key.as_ref()) == Some(&key) {
            return;
        }
        if let Some((pending, started)) = &self.analysis_pending {
            if *pending == key {
                return;
            }
            // One at a time; a new tree of the same directory waits a little so live updates
            // do not keep a worker busy.
            let same_dir = pending.dir == key.dir && pending.apparent == key.apparent;
            if started.elapsed() < Duration::from_secs(if same_dir { 10 } else { 0 }) {
                return;
            }
        }
        let shown_dir = self
            .analysis
            .as_ref()
            .and_then(|a| a.key.as_ref())
            .is_some_and(|k| k.dir == key.dir && k.apparent == key.apparent);
        if shown_dir
            && self
                .analysis_pending
                .as_ref()
                .is_some_and(|(_, started)| started.elapsed() < Duration::from_secs(10))
        {
            return;
        }
        let dir = self.cwd;
        let now = crate::analysis::unix_now();
        if tree.info(dir).items < crate::analysis::BACKGROUND_ENTRIES {
            self.analysis = Some(Arc::new(crate::analysis::analyze(&tree, dir, key, now)));
            self.analysis_pending = None;
            return;
        }
        self.analysis_pending = Some((key.clone(), Instant::now()));
        let sink = self.sink.clone();
        std::thread::spawn(move || {
            let analysis = crate::analysis::analyze(&tree, dir, key, now);
            sink.send(BackendEvent::Analysis(Arc::new(analysis)));
        });
    }

    pub(crate) fn ensure_history(&mut self) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let mode = self.size_mode();
        let mut children: Vec<NodeId> = tree
            .children(self.cwd)
            .filter(|id| tree.kind(*id) == EntryKind::Dir)
            .collect();
        children.sort_by_key(|id| std::cmp::Reverse(tree.size(*id, mode)));
        let mut paths = vec![tree.path(self.cwd)];
        paths.extend(
            children
                .into_iter()
                .take(crate::timeline::SERIES)
                .map(|id| tree.path(id)),
        );
        let since = crate::analysis::unix_now() - i64::from(self.timeline.days()) * 86_400;
        let fresh = self
            .history_requested
            .as_ref()
            .is_some_and(|(asked, asked_since, at)| {
                asked.first() == paths.first()
                    && (since - asked_since).abs() < 3_600
                    && at.elapsed() < Duration::from_secs(300)
            });
        if fresh {
            return;
        }
        self.history_requested = Some((paths.clone(), since, Instant::now()));
        self.backend.request_history(paths, since);
    }

    pub(crate) fn handle_filter_key(&mut self, key: &Key) -> Option<Handled> {
        match key.code {
            KeyCode::Enter => self.filter_editing = false,
            KeyCode::Escape => {
                self.filter_editing = false;
                self.filter.clear();
                self.on_filter_changed();
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.on_filter_changed();
            }
            KeyCode::Char(_) | KeyCode::Space if !key.ctrl && !key.alt => {
                self.filter.push(key.ch().unwrap_or(' '));
                self.on_filter_changed();
            }
            // Navigation keys keep working while typing.
            _ => return None,
        }
        Some(Handled::Redraw)
    }

    pub(crate) fn on_filter_changed(&mut self) {
        self.rows = UniformListState::new();
        self.clamp_rows();
    }

    pub(crate) fn handle_dashboard_key(&mut self, key: &Key) -> Handled {
        let len = self.dashboard.as_deref().map_or(0, |summary| {
            crate::dashboard::rows(summary, &self.dash, self.dash.focus)
        });
        match key.code {
            KeyCode::Tab => self.dash.focus = self.dash.focus.cycle(key.shift),
            KeyCode::Up => self.dash.move_by(-1, len),
            KeyCode::Down => self.dash.move_by(1, len),
            KeyCode::PageUp => self.dash.move_by(-10, len),
            KeyCode::PageDown => self.dash.move_by(10, len),
            KeyCode::Home => self.dash.jump(false, len),
            KeyCode::End => self.dash.jump(true, len),
            KeyCode::Enter | KeyCode::Right => self.dash_open(),
            KeyCode::Space => self.dash_toggle_mark(),
            KeyCode::Escape => self.set_view(View::Files),
            KeyCode::Char(_) if !key.ctrl => match key.ch() {
                Some('q') => return Handled::Quit,
                Some('k') => self.dash.move_by(-1, len),
                Some('j') => self.dash.move_by(1, len),
                Some('g') => self.dash.jump(false, len),
                Some('G') => self.dash.jump(true, len),
                Some('l') => self.dash_open(),
                Some('D' | 'b') => self.set_view(View::Files),
                Some('c') => self.dash_clean_safe(),
                Some('i') => self.open_window_picker(),
                Some('I') => self.step_safe_after(true),
                Some('p') => self.dash_plan(),
                Some('x') => {
                    let count = self.marked.len();
                    self.marked.clear();
                    self.info(format!("cleared {count} marks"), MessageLevel::Info);
                }
                Some('v') => {
                    self.dash.group = match self.dash.group {
                        DashGroup::Kind => DashGroup::Category,
                        DashGroup::Category => DashGroup::Kind,
                    };
                    self.clamp_dash();
                }
                Some('w') => {
                    self.dash.growth_week = !self.dash.growth_week;
                    self.clamp_dash();
                }
                Some('r') => {
                    self.backend.refresh_dashboard();
                    self.info("refreshing dashboard…", MessageLevel::Info);
                }
                Some('?') => self.modal = Some(Modal::Help { scroll: 0 }),
                _ => return Handled::Ignored,
            },
            _ => return Handled::Ignored,
        }
        Handled::Redraw
    }

    pub(crate) fn clamp_dash(&mut self) {
        if let Some(summary) = self.dashboard.as_deref() {
            self.dash.clamp(summary);
        }
    }

    /// Paths behind the focused dashboard row: a candidate, or a project's reclaimable entries
    /// (never the project itself).
    pub(crate) fn dash_row_paths(&self) -> Vec<PathBuf> {
        let Some(summary) = self.dashboard.as_deref() else {
            return Vec::new();
        };
        let index = self.dash.selected(self.dash.focus);
        match self.dash.focus {
            DashPanel::Wins => summary
                .top_items
                .get(index)
                .map(|item| vec![item.path.clone()])
                .unwrap_or_default(),
            DashPanel::Projects => summary
                .projects
                .get(index)
                .map(|p| p.paths.clone())
                .unwrap_or_default(),
            DashPanel::Kinds | DashPanel::Growth => Vec::new(),
        }
    }

    pub(crate) fn dash_toggle_mark(&mut self) {
        let paths = self.dash_row_paths();
        if paths.is_empty() {
            self.info(
                "open this row (enter) to pick items to mark",
                MessageLevel::Info,
            );
            return;
        }
        if paths.iter().all(|p| self.marked.contains(p)) {
            for path in &paths {
                self.marked.remove(path);
            }
        } else {
            self.marked.extend(paths);
        }
        if self.dash.focus == DashPanel::Wins {
            let len = self.dashboard.as_deref().map_or(0, |s| s.top_items.len());
            self.dash.move_by(1, len);
        }
    }

    pub(crate) fn dash_plan(&mut self) {
        let paths = if self.marked.is_empty() {
            self.dash_row_paths()
        } else {
            top_level_paths(self.marked.iter().cloned())
        };
        if paths.is_empty() {
            self.info(
                "mark items (space) or select a candidate or project first",
                MessageLevel::Warning,
            );
            return;
        }
        self.request_plan(paths, ActionOverride::RuleDefault);
    }

    /// Opens the review of what "clean safe" takes at the current idle window. The backend
    /// selects it afresh, so it always matches the window shown, however recently changed.
    pub(crate) fn dash_clean_safe(&mut self) {
        self.safe_under = None;
        self.request_safe_plan(ActionOverride::RuleDefault, BTreeSet::new());
    }

    /// Like [`Self::dash_clean_safe`], for what is under the scope only.
    pub(crate) fn clean_safe_in_scope(&mut self) {
        self.safe_under = self.tree.as_deref().map(|t| t.path(self.cwd));
        self.request_safe_plan(ActionOverride::RuleDefault, BTreeSet::new());
    }

    pub(crate) fn request_safe_plan(
        &mut self,
        action: ActionOverride,
        excluded: BTreeSet<PathBuf>,
    ) {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        self.safe_plan = true;
        self.modal = Some(Modal::PlanPending {
            request_id,
            paths: Vec::new(),
            action: action.clone(),
            excluded,
        });
        self.backend.build_plan(PlanRequest {
            request_id,
            paths: Vec::new(),
            action,
            safe: Some(SafeSelection {
                safe_after: self.safe_after,
                under: self.safe_under.clone(),
            }),
        });
    }

    /// Steps the clean-safe idle window (`I` longer; shorter in the plan review with `i`).
    pub(crate) fn step_safe_after(&mut self, longer: bool) {
        let index = SAFE_AFTER_STEPS
            .iter()
            .position(|s| *s == self.safe_after)
            .unwrap_or(0);
        let next = if longer {
            index.checked_sub(1).unwrap_or(SAFE_AFTER_STEPS.len() - 1)
        } else {
            (index + 1) % SAFE_AFTER_STEPS.len()
        };
        self.set_safe_after(SAFE_AFTER_STEPS[next]);
    }

    /// Sets the clean-safe idle window: the dashboard is recomputed for it right away (its
    /// safe total shows at once, from [`bclean_model::ReclaimSummary::windows`]), and an open
    /// clean-safe review is rebuilt for it.
    pub(crate) fn set_safe_after(&mut self, window: Option<u64>) {
        self.safe_after = window;
        self.backend.set_safe_after(window);
        self.backend.refresh_dashboard();
        self.statuses_requested = None;
        if self.safe_plan {
            let (action, excluded) = match self.modal.take() {
                Some(
                    Modal::PlanPreview {
                        action, excluded, ..
                    }
                    | Modal::PlanPending {
                        action, excluded, ..
                    },
                ) => (action, excluded),
                other => {
                    self.modal = other;
                    (ActionOverride::RuleDefault, BTreeSet::new())
                }
            };
            self.request_safe_plan(action, excluded);
        }
    }

    pub(crate) fn open_window_picker(&mut self) {
        let cursor = SAFE_AFTER_STEPS
            .iter()
            .position(|s| *s == self.safe_after)
            .unwrap_or(0);
        self.modal = Some(Modal::WindowPicker { cursor });
    }

    /// Keys of the idle-window picker: move, choose, or choose and review what it cleans.
    pub(crate) fn handle_window_picker_key(&mut self, key: &Key, cursor: usize) -> Handled {
        let last = SAFE_AFTER_STEPS.len() - 1;
        let cursor = match (key.code, key.ch()) {
            (KeyCode::Escape, _) | (_, Some('q')) => {
                self.modal = None;
                return Handled::Redraw;
            }
            (KeyCode::Enter, _) => {
                self.modal = None;
                self.set_safe_after(SAFE_AFTER_STEPS[cursor]);
                self.info(
                    format!("safe when idle {}", safe_after_label(self.safe_after)),
                    MessageLevel::Info,
                );
                return Handled::Redraw;
            }
            (_, Some('c')) => {
                self.modal = None;
                self.set_safe_after(SAFE_AFTER_STEPS[cursor]);
                self.dash_clean_safe();
                return Handled::Redraw;
            }
            (KeyCode::Up, _) | (_, Some('k' | 'I')) => cursor.saturating_sub(1),
            (KeyCode::Down, _) | (_, Some('j' | 'i')) => (cursor + 1).min(last),
            (KeyCode::Home, _) | (_, Some('g')) => 0,
            (KeyCode::End, _) | (_, Some('G')) => last,
            _ => return Handled::Ignored,
        };
        self.modal = Some(Modal::WindowPicker { cursor });
        Handled::Redraw
    }

    /// Drills into the focused dashboard row: a kind or ecosystem opens the Reclaimable lens
    /// filtered to it; a candidate, project, or growing directory opens it in the browser.
    pub(crate) fn dash_open(&mut self) {
        let Some(summary) = self.dashboard.clone() else {
            return;
        };
        let index = self.dash.selected(self.dash.focus);
        match self.dash.focus {
            DashPanel::Kinds => {
                let filter = match self.dash.group {
                    DashGroup::Kind => summary.by_kind.get(index).map(|b| LensFilter::Kind(b.kind)),
                    DashGroup::Category => summary
                        .by_category
                        .get(index)
                        .map(|b| LensFilter::Category(b.category.clone())),
                };
                let Some(filter) = filter else {
                    return;
                };
                self.view = View::Files;
                self.set_lens(Lens::Reclaimable);
                self.lens_filter = Some(filter);
                self.filter.clear();
                self.rows = UniformListState::new();
                self.clamp_rows();
            }
            DashPanel::Wins => {
                if let Some(item) = summary.top_items.get(index) {
                    self.show_in_browser(&item.path, false);
                }
            }
            DashPanel::Projects => {
                if let Some(project) = summary.projects.get(index) {
                    self.show_in_browser(&project.path, true);
                }
            }
            DashPanel::Growth => {
                if let Some(item) = crate::dashboard::growth(&summary, &self.dash).get(index) {
                    self.show_in_browser(&item.path, true);
                }
            }
        }
    }

    /// Opens the browser at `path`: inside it (`enter`), or at its parent with it selected.
    pub(crate) fn show_in_browser(&mut self, path: &Path, enter: bool) {
        let Some(tree) = self.tree.clone() else {
            self.info("the index is still loading", MessageLevel::Info);
            return;
        };
        let Some(id) = tree.find(path) else {
            self.info(
                format!(
                    "{} is outside {} (run bclean {} to browse it)",
                    crate::dashboard::tilde(path),
                    crate::dashboard::tilde(tree.root_path()),
                    crate::dashboard::tilde(path)
                ),
                MessageLevel::Warning,
            );
            return;
        };
        self.view = View::Files;
        self.lens_rows.insert(self.lens, self.rows);
        self.lens = Lens::All;
        self.lens_filter = None;
        self.filter.clear();
        if enter && tree.kind(id) == EntryKind::Dir {
            if tree.flags(id).contains(NodeFlags::SUMMARIZED) && !tree.has_children(id) {
                // Summarized (`target/`): select it so enter expands it.
                self.cwd = tree.parent(id).unwrap_or(NodeId::ROOT);
                self.rows = UniformListState::new();
                self.select_node(id);
            } else {
                self.enter_dir(id);
            }
        } else {
            self.cwd = tree.parent(id).unwrap_or(NodeId::ROOT);
            self.rows = UniformListState::new();
            self.select_node(id);
        }
    }

    #[allow(clippy::too_many_lines)] // one flat key map reads best
    pub(crate) fn handle_browser_key(&mut self, key: &Key) -> Handled {
        let len = self.listing().len();
        let viewport = self.viewport_rows;
        match key.code {
            KeyCode::Up => self.rows.move_by(-1, len, viewport),
            KeyCode::Down => self.rows.move_by(1, len, viewport),
            KeyCode::PageUp => self.rows.page(false, len, viewport),
            KeyCode::PageDown => self.rows.page(true, len, viewport),
            KeyCode::Home => self.rows.top(len, viewport),
            KeyCode::End => self.rows.bottom(len, viewport),
            KeyCode::Enter | KeyCode::Right => self.open_selected(),
            KeyCode::Left | KeyCode::Backspace => self.go_up(),
            KeyCode::Tab => self.set_lens(self.lens.cycle(key.shift)),
            KeyCode::Space => self.toggle_mark(),
            KeyCode::Escape => {
                if self.splits.explain_open() {
                    self.splits.set_explain_open(false);
                } else if self.lens_filter.is_some() {
                    self.lens_filter = None;
                    self.rows = UniformListState::new();
                    self.clamp_rows();
                } else if !self.filter.is_empty() {
                    self.filter.clear();
                    self.on_filter_changed();
                } else {
                    return Handled::Ignored;
                }
            }
            KeyCode::Char(_) => {
                if key.ctrl {
                    match key.code {
                        KeyCode::Char('d') => self.rows.page(true, len, viewport),
                        KeyCode::Char('u') => self.rows.page(false, len, viewport),
                        _ => return Handled::Ignored,
                    }
                    return Handled::Redraw;
                }
                match key.ch() {
                    Some('q') => return Handled::Quit,
                    Some('k') => self.rows.move_by(-1, len, viewport),
                    Some('j') => self.rows.move_by(1, len, viewport),
                    Some('g') => self.rows.top(len, viewport),
                    Some('G') => self.rows.bottom(len, viewport),
                    Some('l') => self.open_selected(),
                    Some('h') => self.go_up(),
                    Some('s') => self.set_sort(SortBy::Size),
                    Some('n') => self.set_sort(SortBy::Name),
                    Some('c') => self.set_sort(SortBy::Items),
                    Some('m') => self.set_sort(SortBy::Mtime),
                    Some('o') => self.set_sort(SortBy::Score),
                    Some('a') => {
                        self.apparent = !self.apparent;
                        self.clamp_rows();
                    }
                    Some('.') => {
                        self.show_hidden = !self.show_hidden;
                        self.clamp_rows();
                    }
                    Some('/') => self.filter_editing = true,
                    Some('i') => self.splits.set_explain_open(!self.splits.explain_open()),
                    Some('?') => self.modal = Some(Modal::Help { scroll: 0 }),
                    Some('D') => self.set_view(View::Overview),
                    Some('x') => {
                        let count = self.marked.len();
                        self.marked.clear();
                        self.info(format!("cleared {count} marks"), MessageLevel::Info);
                    }
                    Some('p') => self.request_plan_for_marked(),
                    Some('d') => self.request_delete_selected(),
                    Some('r') => self.rescan_current(),
                    _ => return Handled::Ignored,
                }
            }
            _ => return Handled::Ignored,
        }
        Handled::Redraw
    }

    pub(crate) fn set_sort(&mut self, by: SortBy) {
        let selected = self.selected();
        self.sort = self.sort.toggled(by);
        if let Some(id) = selected {
            self.select_node(id);
        }
    }

    pub(crate) fn set_lens(&mut self, lens: Lens) {
        if !lens.available() {
            self.info(
                "\"grew since…\" needs index history (not available yet)",
                MessageLevel::Warning,
            );
            return;
        }
        if lens == self.lens {
            return;
        }
        self.lens_filter = None;
        self.lens_rows.insert(self.lens, self.rows);
        self.lens = lens;
        self.rows = self.lens_rows.get(&lens).copied().unwrap_or_default();
        if lens.is_flat() && self.sort.by == SortBy::Size && !self.sort.reverse {
            // Flattened lenses are most useful by score; keep explicit user choices otherwise.
            self.sort = SortSpec {
                by: SortBy::Score,
                reverse: false,
            };
        }
        self.clamp_rows();
    }

    pub(crate) fn enter_dir(&mut self, id: NodeId) {
        self.cwd = id;
        self.rows = UniformListState::new();
        self.clamp_rows();
    }

    pub(crate) fn open_selected(&mut self) {
        let Some(id) = self.selected() else {
            return;
        };
        let Some(tree) = self.tree.clone() else {
            return;
        };
        if self.lens.is_flat() {
            // Jump to the item's location in the browser.
            self.lens_rows.insert(self.lens, self.rows);
            self.lens = Lens::All;
            self.filter.clear();
            self.cwd = tree.parent(id).unwrap_or(NodeId::ROOT);
            self.rows = UniformListState::new();
            self.select_node(id);
            return;
        }
        if tree.kind(id) != EntryKind::Dir {
            return;
        }
        if tree.flags(id).contains(NodeFlags::OTHER_FS) {
            self.open_drive(&tree, id);
            return;
        }
        if tree.flags(id).contains(NodeFlags::SUMMARIZED) && !tree.has_children(id) {
            let path = tree.path(id);
            if self.expanding.insert(path.clone()) {
                self.backend.expand(path.clone());
            }
            self.info(
                format!("expanding {}…", tree.name(id).to_string_lossy()),
                MessageLevel::Info,
            );
            self.enter_after_expand = Some(path);
            return;
        }
        self.filter.clear();
        self.enter_dir(id);
    }

    /// Opens the drive mounted at `id` (another filesystem) as the browsed root.
    pub(crate) fn open_drive(&mut self, tree: &Tree, id: NodeId) {
        let mount = tree.path(id);
        if self.options.one_filesystem {
            self.info(
                format!(
                    "{} is another filesystem (-x)",
                    crate::dashboard::tilde(&mount)
                ),
                MessageLevel::Info,
            );
            return;
        }
        self.root_stack
            .push((tree.root_path().to_path_buf(), mount.clone()));
        self.open_root(mount.clone(), mount, None);
    }

    /// Asks the backend for the tree rooted at `root`, to be shown at `cwd` with `selected`.
    pub(crate) fn open_root(&mut self, root: PathBuf, cwd: PathBuf, selected: Option<PathBuf>) {
        self.info(
            format!("opening {}…", crate::dashboard::tilde(&root)),
            MessageLevel::Info,
        );
        self.pending_position = Some(PendingPosition {
            root: root.clone(),
            cwd,
            selected,
        });
        self.filter.clear();
        self.backend.open_root(root);
    }

    pub(crate) fn go_up(&mut self) {
        if self.lens.is_flat() {
            return;
        }
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let Some(parent) = tree.parent(self.cwd) else {
            // At the top of a drive opened from another root: back to that root.
            if let Some((previous, mount)) = self.root_stack.pop() {
                let cwd = mount
                    .parent()
                    .map_or_else(|| previous.clone(), Path::to_path_buf);
                self.open_root(previous, cwd, Some(mount));
            }
            return;
        };
        let child = self.cwd;
        self.filter.clear();
        self.cwd = parent;
        self.rows = UniformListState::new();
        self.select_node(child);
    }

    pub(crate) fn toggle_mark(&mut self) {
        let Some(id) = self.selected() else {
            return;
        };
        let Some(tree) = self.tree.as_deref() else {
            return;
        };
        if id == NodeId::ROOT {
            return;
        }
        let path = tree.path(id);
        if !self.marked.remove(&path) {
            self.marked.insert(path);
        }
        let len = self.listing().len();
        self.rows.move_by(1, len, self.viewport_rows);
    }

    /// Total estimated bytes of the marked items (top-level only).
    #[must_use]
    pub fn marked_bytes(&self) -> u64 {
        let Some(tree) = self.tree.as_deref() else {
            return 0;
        };
        top_level_paths(self.marked.iter().cloned())
            .iter()
            .filter_map(|p| tree.find(p))
            .map(|id| tree.size(id, self.size_mode()))
            .fold(0, u64::saturating_add)
    }

    pub(crate) fn request_plan(&mut self, paths: Vec<PathBuf>, action: ActionOverride) {
        self.safe_plan = false;
        self.request_plan_excluding(paths, action, BTreeSet::new());
    }

    pub(crate) fn request_plan_excluding(
        &mut self,
        paths: Vec<PathBuf>,
        action: ActionOverride,
        excluded: BTreeSet<PathBuf>,
    ) {
        if paths.is_empty() {
            self.info("nothing selected", MessageLevel::Warning);
            return;
        }
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        self.modal = Some(Modal::PlanPending {
            request_id,
            paths: paths.clone(),
            action: action.clone(),
            excluded,
        });
        self.backend.build_plan(PlanRequest {
            request_id,
            paths,
            action,
            safe: None,
        });
    }

    pub(crate) fn selected_path(&mut self) -> Option<PathBuf> {
        let id = self.selected()?;
        let tree = self.tree.as_deref()?;
        (id != NodeId::ROOT).then(|| tree.path(id))
    }

    pub(crate) fn request_plan_for_marked(&mut self) {
        let paths = if self.marked.is_empty() {
            self.selected_path().into_iter().collect()
        } else {
            top_level_paths(self.marked.iter().cloned())
        };
        self.request_plan(paths, ActionOverride::RuleDefault);
    }

    pub(crate) fn request_delete_selected(&mut self) {
        let paths = self.selected_path().into_iter().collect();
        self.request_plan(paths, ActionOverride::Force(ActionSpec::Delete));
    }

    pub(crate) fn rescan_current(&mut self) {
        let Some(tree) = self.tree.as_deref() else {
            return;
        };
        let path = if self.lens.is_flat() {
            match self.selected() {
                Some(id) => self.tree.as_deref().map(|t| t.path(id)),
                None => None,
            }
        } else {
            Some(tree.path(self.cwd))
        };
        if let Some(path) = path {
            self.info(
                format!("rescanning {}…", path.display()),
                MessageLevel::Info,
            );
            self.expanding.insert(path.clone());
            self.backend.rescan(path);
        }
    }

    pub(crate) fn handle_modal_key(&mut self, key: &Key) -> Handled {
        let Some(modal) = self.modal.take() else {
            return Handled::Ignored;
        };
        let close = matches!(key.code, KeyCode::Escape) || key.ch() == Some('q');
        let (next, handled) = match modal {
            Modal::Help { scroll } => {
                if close || key.ch() == Some('?') || key.code == KeyCode::Enter {
                    (None, Handled::Redraw)
                } else if key.code == KeyCode::Down || key.ch() == Some('j') {
                    (Some(Modal::Help { scroll: scroll + 1 }), Handled::Redraw)
                } else if key.code == KeyCode::Up || key.ch() == Some('k') {
                    (
                        Some(Modal::Help {
                            scroll: scroll.saturating_sub(1),
                        }),
                        Handled::Redraw,
                    )
                } else {
                    (Some(Modal::Help { scroll }), Handled::Ignored)
                }
            }
            Modal::WindowPicker { cursor } => return self.handle_window_picker_key(key, cursor),
            Modal::Menu(menu) => return self.handle_menu_key(key, menu),
            pending @ Modal::PlanPending { .. } => {
                if close {
                    (None, Handled::Redraw)
                } else {
                    (Some(pending), Handled::Ignored)
                }
            }
            Modal::PlanPreview {
                plan,
                paths,
                action,
                cursor,
                excluded,
            } => {
                if close || key.ch() == Some('n') {
                    (None, Handled::Redraw)
                } else {
                    return self
                        .handle_plan_preview_key(key, plan, paths, action, cursor, excluded);
                }
            }
            Modal::Execution(mut exec) => {
                if exec.report.is_some() {
                    if close || key.code == KeyCode::Enter {
                        self.modal = None;
                        self.after_modal_closed();
                        return Handled::Redraw;
                    }
                    (Some(Modal::Execution(exec)), Handled::Ignored)
                } else if (close || key.ch() == Some('c')) && !exec.cancel_requested {
                    exec.cancel_requested = true;
                    self.backend.cancel_execution();
                    (Some(Modal::Execution(exec)), Handled::Redraw)
                } else {
                    (Some(Modal::Execution(exec)), Handled::Ignored)
                }
            }
        };
        self.modal = next;
        if self.modal.is_none() {
            self.after_modal_closed();
        }
        handled
    }

    #[allow(clippy::too_many_arguments)] // the modal's state, taken apart and put back
    pub(crate) fn handle_plan_preview_key(
        &mut self,
        key: &Key,
        plan: CleanPlan,
        paths: Vec<PathBuf>,
        action: ActionOverride,
        cursor: usize,
        mut excluded: BTreeSet<PathBuf>,
    ) -> Handled {
        let page = self.viewport_rows.saturating_sub(14).max(1);
        let last = plan.items.len().saturating_sub(1);
        let mut cursor = cursor.min(last);
        match (key.code, key.ch()) {
            (KeyCode::Enter, _) | (_, Some('y')) => {
                self.start_execution(included(plan, &excluded), false);
                return Handled::Redraw;
            }
            (_, Some('t')) => {
                self.start_execution(included(plan, &excluded), true);
                return Handled::Redraw;
            }
            (_, Some(ch @ ('i' | 'I'))) if self.safe_plan => {
                self.modal = Some(Modal::PlanPreview {
                    plan,
                    paths,
                    action,
                    cursor,
                    excluded,
                });
                self.step_safe_after(ch == 'I');
                return Handled::Redraw;
            }
            (_, Some('a')) => {
                let next = match action {
                    ActionOverride::RuleDefault => ActionOverride::Force(ActionSpec::Trash),
                    ActionOverride::Force(ActionSpec::Trash) => {
                        ActionOverride::Force(ActionSpec::Delete)
                    }
                    ActionOverride::Force(_) => ActionOverride::RuleDefault,
                };
                self.request_plan_excluding(paths, next, excluded);
                return Handled::Redraw;
            }
            (KeyCode::Space, _) => {
                if let Some(item) = plan.items.get(cursor)
                    && item.blocked.is_none()
                    && !excluded.remove(&item.path)
                {
                    excluded.insert(item.path.clone());
                }
                cursor = (cursor + 1).min(last);
            }
            (_, Some('A')) => {
                let actionable = plan.items.iter().filter(|i| i.blocked.is_none());
                if excluded.is_empty() {
                    excluded = actionable.map(|i| i.path.clone()).collect();
                } else {
                    excluded.clear();
                }
            }
            (KeyCode::Up, _) | (_, Some('k')) => cursor = cursor.saturating_sub(1),
            (KeyCode::Down, _) | (_, Some('j')) => cursor = (cursor + 1).min(last),
            (KeyCode::PageUp, _) => cursor = cursor.saturating_sub(page),
            (KeyCode::PageDown, _) => cursor = (cursor + page).min(last),
            (KeyCode::Home, _) | (_, Some('g')) => cursor = 0,
            (KeyCode::End, _) | (_, Some('G')) => cursor = last,
            _ => {
                self.modal = Some(Modal::PlanPreview {
                    plan,
                    paths,
                    action,
                    cursor,
                    excluded,
                });
                return Handled::Ignored;
            }
        }
        self.modal = Some(Modal::PlanPreview {
            plan,
            paths,
            action,
            cursor,
            excluded,
        });
        Handled::Redraw
    }

    pub(crate) fn start_execution(&mut self, plan: CleanPlan, dry_run: bool) {
        if plan.actionable() == 0 {
            self.modal = None;
            self.info("plan has nothing to do", MessageLevel::Warning);
            self.after_modal_closed();
            return;
        }
        self.modal = Some(Modal::Execution(ExecState::new(plan.clone(), dry_run)));
        self.backend.execute_plan(plan, dry_run);
    }

    pub(crate) fn after_modal_closed(&mut self) {
        self.safe_plan = false;
        if let Some((tree, classes)) = self.pending_tree.take() {
            self.replace_tree(tree, classes);
        }
        if self.message.as_ref().map(|m| m.1) == Some(MessageLevel::Info) {
            self.message = None;
        }
    }

    pub(crate) fn request_visible_classifications(&mut self) {
        if self.view != View::Files || self.lens.is_flat() {
            return;
        }
        let listing = self.listing();
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let range = self.rows.visible(listing.len(), self.viewport_rows);
        let wanted: Vec<PathBuf> = listing[range]
            .iter()
            .filter(|id| self.classes.get(**id).is_none())
            .map(|id| tree.path(*id))
            .filter(|p| !self.requested.contains(p))
            .collect();
        if !wanted.is_empty() {
            self.requested.extend(wanted.iter().cloned());
            self.backend.request_classifications(wanted);
        }
    }
}

/// How a clean-safe idle window reads (`≥ 12h`, `per rule`).
#[must_use]
pub fn safe_after_label(secs: Option<u64>) -> String {
    match secs {
        None => "per rule".to_owned(),
        Some(0) => "any time (not in use)".to_owned(),
        Some(secs) => format!("≥ {}", crate::format::age(secs)),
    }
}

/// `plan` without the `excluded` items.
fn included(mut plan: CleanPlan, excluded: &BTreeSet<PathBuf>) -> CleanPlan {
    plan.items.retain(|item| !excluded.contains(&item.path));
    plan
}

/// Normalized key: bmux reports letters lowercase with `shift`; this restores the character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub code: KeyCode,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl From<KeyStroke> for Key {
    fn from(stroke: KeyStroke) -> Self {
        Self {
            code: stroke.key,
            ctrl: stroke.modifiers.ctrl,
            alt: stroke.modifiers.alt,
            shift: stroke.modifiers.shift,
        }
    }
}

impl Key {
    pub const fn ch(&self) -> Option<char> {
        match self.code {
            KeyCode::Char(c) if self.shift && c.is_ascii_lowercase() => {
                Some(c.to_ascii_uppercase())
            }
            KeyCode::Char(c) if !self.ctrl && !self.alt => Some(c),
            KeyCode::Space if !self.ctrl && !self.alt => Some(' '),
            _ => None,
        }
    }
}
