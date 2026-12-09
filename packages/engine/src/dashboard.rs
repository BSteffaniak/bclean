//! [`Engine::dashboard`]: the dashboard summary, computed from the in-memory index, volume
//! history, and the action journal.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use bclean_actions::{JournalOutcome, PerformedAction};
use bclean_model::{
    ActivitySummary, CategoryBucket, Classification, CleanEvent, DashboardItem, DashboardSummary,
    EphemeralKind, GrowthItem, ItemStatus, KindBucket, LastAction, PathSeries, ProjectSummary,
    RootSummary, SAFE_AFTER_STEPS, SelectSpec, Severity, SizeHistory, VolumeStats, VolumeSummary,
    WindowTotal,
};
use bclean_staleness::unix_now;
use bclean_tree::{NodeId, PathFinder, SizeMode, Tree};

use crate::{Engine, Result};

/// Candidates listed in [`DashboardSummary::top_items`].
const TOP_ITEMS: usize = 50;
/// Projects listed in [`DashboardSummary::projects`].
const TOP_PROJECTS: usize = 30;
/// Directories listed per growth window.
const TOP_GROWTH: usize = 10;
/// Points in a volume trend.
const TREND_POINTS: usize = 60;
/// Volume history shown as a trend.
const TREND_SECS: i64 = 30 * 86_400;
/// History used for the growth rate and forecast.
const RATE_SECS: i64 = 7 * 86_400;
/// Minimum history span before a growth rate is reported.
const MIN_RATE_SPAN_SECS: i64 = 6 * 3_600;
/// How long a computed volume trend is reused.
const TREND_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Files and directories that mark a project directory.
const PROJECT_MARKERS: &[&str] = &[
    ".git",
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "setup.py",
    "go.mod",
    "Gemfile",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "mix.exs",
    "Package.swift",
    "pubspec.yaml",
    "composer.json",
    "CMakeLists.txt",
    "stack.yaml",
    "deno.json",
    "flake.nix",
];

/// Directory names whose contents are tool-managed, never a user's project (package stores,
/// caches, application support).
const NOT_PROJECT_PARENTS: &[&str] = &[
    "node_modules",
    ".pnpm-store",
    ".pnpm",
    ".npm",
    ".yarn",
    ".cache",
    "Caches",
    "Library",
    ".cargo",
    ".rustup",
    ".gradle",
    ".m2",
    "site-packages",
    ".venv",
    "vendor",
];

/// Cached trend of one volume.
#[derive(Debug, Clone)]
pub struct VolumeTrend {
    computed: Instant,
    trend: Vec<u64>,
    span_secs: u64,
    bytes_per_sec: Option<f64>,
}

/// How long [`Engine::dashboard`] waits for a root's tree to come back from a refresh.
const TREE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

impl Engine {
    /// Computes the dashboard summary over the index roots (`monitor.index_roots`) plus
    /// `extra_roots` (for example the root a client is browsing), counting each path once:
    /// a path inside nested roots is taken from the deepest one. Only loaded roots are
    /// included; nothing is scanned. With `one_filesystem`, only roots and volumes on the
    /// filesystems of `extra_roots` are included (`-x`).
    ///
    /// # Errors
    ///
    /// * [`crate::EngineError::Volume`] if volumes cannot be listed
    /// * [`crate::EngineError::History`] / [`crate::EngineError::Journal`] if history or the
    ///   journal cannot be read
    pub async fn dashboard(
        &self,
        extra_roots: &[PathBuf],
        one_filesystem: bool,
        safe_after: Option<std::time::Duration>,
    ) -> Result<DashboardSummary> {
        let now = unix_now();
        let window = safe_after.map(|d| d.as_secs());
        let (scope, extra) = self.dashboard_scope(extra_roots, one_filesystem).await;
        let items = collect_items(&scope);
        let verdicts = self.verdicts(&scope, &items);

        let mut summary = DashboardSummary {
            generated_at: now,
            safe_after_secs: window,
            ..DashboardSummary::default()
        };
        summarize_items(&mut summary, &items, &verdicts, window, now, &scope);
        let statuses: Vec<ItemStatus> = verdicts.iter().map(|v| v.status(window, now)).collect();

        let volumes = self.volumes().await.unwrap_or_default();
        for stats in volumes
            .into_iter()
            .filter(|v| in_scope(one_filesystem, &extra, Path::new(&v.mount_point)))
        {
            let trend = self.volume_trend(&stats, now).await;
            summary
                .volumes
                .push(volume_summary(stats, &scope, &items, &statuses, trend));
        }
        summary
            .volumes
            .sort_by(|a, b| b.stats.used_fraction().total_cmp(&a.stats.used_fraction()));

        summary.roots = scope
            .iter()
            .map(|r| RootSummary {
                path: r.path.clone(),
                size: r.tree.size(NodeId::ROOT, SizeMode::Allocated),
                scanned_at: r.scanned_at,
                refreshed_at: r.refreshed_at,
                scanning: r.scanning,
            })
            .collect();

        for (window, out) in [
            (86_400, &mut summary.growth_day),
            (7 * 86_400, &mut summary.growth_week),
        ] {
            *out = self.growth(&scope, now - window).await;
        }
        summary.activity = self.activity(now).await;
        let covered: BTreeSet<&Path> = scope.iter().map(|r| r.path.as_path()).collect();
        summary.loading = self
            .wanted_roots(&extra, one_filesystem)
            .into_iter()
            .filter(|root| !covered.contains(root.as_path()))
            .collect();
        Ok(summary)
    }

    /// What "clean safe" selects at the idle window `safe_after` (`None`: each rule's
    /// thresholds), largest first: exactly the paths [`Engine::dashboard`] counts as safe for
    /// the same roots and window.
    pub async fn safe_paths(
        &self,
        extra_roots: &[PathBuf],
        one_filesystem: bool,
        safe_after: Option<std::time::Duration>,
    ) -> Vec<PathBuf> {
        let now = unix_now();
        let window = safe_after.map(|d| d.as_secs());
        let (scope, _) = self.dashboard_scope(extra_roots, one_filesystem).await;
        let items = collect_items(&scope);
        let verdicts = self.verdicts(&scope, &items);
        let mut safe: Vec<&Item<'_>> = items
            .iter()
            .zip(&verdicts)
            .filter(|(_, v)| v.status(window, now) == ItemStatus::Safe)
            .map(|(i, _)| i)
            .collect();
        safe.sort_by_key(|i| std::cmp::Reverse(i.class.size));
        safe.into_iter().map(|i| i.path.to_path_buf()).collect()
    }

    /// Every reclaimable item under `under` (everything when `None`) as the dashboard judges
    /// it at the idle window `safe_after`, largest first: what a map colors by status and
    /// the review queue walks through.
    pub async fn statuses(
        &self,
        extra_roots: &[PathBuf],
        one_filesystem: bool,
        safe_after: Option<std::time::Duration>,
        under: Option<&Path>,
    ) -> Vec<DashboardItem> {
        let now = unix_now();
        let window = safe_after.map(|d| d.as_secs());
        let (scope, _) = self.dashboard_scope(extra_roots, one_filesystem).await;
        let items: Vec<Item<'_>> = collect_items(&scope)
            .into_iter()
            .filter(|i| under.is_none_or(|u| i.path.starts_with(u)))
            .collect();
        let verdicts = self.verdicts(&scope, &items);
        let mut out: Vec<DashboardItem> = items
            .iter()
            .zip(&verdicts)
            .map(|(item, verdict)| dashboard_item(item, verdict, verdict.status(window, now), now))
            .collect();
        out.sort_by_key(|i| std::cmp::Reverse(i.size));
        out
    }

    /// Size history of `paths` since `since`, with the cleans recorded meanwhile.
    ///
    /// # Errors
    ///
    /// * [`crate::EngineError::History`] / [`crate::EngineError::Journal`] if history or the
    ///   journal cannot be read
    pub async fn size_history(&self, paths: &[PathBuf], since: i64) -> Result<SizeHistory> {
        let history = self.inner.store.history();
        let mut series = Vec::with_capacity(paths.len());
        for path in paths {
            let points = history
                .size_series(path, since)
                .await?
                .into_iter()
                .map(|p| (p.at, p.allocated))
                .collect();
            series.push(PathSeries {
                path: path.clone(),
                points,
            });
        }
        let mut cleans: Vec<CleanEvent> = self
            .journal(2_000)
            .await?
            .into_iter()
            .filter(|e| e.at >= since && e.outcome == JournalOutcome::Done && e.undoes.is_none())
            .map(|e| CleanEvent {
                at: e.at,
                freed: e
                    .measured_freed
                    .and_then(|m| u64::try_from(m).ok())
                    .filter(|m| *m > 0)
                    .unwrap_or(e.size),
                path: e.path,
            })
            .collect();
        cleans.sort_by_key(|c| c.at);
        Ok(SizeHistory {
            since,
            series,
            cleans,
        })
    }

    /// The loaded roots a dashboard over the index roots plus `extra_roots` covers (see
    /// [`Engine::dashboard`]), and `extra_roots` made absolute.
    /// The roots a dashboard over the index roots plus `extra` (absolute) should cover,
    /// loaded or not.
    fn wanted_roots(&self, extra: &[PathBuf], one_filesystem: bool) -> BTreeSet<PathBuf> {
        let mut wanted: BTreeSet<PathBuf> = self.index_roots().into_iter().collect();
        for root in extra {
            if let Some(loaded) = self.root_for(root) {
                wanted.insert(loaded);
            }
        }
        wanted.retain(|root| in_scope(one_filesystem, extra, root));
        wanted
    }

    async fn dashboard_scope(
        &self,
        extra_roots: &[PathBuf],
        one_filesystem: bool,
    ) -> (Vec<ScopedRoot>, Vec<PathBuf>) {
        let extra: Vec<PathBuf> = extra_roots
            .iter()
            .filter_map(|root| std::path::absolute(root).ok())
            .collect();
        let wanted = self.wanted_roots(&extra, one_filesystem);
        self.await_trees(&wanted).await;
        (self.scoped_roots(&wanted), extra)
    }

    /// Where each item stands, for every idle window.
    fn verdicts(&self, scope: &[ScopedRoot], items: &[Item<'_>]) -> Vec<Verdict> {
        let safe = SelectSpec::safe();
        let home = self.inner.load.expander.home().map(Path::to_path_buf);
        let mut projects: Vec<TreeProjects<'_>> = scope
            .iter()
            .map(|r| TreeProjects::new(&r.tree, home.as_deref()))
            .collect();
        items
            .iter()
            .map(|item| {
                let class = item.class;
                let staleness = &class.staleness;
                let in_use = if staleness.project_scoped {
                    let projects = &mut projects[item.root];
                    self.in_use_with(item.path, &class.action, |_| projects.root_of(item.path))
                } else {
                    self.running_inside(item.path, &class.action)
                };
                Verdict {
                    eligible: bclean_policy::selectable(&safe, item.path, class, true),
                    in_use,
                    forced: staleness
                        .signals
                        .iter()
                        .find(|s| s.forces_stale)
                        .map(|s| s.detail.clone()),
                    rule_stale: staleness.stale,
                    last_activity: staleness.last_activity,
                }
            })
            .collect()
    }

    /// Waits (up to [`TREE_WAIT`]) for loaded roots among `wanted` whose tree is out for a
    /// shallow refresh, which takes milliseconds: a summary computed meanwhile would leave the
    /// root out, and its numbers would jump between refreshes.
    async fn await_trees(&self, wanted: &BTreeSet<PathBuf>) {
        for slot in self.slots() {
            let out = wanted.contains(&slot.root) && {
                let state = slot.state.read();
                state.tree.is_none() && state.generation > 0 && state.progress.is_none()
            };
            if out {
                let _ = tokio::time::timeout(TREE_WAIT, slot.op.lock()).await;
            }
        }
    }

    /// Loaded roots among `wanted`, outermost first.
    fn scoped_roots(&self, wanted: &BTreeSet<PathBuf>) -> Vec<ScopedRoot> {
        let mut scope: Vec<ScopedRoot> = self
            .slots()
            .into_iter()
            .filter(|slot| wanted.contains(&slot.root))
            .filter_map(|slot| {
                let state = slot.state.read();
                Some(ScopedRoot {
                    logical: logical(&slot.root),
                    path: slot.root.clone(),
                    tree: state.tree.clone()?,
                    classes: state.classes.clone(),
                    scanned_at: state.scanned_at,
                    refreshed_at: state.refreshed_at,
                    scanning: state.progress.is_some(),
                })
            })
            .collect();
        scope.sort_by_key(|r| r.logical.components().count());
        scope
    }

    /// Volume trend and growth rate, cached for [`TREND_TTL`].
    async fn volume_trend(&self, stats: &VolumeStats, now: i64) -> VolumeTrend {
        if let Some(cached) = self.inner.volume_trends.lock().get(&stats.mount_point)
            && cached.computed.elapsed() < TREND_TTL
        {
            return cached.clone();
        }
        let samples = self
            .volume_history(&stats.mount_point, now - TREND_SECS)
            .await
            .unwrap_or_default();
        let points: Vec<(i64, u64)> = samples.iter().map(|s| (s.at, s.used())).collect();
        let (trend, span_secs) = trend_points(&points, (now, stats.used()));
        let trend = VolumeTrend {
            computed: Instant::now(),
            trend,
            span_secs,
            bytes_per_sec: growth_rate(&points, now),
        };
        self.inner
            .volume_trends
            .lock()
            .insert(stats.mount_point.clone(), trend.clone());
        trend
    }

    /// Largest growth since `since` across the scoped roots.
    async fn growth(&self, scope: &[ScopedRoot], since: i64) -> Vec<GrowthItem> {
        let mut out: BTreeMap<PathBuf, GrowthItem> = BTreeMap::new();
        for root in scope {
            for entry in self
                .top_growth(&root.path, since, TOP_GROWTH * 4)
                .await
                .unwrap_or_default()
            {
                out.entry(entry.path.clone()).or_insert(GrowthItem {
                    path: entry.path,
                    from: entry.from,
                    to: entry.to,
                });
            }
        }
        let out: Vec<GrowthItem> = out.into_values().filter(|g| g.delta() > 0).collect();
        collapse_growth(out)
    }

    /// Journal totals for the last week, alerts, and daemon health.
    async fn activity(&self, now: i64) -> ActivitySummary {
        let entries = self.journal(1_000).await.unwrap_or_default();
        let undone: BTreeSet<&str> = entries.iter().filter_map(|e| e.undoes.as_deref()).collect();
        let mut activity = ActivitySummary::default();
        for entry in &entries {
            if entry.outcome != JournalOutcome::Done
                || entry.undoes.is_some()
                || undone.contains(entry.id.as_str())
            {
                continue;
            }
            let freed = match entry.performed {
                Some(PerformedAction::Trash | PerformedAction::Undo) | None => 0,
                Some(_) => entry
                    .measured_freed
                    .and_then(|m| u64::try_from(m).ok())
                    .filter(|m| *m > 0)
                    .unwrap_or(entry.size),
            };
            if activity.last_action.is_none() {
                activity.last_action = Some(LastAction {
                    id: entry.id.clone(),
                    at: entry.at,
                    path: entry.path.clone(),
                    freed,
                    reversible: entry.undo.is_some(),
                });
            }
            if entry.at >= now - 7 * 86_400 {
                activity.freed_week += freed;
                activity.actions_week += 1;
            }
        }
        let alerts = self.alerts();
        activity.alerts = alerts.len() as u64;
        activity.top_alert = alerts
            .iter()
            .max_by_key(|a| (severity_rank(a.severity), a.at))
            .map(|a| a.title.clone());
        for root in self.root_statuses() {
            activity.full_scans += root.full_scans;
            activity.refreshes += root.refreshes;
        }
        activity.watchers.clone_from(&self.inner.watchers.lock());
        activity
    }
}

/// The [`TOP_GROWTH`] largest growths, without listing a directory and the one inside it that
/// explains its growth: rollups record every level of a growing path, so `~/GitHub`,
/// `~/GitHub/work`, and `~/GitHub/work/target` all grew.
///
/// * A directory around a listed one that grew more is left out (what else changed inside it
///   netted out).
/// * A directory inside a listed one that accounts for at least half its growth replaces it:
///   the deeper path says where the space went.
fn collapse_growth(mut growth: Vec<GrowthItem>) -> Vec<GrowthItem> {
    growth.sort_by_key(|g| std::cmp::Reverse(g.delta()));
    let mut kept: Vec<GrowthItem> = Vec::new();
    for item in growth {
        if kept.iter().any(|k| k.path.starts_with(&item.path)) {
            continue;
        }
        if let Some(outer) = kept
            .iter()
            .position(|k| item.path.starts_with(&k.path) && item.delta() * 2 >= k.delta())
        {
            kept[outer] = item;
            continue;
        }
        if kept.len() < TOP_GROWTH {
            kept.push(item);
        }
    }
    kept.sort_by_key(|g| std::cmp::Reverse(g.delta()));
    kept
}

const fn severity_rank(severity: Severity) -> u8 {
    match severity {
        Severity::Info => 0,
        Severity::Warning => 1,
        Severity::Critical => 2,
    }
}

/// Whether `path` is in the dashboard's scope: with `one_filesystem`, only what lies on the
/// filesystem of one of `extra` (the browsed roots).
fn in_scope(one_filesystem: bool, extra: &[PathBuf], path: &Path) -> bool {
    !one_filesystem || extra.iter().any(|e| same_filesystem(e, path))
}

/// Where one item stands for "clean safe", at any idle window.
#[derive(Debug, Clone)]
struct Verdict {
    /// An automatic clean takes it once it is stale ([`SelectSpec::safe`]).
    eligible: bool,
    /// What uses it right now: never selected while set.
    in_use: Option<String>,
    /// Detail of a signal that makes it stale whatever the window (a merged branch).
    forced: Option<String>,
    /// Stale by its rule's own thresholds.
    rule_stale: bool,
    /// Its (or its project's) last activity, judged against an idle window.
    last_activity: Option<i64>,
}

impl Verdict {
    /// Stale at the idle `window` (`None`: the rule's thresholds): forced, or idle at least
    /// `window`. No known activity keeps the rule's verdict.
    fn stale(&self, window: Option<u64>, now: i64) -> bool {
        let Some(window) = window else {
            return self.rule_stale;
        };
        if self.forced.is_some() {
            return true;
        }
        self.last_activity.map_or(self.rule_stale, |last| {
            u64::try_from(now.saturating_sub(last)).unwrap_or(0) >= window
        })
    }

    fn status(&self, window: Option<u64>, now: i64) -> ItemStatus {
        if self.in_use.is_some() {
            ItemStatus::InUse
        } else if !self.stale(window, now) {
            ItemStatus::Recent
        } else if self.eligible {
            ItemStatus::Safe
        } else {
            ItemStatus::Review
        }
    }

    /// Detail for `status`: what uses it, what made it stale regardless of the window, or why
    /// it needs a decision.
    fn note(&self, status: ItemStatus, class: &Classification) -> Option<String> {
        match status {
            ItemStatus::InUse => self.in_use.clone(),
            ItemStatus::Safe => self.forced.clone(),
            ItemStatus::Recent => None,
            ItemStatus::Review => Some(
                if matches!(class.action, bclean_model::ActionSpec::Report) {
                    "report only: cleaning it is up to you"
                } else if class.ephemeral.is_none() {
                    "durable data: not regenerable"
                } else if !class.auto {
                    "its rule never cleans automatically"
                } else {
                    "too small to clean automatically"
                }
                .to_owned(),
            ),
        }
    }
}

/// Project roots found in a root's in-memory tree the way
/// [`bclean_staleness::find_project_root`] finds them on disk (from the path up, below home:
/// the nearest directory holding `.git`, else the nearest holding a project manifest), without
/// a syscall: the dashboard asks for tens of thousands of items.
struct TreeProjects<'a> {
    tree: &'a Tree,
    finder: PathFinder<'a>,
    home: Option<NodeId>,
    /// Per directory: the nearest `.git` holder and the nearest manifest holder at or above.
    memo: BTreeMap<NodeId, (Option<NodeId>, Option<NodeId>)>,
}

impl<'a> TreeProjects<'a> {
    fn new(tree: &'a Tree, home: Option<&Path>) -> Self {
        let mut finder = PathFinder::new(tree);
        let home = home.and_then(|h| finder.find(h));
        Self {
            tree,
            finder,
            home,
            memo: BTreeMap::new(),
        }
    }

    fn root_of(&mut self, path: &Path) -> Option<PathBuf> {
        let node = self.finder.find(path)?;
        let (git, manifest) = self.lookup(node);
        git.or(manifest)
            .map(|id| crate::firmlinked(&self.tree.path(id)))
    }

    fn lookup(&mut self, node: NodeId) -> (Option<NodeId>, Option<NodeId>) {
        let tree = self.tree;
        let mut chain = Vec::new();
        let mut above = (None, None);
        let mut cur = Some(node);
        while let Some(id) = cur {
            if let Some(&known) = self.memo.get(&id) {
                above = known;
                break;
            }
            // Home and the top are never a project.
            if Some(id) == self.home || tree.parent(id).is_none() {
                break;
            }
            chain.push(id);
            cur = tree.parent(id);
        }
        for &id in chain.iter().rev() {
            let (mut git, mut manifest) = above;
            for child in tree.children(id) {
                let Some(name) = tree.name(child).to_str() else {
                    continue;
                };
                if name == ".git" {
                    git = Some(id);
                } else if tree.kind(child) == bclean_tree::EntryKind::File
                    && bclean_staleness::DEFAULT_PROJECT_MARKERS.contains(&name)
                {
                    manifest = Some(id);
                }
            }
            above = (git, manifest);
            self.memo.insert(id, above);
        }
        above
    }
}

/// A loaded root in the dashboard's scope.
struct ScopedRoot {
    path: PathBuf,
    /// `path` through macOS firmlinks (see [`logical`]), for nesting comparisons.
    logical: PathBuf,
    tree: std::sync::Arc<Tree>,
    classes: BTreeMap<PathBuf, Classification>,
    scanned_at: Option<i64>,
    refreshed_at: Option<i64>,
    scanning: bool,
}

/// A reclaimable, top-level classified path and the root it was taken from.
struct Item<'a> {
    path: &'a Path,
    class: &'a Classification,
    root: usize,
}

/// Reclaimable classified paths with something to reclaim (a trimmed `target/` keeps its
/// classification at zero bytes), each from the deepest root containing it, without paths
/// nested inside another listed path.
fn collect_items(scope: &[ScopedRoot]) -> Vec<Item<'_>> {
    let deepest = |path: &Path| {
        let path = logical(path);
        scope.iter().rposition(|r| path.starts_with(&r.logical))
    };
    let mut items: Vec<Item<'_>> = scope
        .iter()
        .enumerate()
        .flat_map(|(index, root)| {
            root.classes
                .iter()
                .filter(move |(path, class)| {
                    class.is_reclaimable() && class.size > 0 && deepest(path) == Some(index)
                })
                .map(move |(path, class)| Item {
                    path,
                    class,
                    root: index,
                })
        })
        .collect();
    items.sort_by(|a, b| a.path.cmp(b.path));
    let mut top: Vec<Item<'_>> = Vec::with_capacity(items.len());
    for item in items {
        if !top.last().is_some_and(|t| item.path.starts_with(t.path)) {
            top.push(item);
        }
    }
    top
}

#[allow(clippy::too_many_lines)] // one pass filling every section
fn summarize_items(
    summary: &mut DashboardSummary,
    items: &[Item<'_>],
    verdicts: &[Verdict],
    window: Option<u64>,
    now: i64,
    scope: &[ScopedRoot],
) {
    let mut kinds: BTreeMap<Option<EphemeralKind>, KindBucket> = BTreeMap::new();
    let mut categories: BTreeMap<Option<String>, CategoryBucket> = BTreeMap::new();
    let mut projects: BTreeMap<PathBuf, ProjectSummary> = BTreeMap::new();
    let mut project_entries: BTreeMap<PathBuf, Vec<(u64, String)>> = BTreeMap::new();
    let mut marker_cache: Vec<BTreeMap<NodeId, bool>> = vec![BTreeMap::new(); scope.len()];
    let mut finders: Vec<PathFinder<'_>> = scope.iter().map(|r| PathFinder::new(&r.tree)).collect();
    let statuses: Vec<ItemStatus> = verdicts.iter().map(|v| v.status(window, now)).collect();
    let reclaim = &mut summary.reclaimable;
    for ((item, verdict), &status) in items.iter().zip(verdicts).zip(&statuses) {
        let class = item.class;
        let size = class.size;
        let safe_bytes = if status == ItemStatus::Safe { size } else { 0 };
        reclaim.total += size;
        reclaim.items += 1;
        match status {
            ItemStatus::Safe => {
                reclaim.safe += size;
                reclaim.safe_items += 1;
            }
            ItemStatus::InUse => reclaim.in_use += size,
            ItemStatus::Recent => reclaim.recent += size,
            ItemStatus::Review => {}
        }
        match (class.ephemeral.is_some(), verdict.stale(window, now)) {
            (true, true) => reclaim.ephemeral_stale += size,
            (true, false) => reclaim.ephemeral_fresh += size,
            (false, _) => reclaim.durable_stale += size,
        }
        let kind = class.ephemeral.as_ref().map(|e| e.kind);
        let bucket = kinds.entry(kind).or_insert(KindBucket {
            kind,
            bytes: 0,
            items: 0,
            safe: 0,
        });
        bucket.bytes += size;
        bucket.items += 1;
        bucket.safe += safe_bytes;
        let bucket = categories
            .entry(class.category.clone())
            .or_insert_with(|| CategoryBucket {
                category: class.category.clone(),
                bytes: 0,
                items: 0,
                safe: 0,
            });
        bucket.bytes += size;
        bucket.items += 1;
        bucket.safe += safe_bytes;

        let root = &scope[item.root];
        if let Some(project) = project_of(
            &mut finders[item.root],
            &root.tree,
            &root.path,
            item.path,
            &mut marker_cache[item.root],
        ) {
            let entry = projects
                .entry(project.clone())
                .or_insert_with(|| ProjectSummary {
                    path: project.clone(),
                    bytes: 0,
                    items: 0,
                    safe: 0,
                    entries: Vec::new(),
                    paths: Vec::new(),
                    last_activity: None,
                });
            entry.bytes += size;
            entry.items += 1;
            entry.safe += safe_bytes;
            entry.paths.push(item.path.to_path_buf());
            entry.last_activity = entry.last_activity.max(class.staleness.last_activity);
            project_entries.entry(project).or_default().push((
                size,
                item.path
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            ));
        }
    }
    reclaim.active = reclaim.in_use + reclaim.recent;
    reclaim.windows = SAFE_AFTER_STEPS
        .iter()
        .map(|&step| {
            let (bytes, items) = items
                .iter()
                .zip(verdicts)
                .filter(|(_, v)| v.status(step, now) == ItemStatus::Safe)
                .fold((0, 0), |(bytes, n), (i, _)| (bytes + i.class.size, n + 1));
            WindowTotal {
                safe_after_secs: step,
                bytes,
                items,
            }
        })
        .collect();

    summary.by_kind = kinds.into_values().collect();
    summary.by_kind.sort_by_key(|b| std::cmp::Reverse(b.bytes));
    summary.by_category = categories.into_values().collect();
    summary
        .by_category
        .sort_by_key(|b| std::cmp::Reverse(b.bytes));
    summary.top_items = top_items(items, verdicts, &statuses, now);
    let mut safe_items: Vec<&Item<'_>> = items
        .iter()
        .zip(&statuses)
        .filter(|(_, s)| **s == ItemStatus::Safe)
        .map(|(i, _)| i)
        .collect();
    safe_items.sort_by_key(|i| std::cmp::Reverse(i.class.size));
    summary.reclaimable.safe_paths = safe_items.iter().map(|i| i.path.to_path_buf()).collect();
    summary.projects = top_projects(projects, project_entries);
}

/// The largest items, whatever their status: the biggest space is what matters on a full
/// disk, and what keeps it from being safe is shown with it.
fn top_items(
    items: &[Item<'_>],
    verdicts: &[Verdict],
    statuses: &[ItemStatus],
    now: i64,
) -> Vec<DashboardItem> {
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(items[i].class.size));
    order
        .into_iter()
        .take(TOP_ITEMS)
        .map(|i| dashboard_item(&items[i], &verdicts[i], statuses[i], now))
        .collect()
}

/// One item as the dashboard lists it.
fn dashboard_item(
    item: &Item<'_>,
    verdict: &Verdict,
    status: ItemStatus,
    now: i64,
) -> DashboardItem {
    let class = item.class;
    DashboardItem {
        path: item.path.to_path_buf(),
        size: class.size,
        category: class.category.clone(),
        kind: class.ephemeral.as_ref().map(|e| e.kind),
        // Idle as judged: the project's, for build output.
        idle_secs: verdict
            .last_activity
            .map(|last| u64::try_from(now.saturating_sub(last)).unwrap_or(0))
            .or(class.staleness.idle_secs),
        stale: status != ItemStatus::Recent && status != ItemStatus::InUse,
        score: class.score,
        safe: status == ItemStatus::Safe,
        active: matches!(status, ItemStatus::InUse | ItemStatus::Recent),
        status,
        note: verdict.note(status, class),
    }
}

/// The largest projects, each with the names of its largest entries.
fn top_projects(
    projects: BTreeMap<PathBuf, ProjectSummary>,
    mut project_entries: BTreeMap<PathBuf, Vec<(u64, String)>>,
) -> Vec<ProjectSummary> {
    let mut projects: Vec<ProjectSummary> = projects
        .into_values()
        .map(|mut p| {
            if let Some(mut names) = project_entries.remove(&p.path) {
                names.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
                let mut seen = BTreeSet::new();
                p.entries = names
                    .into_iter()
                    .filter(|(_, n)| seen.insert(n.clone()))
                    .map(|(_, n)| n)
                    .take(4)
                    .collect();
            }
            p
        })
        .collect();
    projects.sort_by_key(|p| std::cmp::Reverse(p.bytes));
    projects.truncate(TOP_PROJECTS);
    projects
}

/// The nearest directory above `path` (inside `root`, excluding `root` itself) that holds a
/// project marker, looked up in the in-memory tree.
fn project_of(
    finder: &mut PathFinder<'_>,
    tree: &Tree,
    root: &Path,
    path: &Path,
    cache: &mut BTreeMap<NodeId, bool>,
) -> Option<PathBuf> {
    let mut dir = path.parent()?;
    let managed = dir.strip_prefix(root).is_ok_and(|rel| {
        rel.components().any(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|name| NOT_PROJECT_PARENTS.contains(&name))
        })
    });
    if managed {
        return None;
    }
    // Up through the tree's parent links, alongside the path: resolving every ancestor by
    // path from the root cost a third of the dashboard.
    let mut node = finder.find(dir)?;
    while dir.starts_with(root) && dir != root {
        let is_project = *cache.entry(node).or_insert_with(|| {
            tree.children(node).any(|child| {
                tree.name(child)
                    .to_str()
                    .is_some_and(|n| PROJECT_MARKERS.contains(&n))
            })
        });
        if is_project {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
        node = tree.parent(node)?;
    }
    None
}

fn volume_summary(
    stats: VolumeStats,
    scope: &[ScopedRoot],
    items: &[Item<'_>],
    statuses: &[ItemStatus],
    trend: VolumeTrend,
) -> VolumeSummary {
    let device = device_of(Path::new(&stats.mount_point));
    let on_volume = |path: &Path| {
        device.map_or_else(
            || path.starts_with(&stats.mount_point),
            |dev| device_of(path) == Some(dev),
        )
    };
    let counted: Vec<usize> = (0..scope.len())
        .filter(|&i| on_volume(&scope[i].path))
        .collect();
    // Outermost counted roots only, so nested roots are not counted twice.
    let indexed = counted
        .iter()
        .filter(|&&i| {
            !counted
                .iter()
                .any(|&j| j != i && scope[i].logical.starts_with(&scope[j].logical))
        })
        .map(|&i| scope[i].tree.size(NodeId::ROOT, SizeMode::Allocated))
        .sum();
    let on_this = || {
        items
            .iter()
            .zip(statuses)
            .filter(|(item, _)| counted.contains(&item.root))
    };
    let reclaimable = on_this().map(|(item, _)| item.class.size).sum();
    let bytes = |wanted: &[ItemStatus]| -> u64 {
        on_this()
            .filter(|(_, status)| wanted.contains(status))
            .map(|(item, _)| item.class.size)
            .sum()
    };
    let active = bytes(&[ItemStatus::InUse, ItemStatus::Recent]);
    let safe = bytes(&[ItemStatus::Safe]);
    let growth_per_day = trend.bytes_per_sec.map(|rate| {
        #[allow(clippy::cast_possible_truncation)] // bytes/day fits comfortably in i64
        let per_day = (rate * 86_400.0).round() as i64;
        per_day
    });
    let full_in_secs = trend.bytes_per_sec.filter(|rate| *rate > 0.0).map(|rate| {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )] // a positive, finite estimate in seconds
        let secs = (stats.available as f64 / rate) as u64;
        secs
    });
    // A lone APFS volume still reports a little less than its container uses (metadata):
    // only a real neighbor (the Nix store, the system volume) is worth showing apart.
    let own_used = bclean_watch::volume_own_used(Path::new(&stats.mount_point))
        .filter(|own| stats.used().saturating_sub(*own) >= (stats.total / 100).max(1 << 30));
    VolumeSummary {
        own_used,
        stats,
        indexed,
        reclaimable,
        active,
        safe,
        trend: trend.trend,
        trend_span_secs: trend.span_secs,
        growth_per_day,
        full_in_secs,
    }
}

/// `path` through macOS firmlinks: `/Users/me` lies inside a root opened at
/// `/System/Volumes/Data`. Compared by spelling alone, the two roots overlap without nesting
/// and are counted twice.
fn logical(path: &Path) -> PathBuf {
    crate::firmlinked(path)
}

#[cfg(unix)]
fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
const fn device_of(_path: &Path) -> Option<u64> {
    None
}

/// `a` and `b` are on one filesystem (by device; by drive prefix where devices are unknown).
fn same_filesystem(a: &Path, b: &Path) -> bool {
    match (device_of(a), device_of(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a.components().next() == b.components().next(),
    }
}

/// Resamples `(at, used)` points to at most [`TREND_POINTS`] evenly spaced values ending
/// with `latest`. Returns the values and the time they span.
fn trend_points(points: &[(i64, u64)], latest: (i64, u64)) -> (Vec<u64>, u64) {
    let Some(&(first, _)) = points.first() else {
        return (vec![latest.1], 0);
    };
    let span = (latest.0 - first).max(1);
    let buckets = TREND_POINTS.min(points.len().max(1));
    let mut out = vec![None; buckets];
    for &(at, used) in points {
        let offset = u64::try_from(at - first).unwrap_or(0);
        let index = usize::try_from(offset * buckets as u64 / u64::try_from(span).unwrap_or(1))
            .unwrap_or(0)
            .min(buckets - 1);
        out[index] = Some(used);
    }
    let mut last = points[0].1;
    let mut values: Vec<u64> = out
        .into_iter()
        .map(|v| {
            last = v.unwrap_or(last);
            last
        })
        .collect();
    if let Some(end) = values.last_mut() {
        *end = latest.1;
    }
    (values, u64::try_from(span).unwrap_or(0))
}

/// Least-squares growth of used bytes per second over the last [`RATE_SECS`], when the
/// samples span at least [`MIN_RATE_SPAN_SECS`].
#[allow(clippy::cast_precision_loss)] // regression over byte counts; f64 precision suffices
fn growth_rate(points: &[(i64, u64)], now: i64) -> Option<f64> {
    let recent: Vec<(f64, f64)> = points
        .iter()
        .filter(|(at, _)| *at >= now - RATE_SECS)
        .map(|&(at, used)| ((at - now) as f64, used as f64))
        .collect();
    let (first, last) = (recent.first()?, recent.last()?);
    if recent.len() < 3 || last.0 - first.0 < MIN_RATE_SPAN_SECS as f64 {
        return None;
    }
    let n = recent.len() as f64;
    let mean_x = recent.iter().map(|p| p.0).sum::<f64>() / n;
    let mean_y = recent.iter().map(|p| p.1).sum::<f64>() / n;
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for (x, y) in &recent {
        sxy = (x - mean_x).mul_add(y - mean_y, sxy);
        sxx = (x - mean_x).mul_add(x - mean_x, sxx);
    }
    (sxx > 0.0).then(|| sxy / sxx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trend_resamples_and_ends_at_latest() {
        let points: Vec<(i64, u64)> = (0..1_000_u64)
            .map(|i| (i64::try_from(i * 60).unwrap(), 1_000 + i))
            .collect();
        let (trend, span) = trend_points(&points, (60_000, 5_000));
        assert_eq!(trend.len(), TREND_POINTS);
        assert!(trend.windows(2).all(|w| w[0] <= w[1]), "{trend:?}");
        assert_eq!(*trend.last().unwrap(), 5_000);
        assert_eq!(span, 60_000);
        assert_eq!(trend_points(&[], (10, 7)), (vec![7], 0));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn data_volume_roots_contain_their_firmlinked_paths() {
        let data = logical(Path::new("/System/Volumes/Data"));
        assert_eq!(data, Path::new("/"));
        assert!(logical(Path::new("/Users/me")).starts_with(&data));
        assert_eq!(
            logical(Path::new("/System/Volumes/Data/Users/me/x")),
            Path::new("/Users/me/x")
        );
        assert_eq!(
            logical(Path::new("/System/Library")),
            Path::new("/System/Library")
        );
    }

    #[test]
    fn projects_are_marker_dirs_outside_tool_managed_trees() {
        use bclean_tree::{EntryKind, EntryMeta};
        use std::ffi::OsStr;
        let mut tree = Tree::new("/h", EntryMeta::dir());
        let dir = |tree: &mut Tree, parent, name: &str| {
            tree.add_child_raw(parent, OsStr::new(name), EntryMeta::dir())
        };
        let file = |tree: &mut Tree, parent, name: &str| {
            tree.add_child_raw(
                parent,
                OsStr::new(name),
                EntryMeta::new(EntryKind::File, 1, 1, 0),
            );
        };
        let github = dir(&mut tree, NodeId::ROOT, "GitHub");
        let project = dir(&mut tree, github, "p");
        file(&mut tree, project, "Cargo.toml");
        let target = dir(&mut tree, project, "target");
        dir(&mut tree, target, "debug");
        let cache = dir(&mut tree, NodeId::ROOT, ".cache");
        let pkg = dir(&mut tree, cache, "pkg");
        file(&mut tree, pkg, "package.json");
        dir(&mut tree, pkg, "node_modules");
        file(&mut tree, NodeId::ROOT, "flake.nix");

        let mut cache_map = BTreeMap::new();
        let mut finder = PathFinder::new(&tree);
        let root = Path::new("/h");
        assert_eq!(
            project_of(
                &mut finder,
                &tree,
                root,
                Path::new("/h/GitHub/p/target"),
                &mut cache_map
            ),
            Some(PathBuf::from("/h/GitHub/p"))
        );
        assert_eq!(
            project_of(
                &mut finder,
                &tree,
                root,
                Path::new("/h/GitHub/p/target/debug"),
                &mut cache_map
            ),
            Some(PathBuf::from("/h/GitHub/p"))
        );
        // Inside a cache: not a project, even with a manifest.
        assert_eq!(
            project_of(
                &mut finder,
                &tree,
                root,
                Path::new("/h/.cache/pkg/node_modules"),
                &mut cache_map
            ),
            None
        );
        // The root itself (a dotfiles repo, say) never counts.
        assert_eq!(
            project_of(
                &mut finder,
                &tree,
                root,
                Path::new("/h/GitHub"),
                &mut cache_map
            ),
            None
        );
    }

    #[test]
    fn growth_lists_the_directory_that_explains_it() {
        let item = |path: &str, delta: u64| GrowthItem {
            path: PathBuf::from(path),
            from: 0,
            to: delta,
        };
        let kept = collapse_growth(vec![
            item("/h/GitHub", 31),
            item("/h/GitHub/wt", 41),
            item("/h/GitHub/wt/agent", 50),
            item("/h/GitHub/big/target", 65),
            item("/h/data", 100),
            item("/h/data/a", 30),
        ]);
        let paths: Vec<&str> = kept.iter().map(|g| g.path.to_str().unwrap()).collect();
        // Ancestors that grew less than a listed child are explained by it; a child with
        // under half its parent's growth is listed beside it.
        assert_eq!(
            paths,
            [
                "/h/data",
                "/h/GitHub/big/target",
                "/h/GitHub/wt/agent",
                "/h/data/a"
            ]
        );
        // A child with most of its parent's growth takes its place.
        let kept = collapse_growth(vec![item("/h/x", 100), item("/h/x/y", 60)]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path, Path::new("/h/x/y"));
    }

    #[test]
    fn verdicts_judge_each_window() {
        let now = 1_000_000;
        let verdict = Verdict {
            eligible: true,
            in_use: None,
            forced: None,
            rule_stale: false,
            last_activity: Some(now - 7_200),
        };
        assert_eq!(verdict.status(None, now), ItemStatus::Recent);
        assert_eq!(verdict.status(Some(3_600), now), ItemStatus::Safe);
        assert_eq!(verdict.status(Some(86_400), now), ItemStatus::Recent);
        let manual = Verdict {
            eligible: false,
            ..verdict.clone()
        };
        assert_eq!(manual.status(Some(3_600), now), ItemStatus::Review);
        let busy = Verdict {
            in_use: Some("cargo is working in it".into()),
            ..verdict.clone()
        };
        assert_eq!(busy.status(Some(0), now), ItemStatus::InUse);
        let merged = Verdict {
            forced: Some("branch merged".into()),
            ..verdict
        };
        assert_eq!(merged.status(Some(30 * 86_400), now), ItemStatus::Safe);
    }

    #[test]
    fn growth_rate_needs_enough_history() {
        let now = 1_000_000;
        // 1 MB per hour for a day.
        let points: Vec<(i64, u64)> = (0..=24_u64)
            .map(|h: u64| {
                (
                    now - (24 - i64::try_from(h).unwrap()) * 3_600,
                    10_000_000 + h * 1_000_000,
                )
            })
            .collect();
        let rate = growth_rate(&points, now).unwrap();
        assert!(rate.mul_add(3_600.0, -1_000_000.0).abs() < 1.0, "{rate}");
        assert_eq!(growth_rate(&points[20..], now), None, "only 4 hours");
    }
}
