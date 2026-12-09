#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The bclean engine: everything the daemon and local (`--no-daemon`) mode share.
//!
//! An [`Engine`] owns the loaded configuration and compiled rules, the persistent index
//! ([`bclean_index::Store`]: snapshots + history), the action [`Journal`], the in-memory trees
//! and classifications of every indexed root, the policy engine, and the alert router.
//!
//! * Scans run on `spawn_blocking` with the rules prune oracle ([`RulesOracle`]), are
//!   classified (with staleness), persisted as snapshots, and announced as protocol
//!   [`Event`]s on a broadcast channel ([`Engine::subscribe`]).
//! * Incremental updates ([`Engine::apply_dirty`], [`Engine::apply_batch`],
//!   [`Engine::rescan`]) rescan directories, graft them into the tree, re-classify the affected
//!   subtrees, bump the root's generation, and persist.
//! * Cleaning builds [`Plan`]s from paths ([`Engine::plan_for_paths`]) and executes them through
//!   the actions [`bclean_actions::Executor`], journaling every attempted item as it finishes.
//! * Monitoring samples volumes, records history rollups with retention, evaluates policies
//!   (prefetching history into a [`MemoryHistory`]), executes shadow/enforced plans, and raises
//!   alerts.
//!
//! The engine is UI-agnostic: it never prints and never talks to sockets.

mod dashboard;
mod refresh;
mod select;
mod volumes;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bclean_actions::{
    CancelToken, Candidate, ExecutionReport, Executor, ExecutorOptions, ItemOutcome, ItemResult,
    Journal, JournalEntry, JournalError, Plan, Progress, ProtectError, Protector, UndoError,
};
use bclean_alerts::{AlertRouter, BmuxBuffer};
use bclean_config::{AppDirs, ConfigError, ExpandError, Expander, LoadOptions, LoadedConfig};
use bclean_index::{HistoryError, SnapshotMeta, Store, StoreError};
use bclean_model::{
    ActionSpec, AlertEvent, AlertSink, BudgetSpec, Classification, Confidence, Config, Reason,
    SelectSpec, Staleness, TriggerSpec, VolumeStats,
};
use bclean_policy::{Firing, MemoryHistory, PolicyEngine, PolicyError};
use bclean_protocol::{
    ClassifiedPath, DaemonStatus, Event, GrowthEntry, RootStatus, ScanProgressInfo, SnapshotRef,
};
use bclean_rules::{Explanation, RuleError, RuleSet};
use bclean_scan::{ProgressSnapshot, ScanBackend, ScanError, ScanOptions, ScanProgress};
use bclean_staleness::unix_now;
use bclean_tree::{NodeFlags, NodeId, SizeMode, Tree};
use bclean_watch::{ChangeBatch, VolumeError, WatchConfig, WatchCursor};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};

pub use refresh::{Refresh, RefreshMode, RulesOracle};
pub use select::{Selection, SortOrder, sort_items};
pub use volumes::volume_roots;

/// Roots added and removed by [`Engine::refresh_volume_roots`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RootChanges {
    /// Roots that appeared.
    pub added: Vec<PathBuf>,
    /// Roots that disappeared.
    pub removed: Vec<PathBuf>,
}

impl RootChanges {
    /// Nothing changed.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

/// Lookback used when prefetching volume samples for policy evaluation.
const VOLUME_LOOKBACK_SECS: i64 = 30 * 86_400;

/// Errors from the engine.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// Configuration could not be loaded.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// A path could not be expanded.
    #[error(transparent)]
    Expand(#[from] ExpandError),
    /// Rules failed to compile.
    #[error(transparent)]
    Rules(#[from] RuleError),
    /// Index store failure.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// History database failure.
    #[error(transparent)]
    History(#[from] HistoryError),
    /// Journal failure.
    #[error(transparent)]
    Journal(#[from] JournalError),
    /// Scan failure.
    #[error(transparent)]
    Scan(#[from] ScanError),
    /// Invalid protected-path pattern.
    #[error(transparent)]
    Protect(#[from] ProtectError),
    /// Invalid policy.
    #[error(transparent)]
    Policy(#[from] PolicyError),
    /// Undo failure.
    #[error(transparent)]
    Undo(#[from] UndoError),
    /// Volume enumeration failure.
    #[error(transparent)]
    Volume(#[from] VolumeError),
    /// Filesystem error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Something requested does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// Invalid request.
    #[error("invalid: {0}")]
    Invalid(String),
    /// A background task panicked or was cancelled.
    #[error("background task failed: {0}")]
    Join(String),
}

impl EngineError {
    /// Stable machine code for IPC errors.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_)
            | Self::Undo(UndoError::NotFound(_))
            | Self::Scan(ScanError::Root { .. }) => "NOT_FOUND",
            Self::Invalid(_)
            | Self::Config(_)
            | Self::Expand(_)
            | Self::Rules(_)
            | Self::Protect(_)
            | Self::Policy(_)
            | Self::Undo(_) => "INVALID",
            _ => "INTERNAL",
        }
    }
}

impl From<tokio::task::JoinError> for EngineError {
    fn from(e: tokio::task::JoinError) -> Self {
        Self::Join(e.to_string())
    }
}

/// Result alias.
pub type Result<T, E = EngineError> = std::result::Result<T, E>;

/// How to construct an [`Engine`].
#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// Configuration layers to load.
    pub load: LoadOptions,
    /// Override of the data directory (snapshots, history, journal).
    pub data_dir: Option<PathBuf>,
    /// Never index drives other than `monitor.index_roots` (`-x`), whatever
    /// `monitor.index_volumes` says.
    pub one_filesystem: bool,
}

impl EngineOptions {
    /// Options for the current process with an optional explicit `--config` file.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Config`] if the working directory cannot be determined
    pub fn from_process(config: Option<PathBuf>) -> Result<Self> {
        Ok(Self {
            load: LoadOptions::from_process()?.with_explicit(config),
            data_dir: None,
            one_filesystem: false,
        })
    }
}

/// Loaded configuration plus compiled rules.
#[derive(Debug)]
pub struct Settings {
    /// Composed configuration with provenance.
    pub loaded: LoadedConfig,
    /// Compiled rules.
    pub rules: Arc<RuleSet>,
    /// Expander used for `~` / env expansion.
    pub expander: Expander,
}

impl Settings {
    /// `monitor.index_roots`, expanded and made absolute (missing directories are skipped).
    #[must_use]
    pub fn index_roots(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = self
            .config()
            .monitor
            .index_roots
            .iter()
            .filter_map(|r| match self.expander.expand_path(r) {
                Ok(p) => std::path::absolute(p).ok(),
                Err(e) => {
                    log::warn!("cannot expand index root {r}: {e}");
                    None
                }
            })
            .filter(|p| p.is_dir())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Loads configuration and compiles its rules.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Config`] if loading fails
    /// * [`EngineError::Rules`] if a rule does not compile
    pub fn load(options: &LoadOptions) -> Result<Self> {
        let loaded = bclean_config::load(options)?;
        let rules = RuleSet::compile(&loaded.config, &options.expander)?;
        for warning in rules.warnings() {
            log::debug!("rule {}: {}", warning.rule, warning.message);
        }
        Ok(Self {
            loaded,
            rules: Arc::new(rules),
            expander: options.expander.clone(),
        })
    }

    /// The composed configuration.
    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.loaded.config
    }
}

/// Result of a full scan.
#[derive(Debug, Clone)]
pub struct ScanReport {
    /// Snapshot written for the root.
    pub snapshot: SnapshotRef,
    /// Wall time.
    pub elapsed: Duration,
    /// Paths that could not be read.
    pub issues: usize,
    /// Counters.
    pub stats: ProgressSnapshot,
    /// Backend that ran.
    pub backend: ScanBackend,
}

/// Action execution progress, published as JSON in [`Event::ActionProgress`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ActionProgress {
    /// A plan started executing.
    Started {
        /// Number of items.
        total: usize,
        /// Dry run.
        dry_run: bool,
    },
    /// An item is being processed.
    ItemStarted {
        /// Zero-based index.
        index: usize,
        /// Number of items.
        total: usize,
        /// Target path.
        path: PathBuf,
    },
    /// Periodic progress inside a long-running item.
    ItemAdvanced {
        /// Zero-based index.
        index: usize,
        /// Number of items.
        total: usize,
        /// Entries removed so far.
        removed: u64,
        /// Expected entries, if known from the index.
        entries: Option<u64>,
    },
    /// An item finished.
    ItemFinished {
        /// Zero-based index.
        index: usize,
        /// Number of items.
        total: usize,
        /// Result.
        result: Box<ItemResult>,
    },
    /// The plan finished.
    Finished {
        /// Dry run.
        dry_run: bool,
        /// Estimated bytes freed.
        estimated_freed: u64,
        /// Measured bytes freed, if known.
        measured_freed: Option<i64>,
        /// Cancelled before the end.
        cancelled: bool,
    },
}

/// One policy firing and what was done about it.
#[derive(Debug, Clone)]
pub struct PolicyOutcome {
    /// The firing.
    pub firing: Firing,
    /// The plan built for it, if any.
    pub plan: Option<Plan>,
    /// Execution report (dry run for shadow plans), if a plan was executed.
    pub report: Option<ExecutionReport>,
}

/// A reconcile of lost change history re-lists directories modified within this long before
/// the loss was reported, whatever their recorded time (see [`refresh::stale_dirs`]): the
/// events lost were for changes shortly before it, possibly within the second of an earlier
/// listing.
const RECONCILE_SLACK: Duration = Duration::from_mins(5);

/// Shallow refreshes of more directories than this work on a copy of the tree (see
/// [`Engine::refresh_locked`]).
const SHALLOW_IN_PLACE_DIRS: usize = 256;

/// Directory under the data dir for expanded subtrees handed to IPC clients.
const EXPANDED_DIR: &str = "expanded";

#[derive(Debug, Default)]
struct RootState {
    tree: Option<Arc<Tree>>,
    classes: BTreeMap<PathBuf, Classification>,
    generation: u64,
    scanned_at: Option<i64>,
    cursor: Option<Vec<u8>>,
    backend: String,
    progress: Option<Arc<ScanProgress>>,
    /// When the in-memory tree first diverged from the persisted snapshot.
    unsaved_since: Option<Instant>,
    /// When each recently refreshed expensive directory (a summarized one re-measured, or a
    /// huge one re-listed) may be refreshed again.
    cooldowns: BTreeMap<PathBuf, Instant>,
    /// Expensive directories with changes whose refresh was postponed.
    deferred_dirs: BTreeSet<PathBuf>,
    /// Full scans completed since the engine started.
    full_scans: u64,
    /// Incremental refreshes applied since the engine started.
    refreshes: u64,
    /// When the last refresh or reconcile was applied (Unix seconds).
    refreshed_at: Option<i64>,
    /// Reconciles of lost change history completed since the engine started.
    reconciles: u64,
    /// Watcher-requested subtree rescans waiting for the rescan budget.
    pending_rescans: BTreeSet<PathBuf>,
    /// Unix time from which directory modification times are distrusted by the reconcile of
    /// `pending_rescans` (see [`refresh::stale_dirs`]).
    pending_since: Option<i64>,
    /// Earliest start of the next watcher-requested rescan (see
    /// `monitor.rescan_budget_percent`).
    rescan_not_before: Option<Instant>,
    /// Set while the watcher reported lost history that no completed rescan has reconciled
    /// yet. Snapshots then record `owed_cursor`, the cursor from before the loss, so a restart
    /// replays the loss and rescans instead of forgetting it.
    rescan_owed: bool,
    owed_cursor: Option<Vec<u8>>,
    /// Progress of the incremental refresh or reconcile running now, so shutdown can cancel
    /// it (see [`Engine::stop_scans`]).
    refreshing: Option<Arc<ScanProgress>>,
    /// An update was cancelled for shutdown: the tree may lack changes its cursor claims, so
    /// it is not saved (the snapshot on disk and its cursor stay consistent, and the changes
    /// are replayed on the next start).
    interrupted: bool,
}

#[derive(Debug)]
struct RootSlot {
    root: PathBuf,
    op: tokio::sync::Mutex<()>,
    state: RwLock<RootState>,
}

struct Inner {
    dirs: AppDirs,
    data_dir: PathBuf,
    load: LoadOptions,
    settings: RwLock<Arc<Settings>>,
    store: Store,
    journal: Journal,
    roots: Mutex<BTreeMap<PathBuf, Arc<RootSlot>>>,
    events: broadcast::Sender<Event>,
    router: RwLock<Arc<AlertRouter>>,
    bmux: BmuxBuffer,
    policy: tokio::sync::Mutex<PolicyEngine>,
    started_at: i64,
    watchers: Mutex<Vec<String>>,
    exec_lock: tokio::sync::Mutex<()>,
    /// Dashboard volume trends, keyed by mount point.
    volume_trends: Mutex<BTreeMap<String, dashboard::VolumeTrend>>,
    /// The user's processes and whether each is doing something (see [`Engine::in_use`]).
    working: Mutex<Working>,
    /// Project roots found by [`Engine::project_root`], with when they were found.
    project_roots: Mutex<BTreeMap<PathBuf, (Instant, Option<PathBuf>)>>,
    /// Drives indexed besides `monitor.index_roots` (see [`Engine::refresh_volume_roots`]).
    volume_roots: Mutex<Vec<PathBuf>>,
    /// [`EngineOptions::one_filesystem`].
    one_filesystem: bool,
    /// Set by [`Engine::stop_scans`]: full scans are cancelled as they start.
    stopping: AtomicBool,
    /// The latest copy into outer roots; each waits for the one before (see
    /// [`Engine::sync_outer`]).
    sync_tail: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Copies into outer roots queued so far, and (sent) finished so far, in order.
    syncs_queued: AtomicU64,
    syncs_done: Arc<tokio::sync::watch::Sender<u64>>,
}

/// The shared bclean engine. Cheap to clone (all state is behind an `Arc`).
#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("data_dir", &self.inner.data_dir)
            .field("roots", &self.roots())
            .finish_non_exhaustive()
    }
}

fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(std::path::absolute(path)?)
}

fn build_router(config: &Config, bmux: &BmuxBuffer) -> AlertRouter {
    AlertRouter::new(config.alerts.clone()).with_bmux_buffer(bmux.clone())
}

impl Engine {
    /// Loads configuration, compiles rules, and opens the store and journal.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Config`] / [`EngineError::Rules`] / [`EngineError::Policy`] for invalid
    ///   configuration
    /// * [`EngineError::Expand`] if the application directories cannot be determined
    /// * [`EngineError::Store`] / [`EngineError::Journal`] if the databases cannot be opened
    pub async fn open(options: EngineOptions) -> Result<Self> {
        let settings = Settings::load(&options.load)?;
        let dirs = options.load.expander.app_dirs()?;
        let data_dir = options
            .data_dir
            .clone()
            .unwrap_or_else(|| dirs.data.clone());
        std::fs::create_dir_all(&data_dir)?;
        // Expanded-subtree files are only meaningful to the client they were written for.
        let _ = std::fs::remove_dir_all(data_dir.join(EXPANDED_DIR));
        let store = Store::open(&data_dir).await?;
        let journal = Journal::open(data_dir.join("journal.sqlite3")).await?;
        let policy = PolicyEngine::new(settings.config().policies.clone())?;
        let bmux = BmuxBuffer::new(256);
        let router = build_router(settings.config(), &bmux);
        let (events, _) = broadcast::channel(1024);
        Ok(Self {
            inner: Arc::new(Inner {
                dirs,
                data_dir,
                load: options.load,
                settings: RwLock::new(Arc::new(settings)),
                store,
                journal,
                roots: Mutex::new(BTreeMap::new()),
                events,
                router: RwLock::new(Arc::new(router)),
                bmux,
                policy: tokio::sync::Mutex::new(policy),
                started_at: unix_now(),
                watchers: Mutex::new(Vec::new()),
                volume_trends: Mutex::new(BTreeMap::new()),
                working: Mutex::new(Working::default()),
                project_roots: Mutex::new(BTreeMap::new()),
                volume_roots: Mutex::new(Vec::new()),
                one_filesystem: options.one_filesystem,
                stopping: AtomicBool::new(false),
                sync_tail: Mutex::new(None),
                syncs_queued: AtomicU64::new(0),
                syncs_done: Arc::new(tokio::sync::watch::Sender::new(0)),
                exec_lock: tokio::sync::Mutex::new(()),
            }),
        })
    }

    /// Current settings.
    #[must_use]
    pub fn settings(&self) -> Arc<Settings> {
        Arc::clone(&self.inner.settings.read())
    }

    /// Application directories.
    #[must_use]
    pub fn dirs(&self) -> &AppDirs {
        &self.inner.dirs
    }

    /// Data directory in use.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    /// Journal database path.
    #[must_use]
    pub fn journal_path(&self) -> PathBuf {
        self.inner.data_dir.join("journal.sqlite3")
    }

    /// Snapshot file path for `root`.
    #[must_use]
    pub fn snapshot_path(&self, root: &Path) -> PathBuf {
        self.inner.store.snapshot_path(root)
    }

    /// Subscribes to engine events.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
    }

    fn emit(&self, event: Event) {
        let _ = self.inner.events.send(event);
    }

    /// Reloads configuration from disk, rebuilding rules, policies, and alert sinks, and
    /// re-classifying every loaded root.
    ///
    /// # Errors
    ///
    /// * Same as [`Settings::load`] and [`PolicyEngine::new`]; on error the old settings stay
    pub async fn reload(&self) -> Result<()> {
        let load = self.inner.load.clone();
        let settings = tokio::task::spawn_blocking(move || Settings::load(&load)).await??;
        let policy = PolicyEngine::new(settings.config().policies.clone())?;
        *self.inner.router.write() = Arc::new(build_router(settings.config(), &self.inner.bmux));
        let rules = Arc::clone(&settings.rules);
        *self.inner.settings.write() = Arc::new(settings);
        *self.inner.policy.lock().await = policy;
        for slot in self.slots() {
            let _op = slot.op.lock().await;
            let Some(tree) = slot.state.read().tree.clone() else {
                continue;
            };
            let rules = Arc::clone(&rules);
            let classes =
                tokio::task::spawn_blocking(move || refresh::classify_all(&rules, &tree)).await?;
            slot.state.write().classes = classes;
        }
        log::info!("configuration reloaded");
        Ok(())
    }

    // ----- roots -----

    /// Roots with in-memory state.
    #[must_use]
    pub fn roots(&self) -> Vec<PathBuf> {
        self.inner.roots.lock().keys().cloned().collect()
    }

    fn slots(&self) -> Vec<Arc<RootSlot>> {
        self.inner.roots.lock().values().cloned().collect()
    }

    fn slot(&self, root: &Path) -> Arc<RootSlot> {
        Arc::clone(
            self.inner
                .roots
                .lock()
                .entry(root.to_path_buf())
                .or_insert_with(|| {
                    Arc::new(RootSlot {
                        root: root.to_path_buf(),
                        op: tokio::sync::Mutex::new(()),
                        state: RwLock::new(RootState::default()),
                    })
                }),
        )
    }

    /// The deepest known root containing `path`.
    #[must_use]
    pub fn root_for(&self, path: &Path) -> Option<PathBuf> {
        self.inner
            .roots
            .lock()
            .keys()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .cloned()
    }

    /// The loaded root whose tree covers `path`: the deepest root containing it, unless `path`
    /// is on another filesystem mounted inside that root, which the root's scan did not enter.
    fn covering_root(&self, path: &Path) -> Option<PathBuf> {
        let root = self.root_for(path)?;
        if root == path {
            return Some(root);
        }
        let Some(tree) = self.tree(&root) else {
            return Some(root);
        };
        let other_fs = tree
            .find_nearest(path)
            .is_some_and(|(id, _)| tree.flags(id).contains(NodeFlags::OTHER_FS));
        (!other_fs).then_some(root)
    }

    /// `monitor.index_roots`, expanded and made absolute (missing directories are skipped),
    /// plus the drives found by the last [`Engine::refresh_volume_roots`].
    #[must_use]
    pub fn index_roots(&self) -> Vec<PathBuf> {
        let mut roots = self.settings().index_roots();
        roots.extend(self.inner.volume_roots.lock().iter().cloned());
        roots.sort();
        roots.dedup();
        roots
    }

    /// Re-detects the drives to index (`monitor.index_volumes`, `monitor.exclude_volumes`) and
    /// returns the drive roots that appeared and disappeared since the last call.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Volume`] if the mount table cannot be read
    /// * [`EngineError::Invalid`] if an exclude pattern is invalid
    pub async fn refresh_volume_roots(&self) -> Result<RootChanges> {
        let settings = self.settings();
        let one_filesystem = self.inner.one_filesystem;
        let found =
            tokio::task::spawn_blocking(move || volume_roots(&settings, one_filesystem)).await??;
        let current = std::mem::replace(&mut *self.inner.volume_roots.lock(), found.clone());
        Ok(RootChanges {
            added: found
                .iter()
                .filter(|r| !current.contains(r))
                .cloned()
                .collect(),
            removed: current.into_iter().filter(|r| !found.contains(r)).collect(),
        })
    }

    /// Saves `root`'s unsaved changes and drops it from memory (for example when its drive is
    /// unmounted). Its snapshot stays on disk for when it comes back.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Store`] if the snapshot cannot be written
    pub async fn unload_root(&self, root: &Path) -> Result<()> {
        let Some(slot) = self.inner.roots.lock().get(root).cloned() else {
            return Ok(());
        };
        let _op = slot.op.lock().await;
        if slot.state.read().unsaved_since.is_some() {
            self.persist(&slot).await?;
        }
        self.inner.roots.lock().remove(root);
        Ok(())
    }

    /// The loaded tree for `root`.
    #[must_use]
    pub fn tree(&self, root: &Path) -> Option<Arc<Tree>> {
        let slot = self.inner.roots.lock().get(root).cloned()?;
        let state = slot.state.read();
        state.tree.clone()
    }

    /// Snapshot reference for a loaded root.
    #[must_use]
    pub fn snapshot_ref(&self, root: &Path) -> Option<SnapshotRef> {
        let slot = self.inner.roots.lock().get(root).cloned()?;
        let generation = slot.state.read().generation;
        (generation > 0).then(|| SnapshotRef {
            root: root.to_path_buf(),
            path: self.snapshot_path(root),
            generation,
        })
    }

    /// Snapshot reference for a loaded root whose file is current: pending incremental changes
    /// are saved first. Use it whenever the reference is handed to a reader of the file (IPC
    /// clients); in-process users should read [`Engine::tree`] instead.
    ///
    /// # Errors
    ///
    /// * [`EngineError::NotFound`] if `root` has no snapshot
    /// * [`EngineError::Store`] if the snapshot cannot be written
    pub async fn saved_snapshot_ref(&self, root: &Path) -> Result<SnapshotRef> {
        let slot = self.inner.roots.lock().get(root).cloned();
        if let Some(slot) = slot
            && slot.state.read().unsaved_since.is_some()
        {
            let _op = slot.op.lock().await;
            if slot.state.read().unsaved_since.is_some() {
                self.persist(&slot).await?;
            }
        }
        self.require_ref(root)
    }

    fn require_ref(&self, root: &Path) -> Result<SnapshotRef> {
        self.snapshot_ref(root)
            .ok_or_else(|| EngineError::NotFound(format!("no snapshot for {}", root.display())))
    }

    fn scan_options(settings: &Settings, root: &Path) -> (ScanOptions, RulesOracle) {
        let config = settings.config();
        (
            ScanOptions::from_config(root, &config.scan),
            RulesOracle::new(Arc::clone(&settings.rules), config.scan.summarize_ephemeral),
        )
    }

    fn spawn_progress(
        &self,
        root: PathBuf,
        progress: Arc<ScanProgress>,
    ) -> tokio::task::JoinHandle<()> {
        let events = self.inner.events.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let _ = events.send(Event::ScanProgress {
                    root: root.clone(),
                    progress: progress_info(progress.snapshot()),
                });
            }
        })
    }

    /// Scans `root` from scratch, classifies it, persists the snapshot, and publishes
    /// `TREE_UPDATED`.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Scan`] if the scan fails
    /// * [`EngineError::Store`] if the snapshot cannot be written
    pub async fn scan(&self, root: &Path) -> Result<ScanReport> {
        self.scan_with_cursor(root, None).await
    }

    /// Like [`Engine::scan`], recording `cursor` (taken before the scan started) in the
    /// snapshot metadata.
    ///
    /// # Errors
    ///
    /// * Same as [`Engine::scan`]
    pub async fn scan_with_cursor(
        &self,
        root: &Path,
        cursor: Option<Vec<u8>>,
    ) -> Result<ScanReport> {
        let root = absolute(root)?;
        let slot = self.slot(&root);
        let _op = slot.op.lock().await;
        self.full_scan_locked(&slot, cursor, false).await
    }

    /// Scans `slot`'s root from scratch. With `background`, the scan runs at background
    /// priority (see [`bclean_scan::priority`]): nobody is waiting for it.
    async fn full_scan_locked(
        &self,
        slot: &Arc<RootSlot>,
        cursor: Option<Vec<u8>>,
        background: bool,
    ) -> Result<ScanReport> {
        let settings = self.settings();
        let progress = Arc::new(ScanProgress::new());
        slot.state.write().progress = Some(Arc::clone(&progress));
        if self.inner.stopping.load(Ordering::SeqCst) {
            progress.cancel();
        }
        let ticker = self.spawn_progress(slot.root.clone(), Arc::clone(&progress));
        let (options, oracle) = Self::scan_options(&settings, &slot.root);
        let options = options.with_background(background);
        let rules = Arc::clone(&settings.rules);
        let p = Arc::clone(&progress);
        let result = tokio::task::spawn_blocking(move || {
            let _priority = bclean_scan::Background::enter_if(background);
            let outcome = bclean_scan::scan(&options, &oracle, &p)?;
            let classes = refresh::classify_all(&rules, &outcome.tree);
            Ok::<_, ScanError>((outcome, classes))
        })
        .await;
        ticker.abort();
        slot.state.write().progress = None;
        let (outcome, classes) = result??;
        self.emit(Event::ScanProgress {
            root: slot.root.clone(),
            progress: progress_info(outcome.stats),
        });
        let now = unix_now();
        let cursor = cursor.or_else(|| slot.state.read().cursor.clone());
        {
            let mut state = slot.state.write();
            state.tree = Some(Arc::new(outcome.tree));
            state.classes = classes;
            state.generation += 1;
            state.scanned_at = Some(now);
            state.cursor = cursor;
            state.deferred_dirs.clear();
            if state.pending_rescans.is_empty() {
                state.rescan_owed = false;
                state.owed_cursor = None;
            }
            state.full_scans += 1;
            state.backend = format!("{:?}", outcome.backend).to_uppercase();
        }
        self.persist(slot).await?;
        let snapshot = self.require_ref(&slot.root)?;
        self.emit(Event::TreeUpdated(snapshot.clone()));
        self.sync_outer(slot, vec![slot.root.clone()]).await;
        log::info!(
            "scanned {} in {:.2?} ({} files, {} dirs, {} issues)",
            slot.root.display(),
            outcome.elapsed,
            outcome.stats.files,
            outcome.stats.dirs,
            outcome.issues.len()
        );
        Ok(ScanReport {
            snapshot,
            elapsed: outcome.elapsed,
            issues: outcome.issues.len(),
            stats: outcome.stats,
            backend: outcome.backend,
        })
    }

    async fn persist(&self, slot: &Arc<RootSlot>) -> Result<()> {
        let (tree, meta) = {
            let state = slot.state.read();
            let Some(tree) = state.tree.clone() else {
                return Ok(());
            };
            (
                tree,
                SnapshotMeta {
                    scanned_at: state.scanned_at.unwrap_or_default(),
                    backend: state.backend.clone(),
                    cursor: if state.rescan_owed {
                        state.owed_cursor.clone()
                    } else {
                        state.cursor.clone()
                    },
                },
            )
        };
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || inner.store.save_snapshot(&tree, &meta)).await??;
        slot.state.write().unsaved_since = None;
        Ok(())
    }

    /// Cancels running full scans, incremental refreshes, and reconciles, and every one
    /// started from now on, for shutdown. Cancelled scans keep the previous tree, and roots
    /// that still owe a rescan keep recording the cursor from before the loss (see
    /// [`Engine::apply_batch`]); roots whose refresh was cancelled are not saved.
    ///
    /// A replacement daemon (started by a client of a newer build) waits for this one to
    /// exit, and saving each root waits for the operation running in it: a reconcile of lost
    /// history checking every directory of `~` held the daemon for minutes.
    pub fn stop_scans(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        for slot in self.slots() {
            let (progress, refreshing) = {
                let state = slot.state.read();
                (state.progress.clone(), state.refreshing.clone())
            };
            for progress in progress.into_iter().chain(refreshing) {
                progress.cancel();
            }
        }
    }

    /// Registers the progress of an incremental refresh or reconcile in `slot`, cancelled
    /// already when the engine is stopping.
    fn start_refreshing(&self, slot: &RootSlot) -> Arc<ScanProgress> {
        let progress = Arc::new(ScanProgress::new());
        if self.inner.stopping.load(Ordering::SeqCst) {
            progress.cancel();
        }
        slot.state.write().refreshing = Some(Arc::clone(&progress));
        progress
    }

    /// Ends what [`Self::start_refreshing`] began, noting a cancellation.
    fn finish_refreshing(slot: &RootSlot, progress: &ScanProgress) {
        let mut state = slot.state.write();
        state.refreshing = None;
        if progress.is_cancelled() {
            state.interrupted = true;
        }
    }

    /// Persists every root with unsaved changes (for example at shutdown).
    ///
    /// # Errors
    ///
    /// * [`EngineError::Store`] if a snapshot cannot be written
    pub async fn persist_all(&self) -> Result<()> {
        self.persist_unsaved(Duration::ZERO).await
    }

    /// Persists every root whose changes have been unsaved for at least `max_age`.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Store`] if a snapshot cannot be written
    pub async fn persist_unsaved(&self, max_age: Duration) -> Result<()> {
        for slot in self.slots() {
            let due = |slot: &RootSlot| {
                slot.state
                    .read()
                    .unsaved_since
                    .is_some_and(|since| since.elapsed() >= max_age)
            };
            if !due(&slot) {
                continue;
            }
            let _op = slot.op.lock().await;
            if slot.state.read().interrupted {
                log::info!(
                    "not saving {}: an update was interrupted; its changes are replayed on the next start",
                    slot.root.display()
                );
                continue;
            }
            if due(&slot) {
                self.persist(&slot).await?;
            }
        }
        Ok(())
    }

    /// Runs postponed work that has become due: rescans waiting for the rescan budget, and
    /// expensive directories whose cooldown (see [`Engine::cooldown`]) has elapsed.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Scan`] on scan failures
    pub async fn refresh_deferred(&self) -> Result<()> {
        for slot in self.slots() {
            self.run_due_rescans(&slot).await?;
            let due: Vec<PathBuf> = {
                let state = slot.state.read();
                state
                    .deferred_dirs
                    .iter()
                    .filter(|p| state.cooldowns.get(*p).is_none_or(|t| Instant::now() >= *t))
                    .cloned()
                    .collect()
            };
            if due.is_empty() {
                continue;
            }
            let _op = slot.op.lock().await;
            if slot.state.read().tree.is_none() {
                continue;
            }
            self.refresh_locked(&slot, due, RefreshMode::Shallow, true)
                .await?;
        }
        Ok(())
    }

    /// Loads the persisted snapshot of `root` (instant), publishes `TREE_UPDATED`, then
    /// classifies it. Returns the snapshot metadata, or `None` if there is no usable snapshot.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Store`] on I/O errors other than a missing or invalid snapshot
    pub async fn load_snapshot(&self, root: &Path) -> Result<Option<SnapshotMeta>> {
        let root = absolute(root)?;
        let slot = self.slot(&root);
        let _op = slot.op.lock().await;
        self.load_snapshot_locked(&slot).await
    }

    async fn load_snapshot_locked(&self, slot: &Arc<RootSlot>) -> Result<Option<SnapshotMeta>> {
        let inner = Arc::clone(&self.inner);
        let root = slot.root.clone();
        let loaded = tokio::task::spawn_blocking(move || inner.store.load_snapshot(&root)).await?;
        let snapshot = match loaded {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return Ok(None),
            Err(StoreError::Snapshot(e)) if e.is_invalid() => {
                log::warn!(
                    "ignoring unusable snapshot for {}: {e}",
                    slot.root.display()
                );
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        let tree = Arc::new(snapshot.tree);
        // Saved with every change applied since its scan: the index is as current as the
        // snapshot file.
        let saved_at = std::fs::metadata(self.snapshot_path(&slot.root))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_secs()).ok());
        {
            let mut state = slot.state.write();
            state.tree = Some(Arc::clone(&tree));
            state.generation += 1;
            state.scanned_at = Some(snapshot.meta.scanned_at);
            state.refreshed_at = saved_at;
            state.cursor.clone_from(&snapshot.meta.cursor);
            state.backend.clone_from(&snapshot.meta.backend);
        }
        self.emit(Event::TreeUpdated(self.require_ref(&slot.root)?));
        let rules = Arc::clone(&self.settings().rules);
        let classes =
            tokio::task::spawn_blocking(move || refresh::classify_all(&rules, &tree)).await?;
        slot.state.write().classes = classes;
        Ok(Some(snapshot.meta))
    }

    /// Makes sure `path` is covered by a loaded tree and returns its root's snapshot.
    ///
    /// * Inside a loaded root: reuses it (with `force`, rescans `path` and grafts it).
    /// * Otherwise (including a drive mounted inside a loaded root) `path` becomes a root: its
    ///   persisted snapshot is loaded unless `force`, else it is scanned. A snapshot of a root
    ///   no change source watches can be arbitrarily old, so it is shown at once and rescanned
    ///   in the background (`TREE_UPDATED` announces the result).
    ///
    /// # Errors
    ///
    /// * Same as [`Engine::scan`] and [`Engine::load_snapshot`]
    pub async fn ensure_scanned(&self, path: &Path, force: bool) -> Result<SnapshotRef> {
        let path = absolute(path)?;
        let root = self.covering_root(&path).unwrap_or_else(|| path.clone());
        let slot = self.slot(&root);
        let has_tree = slot.state.read().tree.is_some();
        if has_tree && force && root != path {
            return Ok(self.rescan(&path, false).await?.0);
        }
        let _op = slot.op.lock().await;
        let has_tree = slot.state.read().tree.is_some();
        if has_tree && !force {
            return self.require_ref(&root);
        }
        if !force && self.load_snapshot_locked(&slot).await?.is_some() {
            if !self.is_watched(&root) {
                let engine = self.clone();
                let root = root.clone();
                tokio::spawn(async move {
                    if let Err(e) = engine.scan(&root).await {
                        log::warn!("refreshing {} failed: {e}", root.display());
                    }
                });
            }
            return self.require_ref(&root);
        }
        Ok(self.full_scan_locked(&slot, None, false).await?.snapshot)
    }

    /// Whether a change source keeps `root` current (an index root of a running daemon).
    fn is_watched(&self, root: &Path) -> bool {
        !self.inner.watchers.lock().is_empty() && self.index_roots().iter().any(|r| r == root)
    }

    /// Classified entries at or under `path` (from the loaded tree), highest score first.
    #[must_use]
    pub fn classifications_under(&self, path: &Path) -> Vec<ClassifiedPath> {
        let mut out: Vec<ClassifiedPath> = Vec::new();
        for slot in self.slots() {
            if !slot.root.starts_with(path) && !path.starts_with(&slot.root) {
                continue;
            }
            let state = slot.state.read();
            out.extend(
                state
                    .classes
                    .iter()
                    .filter(|(p, _)| p.starts_with(path))
                    .map(|(p, c)| ClassifiedPath {
                        path: p.clone(),
                        classification: c.clone(),
                    }),
            );
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out.dedup_by(|a, b| a.path == b.path);
        sort_items(&mut out, SortOrder::Score);
        out
    }

    /// Ensures `path` is scanned and returns the classified entries under it.
    ///
    /// # Errors
    ///
    /// * Same as [`Engine::ensure_scanned`]
    pub async fn classifications(&self, path: &Path, force: bool) -> Result<Vec<ClassifiedPath>> {
        let path = absolute(path)?;
        self.ensure_scanned(&path, force).await?;
        Ok(self.classifications_under(&path))
    }

    /// Classifies and explains one path (independently of any tree).
    ///
    /// # Errors
    ///
    /// * [`EngineError::Io`] if the path cannot be read
    pub async fn explain(&self, path: &Path) -> Result<Explanation> {
        let path = absolute(path)?;
        let rules = Arc::clone(&self.settings().rules);
        Ok(tokio::task::spawn_blocking(move || {
            let staleness = bclean_staleness::StalenessEngine::with_defaults(unix_now());
            bclean_rules::Classifier::new(&rules, &staleness).explain(&path)
        })
        .await??)
    }

    // ----- incremental updates -----

    /// Rescans one directory and grafts it (with `expand`, a summarized directory is
    /// materialized) into the deepest loaded root containing it, and returns that root's
    /// snapshot and the rescanned subtree. Outer roots containing it (`/` around `~`) copy
    /// the result in the background (see [`Self::sync_outer`]), each publishing
    /// `TREE_UPDATED`, so a client browsing them stays in sync without the caller waiting.
    ///
    /// # Errors
    ///
    /// * [`EngineError::NotFound`] if `path` is not inside a loaded root
    /// * [`EngineError::Scan`] / [`EngineError::Store`] on scan or persistence failures
    pub async fn rescan(
        &self,
        path: &Path,
        expand: bool,
    ) -> Result<(SnapshotRef, Option<Arc<Tree>>)> {
        let path = absolute(path)?;
        let Some(deepest) = self.root_for(&path) else {
            return Err(EngineError::NotFound(format!(
                "{} is not indexed",
                path.display()
            )));
        };
        let slot = self.slot(&deepest);
        let _op = slot.op.lock().await;
        self.refresh_locked(&slot, vec![path], RefreshMode::Deep { expand }, false)
            .await
    }

    /// Reconciles directories whose own entries changed (grouped by root): each is re-listed,
    /// new entries are scanned, removed ones dropped, and affected entries re-classified, then
    /// `TREE_UPDATED` is published. Unchanged subtrees are never read. Paths outside every
    /// loaded root, and bclean's own data, cache, and runtime directories, are ignored.
    ///
    /// The snapshot is saved later (see [`Engine::persist_unsaved`]).
    ///
    /// # Errors
    ///
    /// * [`EngineError::Scan`] on scan failures
    pub async fn apply_dirty(&self, dirs: Vec<PathBuf>) -> Result<()> {
        self.apply_dirs(dirs, RefreshMode::Shallow, false).await
    }

    /// Refreshes `dirs` in every root holding them (see [`Self::group_by_root`]), at
    /// background priority when `background` is set.
    async fn apply_dirs(
        &self,
        dirs: Vec<PathBuf>,
        mode: RefreshMode,
        background: bool,
    ) -> Result<()> {
        let outer = matches!(mode, RefreshMode::Shallow);
        for (root, mut dirs) in self.group_by_root(dirs, outer) {
            dirs.sort();
            dirs.dedup();
            let slot = self.slot(&root);
            if self.has_inner_roots(&root) {
                self.await_syncs().await;
            }
            let _op = slot.op.lock().await;
            if slot.state.read().tree.is_none() {
                continue;
            }
            self.refresh_locked(&slot, dirs, mode, background).await?;
        }
        Ok(())
    }

    /// Groups `dirs` by the loaded roots holding them, deepest root first, dropping paths
    /// outside every root and bclean's own paths.
    ///
    /// A path inside nested roots (`~` inside `/`) belongs to the deepest one, and with
    /// `outer` also to every outer one whose tree covers it (see [`Self::tree_covers`]).
    /// Routing only to the deepest root left a client browsing `/` with a tree that never
    /// learned of changes under `~`, down to offering to delete directories that were long
    /// gone. Shallow reconciles are one listing per directory, so every root does its own;
    /// subtree rescans run in the deepest root only, and outer roots copy the result (see
    /// [`Self::sync_outer`]).
    fn group_by_root(&self, dirs: Vec<PathBuf>, outer: bool) -> Vec<(PathBuf, Vec<PathBuf>)> {
        let mut roots: Vec<(PathBuf, Option<Arc<Tree>>)> = self
            .slots()
            .into_iter()
            .map(|slot| {
                let tree = slot.state.read().tree.clone();
                (slot.root.clone(), tree)
            })
            .collect();
        roots.sort_by_key(|(root, _)| std::cmp::Reverse(root.components().count()));
        let mut by_root: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        for dir in dirs {
            if self.is_own_path(&dir) {
                continue;
            }
            let mut holding = roots.iter().filter(|(root, _)| dir.starts_with(root));
            let Some((deepest, _)) = holding.next() else {
                continue;
            };
            by_root
                .entry(deepest.clone())
                .or_default()
                .push(dir.clone());
            if !outer {
                continue;
            }
            for (root, tree) in holding {
                if tree.as_deref().is_some_and(|t| Self::tree_covers(t, &dir)) {
                    by_root.entry(root.clone()).or_default().push(dir.clone());
                }
            }
        }
        let mut grouped: Vec<(PathBuf, Vec<PathBuf>)> = by_root.into_iter().collect();
        grouped.sort_by_key(|(root, _)| std::cmp::Reverse(root.components().count()));
        grouped
    }

    /// Whether `tree`'s scan entered `path`: no node on the way to it is on another
    /// filesystem or excluded. Such nodes are leaves, so refreshing `path` there would
    /// either do nothing or scan where the root's own scan never went.
    fn tree_covers(tree: &Tree, path: &Path) -> bool {
        let Some((node, _rest)) = tree.find_nearest(path) else {
            return false;
        };
        !std::iter::once(node).chain(tree.ancestors(node)).any(|n| {
            tree.flags(n)
                .intersects(NodeFlags::EXCLUDED.union(NodeFlags::OTHER_FS))
        })
    }

    /// Queues reconciles of subtrees whose change history is incomplete, and runs them as the
    /// rescan budget allows: after a pass that took `T`, the next one in that root waits
    /// `T × (100 / monitor.rescan_budget_percent − 1)`. Requests arriving meanwhile are
    /// merged and run together once due (from here or [`Engine::refresh_deferred`]).
    ///
    /// Event history is lost under heavy filesystem load (dropped events, coalesced
    /// `MustScanSubDirs`), often for a whole root. Each loss used to cost a complete rescan of
    /// that root on every core (30 seconds for a home directory of 4.5M files, every ten
    /// minutes during builds); see [`Self::run_due_rescans`] for what replaced it.
    ///
    /// A lost path above a nested root (`/Users` around `~`) is handed to that root as well:
    /// every root reconciles only what no root inside it covers.
    async fn request_rescans(&self, mut dirs: Vec<PathBuf>) -> Result<()> {
        let roots = self.roots();
        let covered: Vec<PathBuf> = roots
            .iter()
            .filter(|root| {
                dirs.iter()
                    .any(|d| root.starts_with(d) && root.as_path() != d.as_path())
            })
            .cloned()
            .collect();
        dirs.extend(covered);
        let since =
            unix_now().saturating_sub(i64::try_from(RECONCILE_SLACK.as_secs()).unwrap_or(i64::MAX));
        for (root, dirs) in self.group_by_root(dirs, false) {
            let slot = self.slot(&root);
            {
                let mut state = slot.state.write();
                let wait = state
                    .rescan_not_before
                    .and_then(|t| t.checked_duration_since(Instant::now()));
                if let Some(wait) = wait
                    && state.pending_rescans.is_empty()
                {
                    log::info!(
                        "deferring reconcile of {} subtree(s) in {} by {:.0?} (rescan budget)",
                        dirs.len(),
                        root.display(),
                        wait
                    );
                }
                state.pending_rescans.extend(dirs);
                state.pending_since = Some(state.pending_since.map_or(since, |s| s.min(since)));
            }
            self.run_due_rescans(&slot).await?;
        }
        Ok(())
    }

    /// Runs `slot`'s pending lost-history work if the rescan budget allows, at background
    /// priority:
    ///
    /// * normally a reconcile: one `lstat` per directory finds those whose entries changed
    ///   (see [`refresh::stale_dirs`]), and only those are re-listed, in this root and the
    ///   roots around it, like directories named by change events
    /// * a complete rescan of the root when its last one is older than
    ///   `monitor.full_rescan_interval`, for what a reconcile cannot see (files rewritten in
    ///   place), or when the root itself is gone
    async fn run_due_rescans(&self, slot: &Arc<RootSlot>) -> Result<()> {
        let due = |state: &RootState| {
            !state.pending_rescans.is_empty()
                && state.rescan_not_before.is_none_or(|t| Instant::now() >= t)
        };
        if !due(&slot.state.read()) {
            return Ok(());
        }
        let op = slot.op.lock().await;
        let (dirs, since, tree, scanned_at) = {
            let mut state = slot.state.write();
            let Some(tree) = state.tree.clone() else {
                return Ok(());
            };
            if !due(&state) {
                return Ok(());
            }
            (
                std::mem::take(&mut state.pending_rescans),
                state.pending_since.take(),
                tree,
                state.scanned_at,
            )
        };
        // Nested requests are covered by their ancestors.
        let mut outer: Vec<PathBuf> = Vec::with_capacity(dirs.len());
        for dir in dirs {
            if !outer.last().is_some_and(|o| dir.starts_with(o)) {
                outer.push(dir);
            }
        }
        let settings = self.settings();
        let monitor = &settings.config().monitor;
        let now = unix_now();
        let complete_after =
            i64::try_from(monitor.full_rescan_interval.duration().as_secs()).unwrap_or(i64::MAX);
        let complete = scanned_at.is_none_or(|at| now.saturating_sub(at) >= complete_after);
        let started = Instant::now();
        let result = if complete {
            log::info!(
                "change history incomplete in {} and its last complete scan is over {:?} old; \
                 rescanning it",
                slot.root.display(),
                monitor.full_rescan_interval.duration()
            );
            let result = self.full_scan_locked(slot, None, true).await.map(drop);
            drop(op);
            result
        } else {
            let since = since.unwrap_or_else(|| {
                now.saturating_sub(i64::try_from(RECONCILE_SLACK.as_secs()).unwrap_or(0))
            });
            self.reconcile(slot, op, tree, outer, since).await
        };
        let percent = u32::from(monitor.rescan_budget_percent.clamp(1, 100));
        let cooldown = started.elapsed() * (100 - percent) / percent;
        let mut state = slot.state.write();
        state.rescan_not_before = Some(Instant::now() + cooldown);
        if result.is_ok() && state.rescan_owed && state.pending_rescans.is_empty() {
            // Reconciled: the next save may record the current cursor.
            state.rescan_owed = false;
            state.owed_cursor = None;
            state.unsaved_since.get_or_insert_with(Instant::now);
        }
        drop(state);
        result
    }

    /// Reconciles `starts` in `slot` (see [`Self::run_due_rescans`]), releasing `op` once the
    /// directories to re-list are known so they can be refreshed in every root covering them.
    async fn reconcile(
        &self,
        slot: &Arc<RootSlot>,
        op: tokio::sync::MutexGuard<'_, ()>,
        tree: Arc<Tree>,
        starts: Vec<PathBuf>,
        since: i64,
    ) -> Result<()> {
        log::info!(
            "change history incomplete; reconciling {} subtree(s) in {}: {:?}",
            starts.len(),
            slot.root.display(),
            starts.iter().take(5).collect::<Vec<_>>()
        );
        // Nested roots reconcile themselves (see `request_rescans`).
        let inner: Vec<PathBuf> = self
            .roots()
            .into_iter()
            .filter(|r| r != &slot.root && r.starts_with(&slot.root))
            .collect();
        let threads = Self::scan_options(&self.settings(), &slot.root)
            .0
            .effective_threads();
        let started = Instant::now();
        let progress = self.start_refreshing(slot);
        let task_progress = Arc::clone(&progress);
        let found = tokio::task::spawn_blocking(move || {
            let _priority = bclean_scan::Background::enter();
            refresh::stale_dirs(&tree, &starts, since, &inner, threads, true, &task_progress)
        })
        .await;
        Self::finish_refreshing(slot, &progress);
        let Some(stale) = found?? else {
            log::info!("{} changed at its root; rescanning it", slot.root.display());
            let result = self.full_scan_locked(slot, None, true).await.map(drop);
            drop(op);
            return result;
        };
        let checked_in = started.elapsed();
        drop(op);
        let changed = stale.dirs.len();
        self.apply_dirs(stale.dirs, RefreshMode::Shallow, true)
            .await?;
        {
            let mut root_state = slot.state.write();
            root_state.reconciles += 1;
            root_state.refreshed_at = Some(unix_now());
        }
        log::info!(
            "reconciled {}: {} directories checked in {:.2?}, {} re-listed, in {:.2?} overall",
            slot.root.display(),
            stale.checked,
            checked_in,
            changed,
            started.elapsed()
        );
        Ok(())
    }

    /// `true` for paths inside bclean's own data, cache, or runtime directories, whose
    /// churn (snapshot writes, databases, the socket) must never feed back into the index.
    fn is_own_path(&self, path: &Path) -> bool {
        let dirs = &self.inner.dirs;
        [&self.inner.data_dir, &dirs.data, &dirs.cache, &dirs.runtime]
            .into_iter()
            .any(|own| path.starts_with(own))
    }

    /// Applies a change-source batch: updates the watch cursor, then reconciles the batch's
    /// directories (shallowly, or as complete subtree rescans when
    /// [`ChangeBatch::must_full_rescan`] is set).
    ///
    /// Until those rescans complete, snapshots record the cursor from before the batch, so
    /// lost history survives a restart even while its rescans wait for the rescan budget.
    ///
    /// # Errors
    ///
    /// * Same as [`Engine::apply_dirty`]
    pub async fn apply_batch(&self, batch: ChangeBatch) -> Result<()> {
        if batch.must_full_rescan {
            for (root, _) in self.group_by_root(batch.dirty.clone(), false) {
                let slot = self.slot(&root);
                let mut state = slot.state.write();
                if !state.rescan_owed {
                    state.rescan_owed = true;
                    let cursor = state.cursor.clone();
                    state.owed_cursor = cursor;
                }
            }
        }
        if let Some(cursor) = &batch.cursor {
            let bytes = cursor.to_bytes();
            for slot in self.slots() {
                slot.state.write().cursor = Some(bytes.clone());
            }
        }
        if batch.must_full_rescan {
            return self.request_rescans(batch.dirty).await;
        }
        log::debug!("applying change batch: {} dirs", batch.dirty.len());
        self.apply_dirs(batch.dirty, RefreshMode::Shallow, true)
            .await
    }

    /// Scans `slot`'s root from scratch where a refresh cannot proceed.
    async fn rescan_root_instead(
        &self,
        slot: &Arc<RootSlot>,
        background: bool,
    ) -> Result<(SnapshotRef, Option<Arc<Tree>>)> {
        let report = self.full_scan_locked(slot, None, background).await?;
        Ok((report.snapshot, None))
    }

    /// Refreshes `dirs` in `slot`'s tree (see [`refresh::refresh_dirs`]), re-classifies what
    /// changed, and publishes `TREE_UPDATED`. With `background`, the work runs at background
    /// priority (see [`bclean_scan::priority`]).
    async fn refresh_locked(
        &self,
        slot: &Arc<RootSlot>,
        dirs: Vec<PathBuf>,
        mode: RefreshMode,
        background: bool,
    ) -> Result<(SnapshotRef, Option<Arc<Tree>>)> {
        let settings = self.settings();
        let deep = matches!(mode, RefreshMode::Deep { .. });
        // Subtree rescans take seconds, so they work on a copy and readers (the dashboard)
        // keep the current tree meanwhile. Shallow reconciles take milliseconds, and copying a
        // large tree for each would cost more than they do: they take the tree itself, unless
        // there are enough directories to re-list (a reconcile after lost history) that the
        // listings would keep readers waiting longer than the copy takes.
        let copy = deep || dirs.len() > SHALLOW_IN_PLACE_DIRS;
        let tree = {
            let mut state = slot.state.write();
            if copy {
                state.tree.clone()
            } else {
                state.tree.take()
            }
        };
        let Some(tree) = tree else {
            return self.rescan_root_instead(slot, background).await;
        };
        let (mut classes, cooldowns) = {
            let state = slot.state.read();
            (state.classes.clone(), state.cooldowns.clone())
        };
        let (options, oracle) = Self::scan_options(&settings, &slot.root);
        let options = options.with_background(background);
        let rules = Arc::clone(&settings.rules);
        let started = Instant::now();
        let dirs_count = dirs.len();
        let progress = self.start_refreshing(slot);
        let task_progress = Arc::clone(&progress);
        let joined = tokio::task::spawn_blocking(move || {
            let _priority = bclean_scan::Background::enter_if(background);
            let mut tree = Arc::unwrap_or_clone(tree);
            let progress = &*task_progress;
            let ctx = refresh::ScanCtx {
                options: &options,
                oracle: &oracle,
                progress,
            };
            let now = Instant::now();
            let mut allow = |path: &Path| cooldowns.get(path).is_none_or(|t| now >= *t);
            let result = refresh::refresh_dirs(&mut tree, &dirs, mode, &ctx, &mut allow);
            (tree, result, progress.snapshot().dirs)
        })
        .await;
        Self::finish_refreshing(slot, &progress);
        let (tree, result, dirs_read) = match joined {
            Ok(v) => v,
            Err(e) => {
                // The tree may have been lost with the panicked task: rebuild it from scratch.
                log::error!("refresh of {} failed: {e}", slot.root.display());
                return self.rescan_root_instead(slot, background).await;
            }
        };
        let tree = Arc::new(tree);
        slot.state.write().tree = Some(Arc::clone(&tree));
        if let Ok(Refresh::Partial { affected, .. }) = &result {
            classes =
                Self::reclassify_shared(slot, rules, tree, classes, affected, background).await;
        }
        let (affected, subtree, deferred, costly) = match result? {
            Refresh::Full => {
                log::info!("{} changed at its root; rescanning it", slot.root.display());
                return self.rescan_root_instead(slot, background).await;
            }
            Refresh::Partial {
                affected,
                subtree,
                deferred,
                costly,
            } => (affected, subtree.map(|t| Arc::new(*t)), deferred, costly),
        };
        log::debug!(
            "refreshed {} dir(s) in {} in {:.2?} ({} dirs read, {} changed, {} deferred)",
            dirs_count,
            slot.root.display(),
            started.elapsed(),
            dirs_read,
            affected.len(),
            deferred.len()
        );
        let changed = !affected.is_empty() || subtree.is_some();
        Self::record_refresh(
            &settings,
            slot,
            deferred,
            costly,
            changed.then_some(classes),
        );
        let snapshot = self.require_ref(&slot.root)?;
        if !changed {
            return Ok((snapshot, None));
        }
        self.emit(Event::TreeUpdated(snapshot.clone()));
        if deep {
            self.sync_outer(slot, affected).await;
        }
        Ok((snapshot, subtree))
    }

    /// Re-classifies `affected` in `tree`, which is back in `slot` already: classifying a
    /// busy subtree takes seconds, and readers (the dashboard) left the root out while its
    /// tree was taken.
    async fn reclassify_shared(
        slot: &RootSlot,
        rules: Arc<RuleSet>,
        tree: Arc<Tree>,
        mut classes: BTreeMap<PathBuf, Classification>,
        affected: &[PathBuf],
        background: bool,
    ) -> BTreeMap<PathBuf, Classification> {
        let affected = affected.to_vec();
        match tokio::task::spawn_blocking(move || {
            let _priority = bclean_scan::Background::enter_if(background);
            refresh::reclassify(&rules, &tree, &mut classes, &affected);
            classes
        })
        .await
        {
            Ok(updated) => updated,
            Err(e) => {
                log::error!("re-classifying {} failed: {e}", slot.root.display());
                slot.state.read().classes.clone()
            }
        }
    }

    /// Records a completed refresh in `slot`: cooldowns and postponed directories, and the
    /// new classifications when the tree changed.
    fn record_refresh(
        settings: &Settings,
        slot: &RootSlot,
        deferred: Vec<PathBuf>,
        costly: Vec<refresh::Costly>,
        classes: Option<BTreeMap<PathBuf, Classification>>,
    ) {
        let finished = Instant::now();
        let mut state = slot.state.write();
        state.cooldowns.retain(|_, t| *t > finished);
        for costly in costly {
            state.deferred_dirs.remove(&costly.path);
            let wait = Self::cooldown(settings, costly.took, costly.summarized);
            state.cooldowns.insert(costly.path, finished + wait);
        }
        state.deferred_dirs.extend(deferred);
        state.refreshes += 1;
        state.refreshed_at = Some(unix_now());
        if let Some(classes) = classes {
            state.classes = classes;
            state.generation += 1;
            state.unsaved_since.get_or_insert(finished);
        }
    }

    /// Copies `paths`, just rescanned in `slot` (a nested root such as `~`), into every loaded
    /// root around it (`/`), in the background. Called with `slot`'s operation lock held, so
    /// the copies come from a tree no refresh is changing; they are applied in the order they
    /// were taken.
    ///
    /// Outer roots never rescan what a nested root just rescanned: a lost-history rescan of
    /// `~` takes tens of seconds on every core, and repeating it for `/` doubled that cost for
    /// the same result.
    async fn sync_outer(&self, slot: &Arc<RootSlot>, paths: Vec<PathBuf>) {
        let mut outer: Vec<Arc<RootSlot>> = self
            .slots()
            .into_iter()
            .filter(|o| o.root != slot.root && slot.root.starts_with(&o.root))
            .collect();
        if outer.is_empty() || paths.is_empty() {
            return;
        }
        outer.sort_by_key(|o| std::cmp::Reverse(o.root.components().count()));
        let (tree, classes) = {
            let state = slot.state.read();
            (state.tree.clone(), state.classes.clone())
        };
        let Some(tree) = tree else {
            return;
        };
        let extracted =
            tokio::task::spawn_blocking(move || refresh::extract_grafts(&tree, &classes, &paths))
                .await;
        let grafts = match extracted {
            Ok(grafts) => Arc::new(grafts),
            Err(e) => {
                log::warn!(
                    "copying {} for outer roots failed: {e}",
                    slot.root.display()
                );
                return;
            }
        };
        let engine = self.clone();
        let mut tail = self.inner.sync_tail.lock();
        let previous = tail.take();
        let done = SyncDone {
            done: Arc::clone(&self.inner.syncs_done),
            seq: self.inner.syncs_queued.fetch_add(1, Ordering::SeqCst) + 1,
        };
        *tail = Some(tokio::spawn(async move {
            let _done = done;
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            for slot in outer {
                if let Err(e) = engine.adopt_grafts(&slot, Arc::clone(&grafts)).await {
                    log::warn!("updating {} failed: {e}", slot.root.display());
                }
            }
        }));
    }

    /// Whether another loaded root lies inside `root` (`~` inside `/`).
    fn has_inner_roots(&self, root: &Path) -> bool {
        self.slots()
            .iter()
            .any(|s| s.root != root && s.root.starts_with(root))
    }

    /// Waits for the copies into outer roots queued so far (see [`Self::sync_outer`]).
    ///
    /// A copy holds an inner root's subtree as last rescanned. Applied after a later shallow
    /// reconcile of the outer root, it put back what that reconcile had just removed: a
    /// directory cleaned while `~` was being rescanned stayed in `/` (and in its clean-safe
    /// list) until something else changed next to it. Outer roots therefore reconcile only
    /// once the copies queued before have landed.
    async fn await_syncs(&self) {
        let queued = self.inner.syncs_queued.load(Ordering::SeqCst);
        let mut done = self.inner.syncs_done.subscribe();
        let _ = done.wait_for(|d| *d >= queued).await;
    }

    /// Replaces the subtrees in `grafts` in `slot`'s tree (see [`Self::sync_outer`]).
    async fn adopt_grafts(
        &self,
        slot: &Arc<RootSlot>,
        grafts: Arc<Vec<refresh::Graft>>,
    ) -> Result<()> {
        let _op = slot.op.lock().await;
        let (tree, mut classes) = {
            let state = slot.state.read();
            (state.tree.clone(), state.classes.clone())
        };
        let Some(tree) = tree else {
            return Ok(());
        };
        let rules = Arc::clone(&self.settings().rules);
        let started = Instant::now();
        // Works on a copy (see `refresh_locked`): grafting `~` into `/` is not instant.
        let (tree, classes, adopted) = tokio::task::spawn_blocking(move || {
            let mut tree = Arc::unwrap_or_clone(tree);
            let mut adopted = 0_usize;
            for graft in grafts.iter() {
                if Self::tree_covers(&tree, &graft.path)
                    && refresh::adopt(&rules, &mut tree, &mut classes, graft)
                {
                    adopted += 1;
                }
            }
            (tree, classes, adopted)
        })
        .await?;
        if adopted == 0 {
            return Ok(());
        }
        {
            let mut state = slot.state.write();
            state.tree = Some(Arc::new(tree));
            state.classes = classes;
            state.generation += 1;
            state.refreshes += 1;
            state.unsaved_since.get_or_insert_with(Instant::now);
        }
        log::debug!(
            "copied {adopted} subtree(s) into {} in {:.2?}",
            slot.root.display(),
            started.elapsed()
        );
        self.emit(Event::TreeUpdated(self.require_ref(&slot.root)?));
        Ok(())
    }

    /// How long an expensive directory waits before it is refreshed again, after a refresh
    /// that took `took`: long enough that refreshing it takes at most
    /// `monitor.rescan_budget_percent` of wall time, and at least
    /// `monitor.summary_refresh_interval` for a re-measured summarized directory.
    ///
    /// A busy build writes into `target/` continuously, and re-walking a 20,000-directory
    /// `target/` every minute costs more than the index is worth during the build. Likewise a
    /// temp directory with 40,000 entries takes seconds to re-list and changes every few.
    fn cooldown(settings: &Settings, took: Duration, summarized: bool) -> Duration {
        let monitor = &settings.config().monitor;
        let percent = u32::from(monitor.rescan_budget_percent.clamp(1, 100));
        let budget = took * (100 - percent) / percent;
        if summarized {
            budget.max(monitor.summary_refresh_interval.duration())
        } else {
            budget
        }
    }

    /// Watch configuration for the index roots, resuming from the oldest persisted cursor.
    #[must_use]
    pub fn watch_config(&self, roots: &[PathBuf]) -> WatchConfig {
        let mut config = WatchConfig::new(roots.to_vec());
        config.max_watches = self.settings().config().monitor.max_watches;
        let mut oldest: Option<(u64, WatchCursor)> = None;
        for root in roots {
            let Some(slot) = self.inner.roots.lock().get(root).cloned() else {
                continue;
            };
            let Some(bytes) = slot.state.read().cursor.clone() else {
                continue;
            };
            let Ok(cursor) = WatchCursor::from_bytes(&bytes) else {
                continue;
            };
            #[allow(clippy::match_wildcard_for_single_variants)] // the enum is non_exhaustive
            let id = match &cursor {
                WatchCursor::FsEvents { event_id, .. } => *event_id,
                _ => u64::MAX,
            };
            if oldest.as_ref().is_none_or(|(o, _)| id < *o) {
                oldest = Some((id, cursor));
            }
        }
        config.since = oldest.map(|(_, c)| c);
        config
    }

    /// Records the names of active change-watching backends (shown in status).
    pub fn set_watchers(&self, names: Vec<String>) {
        *self.inner.watchers.lock() = names;
    }

    // ----- planning & execution -----

    fn find_class(&self, path: &Path) -> Option<(Classification, Option<u64>)> {
        let root = self.root_for(path)?;
        let slot = self.inner.roots.lock().get(&root).cloned()?;
        let state = slot.state.read();
        let size = state.tree.as_ref().and_then(|t| {
            t.find(path)
                .map(|id| t.size(id, size_mode(&self.settings())))
        });
        state.classes.get(path).cloned().map_or_else(
            || size.map(|s| (explicit_class(s), Some(s))),
            |c| Some((c, size)),
        )
    }

    /// Builds a plan for explicit paths: classified paths use their classification; anything
    /// else is planned as an explicit `TRASH` of its measured size.
    #[must_use]
    pub fn plan_for_paths(&self, paths: &[PathBuf]) -> Plan {
        let candidates: Vec<Candidate> = paths
            .iter()
            .filter_map(|p| {
                let path = std::path::absolute(p).ok()?;
                let class = self
                    .find_class(&path)
                    .map(|(c, _)| c)
                    .or_else(|| path.exists().then(|| explicit_class(0)))?;
                let kind = bclean_actions::EntryKind::of(&path).ok();
                Some(Candidate::new(path, kind, class))
            })
            .collect();
        Plan::from_candidates(&candidates)
    }

    /// Why `path`, to be cleaned with `action`, is in use right now, if it is:
    ///
    /// * a process runs inside it (a database kept in `target/`) or runs a program from it,
    ///   however idle, unless inside a part the action keeps, or
    /// * a process doing something (not an idle shell, git UI, or agent session left open:
    ///   see [`bclean_actions::busy::ActivitySampler`]) works inside its project, other than
    ///   one running a program from `path` that the action keeps.
    ///
    /// A tool built in its own repository and run from there all day (`bcode` from
    /// `bcode/target/release`, a dev server) uses some CPU now and then; counted as work on
    /// the project, it kept the project's build output in use for as long as it ran, though
    /// trimming keeps the very binary it runs.
    ///
    /// The process list is refreshed at most every [`IN_USE_TTL`].
    #[must_use]
    pub fn in_use(&self, path: &Path, action: &ActionSpec) -> Option<String> {
        self.in_use_with(path, action, |path| self.project_root(path))
    }

    /// [`Engine::in_use`], with `project` finding the project `path` belongs to (asked only
    /// when some process is working).
    pub(crate) fn in_use_with(
        &self,
        path: &Path,
        action: &ActionSpec,
        project: impl FnOnce(&Path) -> Option<PathBuf>,
    ) -> Option<String> {
        let processes = self.processes();
        if processes.list.is_empty() {
            return None;
        }
        if let Some(why) = self.running_inside(path, action) {
            return Some(why);
        }
        let path = firmlinked(path);
        // Cheap checks first: the dashboard asks for tens of thousands of items.
        if processes.working_cwds.is_empty() {
            return None;
        }
        let project = project(&path)?;
        if !any_under(&processes.working_cwds, &project) {
            return None;
        }
        let kept = kept_globs(action);
        processes
            .list
            .iter()
            .filter(|p| p.active && !p.shell && p.cwd.starts_with(&project))
            .find(|p| {
                !p.exe.as_ref().is_some_and(|exe| {
                    exe.strip_prefix(&path)
                        .is_ok_and(|rel| is_kept(kept.as_ref(), rel))
                })
            })
            .map(|p| format!("{} is working in {}", p.name, p.cwd.display()))
    }

    /// Why `path`, to be cleaned with `action`, is in use by a process running inside it
    /// (however idle), if one does outside what the action keeps.
    #[must_use]
    pub fn running_inside(&self, path: &Path, action: &ActionSpec) -> Option<String> {
        let path = firmlinked(path);
        let processes = self.processes();
        if !any_under(&processes.paths, &path) {
            return None;
        }
        let kept = kept_globs(action);
        let inside = processes.list.iter().find_map(|p| {
            let rel = p.cwd.strip_prefix(&path).ok()?;
            (!is_kept(kept.as_ref(), rel))
                .then(|| format!("{} runs inside it ({})", p.name, p.cwd.display()))
        });
        inside.or_else(|| {
            processes.list.iter().find_map(|p| {
                let exe = p.exe.as_ref()?;
                let rel = exe.strip_prefix(&path).ok()?;
                (!is_kept(kept.as_ref(), rel))
                    .then(|| format!("{} runs from it ({})", p.name, exe.display()))
            })
        })
    }

    /// The project `path` belongs to ([`bclean_staleness::find_project_root`]), remembered
    /// for [`PROJECT_ROOT_TTL`]: finding it probes the filesystem at every level.
    fn project_root(&self, path: &Path) -> Option<PathBuf> {
        let now = Instant::now();
        if let Some((at, root)) = self.inner.project_roots.lock().get(path)
            && now.duration_since(*at) < PROJECT_ROOT_TTL
        {
            return root.clone();
        }
        let home = self.inner.load.expander.home().map(Path::to_path_buf);
        let root = bclean_staleness::find_project_root(
            path,
            home.as_deref(),
            bclean_staleness::DEFAULT_PROJECT_MARKERS,
        );
        let mut cache = self.inner.project_roots.lock();
        if cache.len() >= PROJECT_ROOT_CACHE_MAX {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), (now, root.clone()));
        root
    }

    fn processes(&self) -> Arc<Processes> {
        let mut working = self.inner.working.lock();
        if let Some(at) = working.at
            && at.elapsed() < IN_USE_TTL
        {
            return Arc::clone(&working.processes);
        }
        let list: Vec<RunningProcess> = working
            .sampler
            .sample()
            .into_iter()
            .map(|(p, active)| RunningProcess {
                shell: p.is_shell(),
                name: p.name,
                cwd: firmlinked(&p.cwd),
                exe: p.exe.as_deref().map(firmlinked),
                active,
            })
            .collect();
        let processes = Arc::new(Processes::new(list));
        working.at = Some(Instant::now());
        working.processes = Arc::clone(&processes);
        processes
    }

    /// Candidates an automatic clean may consider: every classified entry, except those a
    /// process runs inside and build output of a project in use (see [`Engine::in_use`]).
    #[must_use]
    pub fn automatic_candidates(&self) -> Vec<Candidate> {
        let mut candidates = self.all_candidates();
        candidates.retain(|c| {
            let action = &c.classification.action;
            if c.classification.staleness.project_scoped {
                self.in_use(&c.path, action).is_none()
            } else {
                self.running_inside(&c.path, action).is_none()
            }
        });
        candidates
    }

    /// Every classified entry of every loaded root as a plan candidate.
    #[must_use]
    pub fn all_candidates(&self) -> Vec<Candidate> {
        let mut out = Vec::new();
        for slot in self.slots() {
            let state = slot.state.read();
            out.extend(state.classes.iter().map(|(p, c)| {
                Candidate::new(p.clone(), Some(bclean_actions::EntryKind::Dir), c.clone())
            }));
        }
        for c in &mut out {
            c.kind = bclean_actions::EntryKind::of(&c.path).ok();
        }
        out
    }

    /// Plan of everything safe to clean ([`SelectSpec::safe`]: stale items of automatic
    /// rules) over every root.
    #[must_use]
    pub fn plan_auto(&self) -> Plan {
        let candidates = self.automatic_candidates();
        let chosen = bclean_policy::select(
            &SelectSpec::safe(),
            &BudgetSpec::default(),
            &candidates,
            None,
            None,
        );
        Plan::from_candidates(chosen)
    }

    fn executor(&self, dry_run: bool) -> Result<Executor> {
        executor_for(&self.settings(), &self.inner.data_dir, dry_run)
    }

    /// Why each plan item would be skipped right now (`None` = actionable).
    ///
    /// # Errors
    ///
    /// * [`EngineError::Protect`] if a protected-path pattern is invalid
    pub async fn preflight(&self, plan: &Plan) -> Result<Vec<Option<String>>> {
        let executor = self.executor(true)?;
        let plan = plan.clone();
        Ok(tokio::task::spawn_blocking(move || {
            plan.items
                .iter()
                .map(|item| executor.preflight(item).err().map(|r| r.to_string()))
                .collect()
        })
        .await?)
    }

    /// Executes `plan` (dry run with `dry_run` or for shadow plans), journaling each attempted
    /// item as it finishes, publishing `ACTION_PROGRESS` events (and sending them to
    /// `progress`), then rescans the parents of completed items.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Protect`] if a protected-path pattern is invalid
    /// * [`EngineError::Join`] if the executor panics
    pub async fn execute(
        &self,
        mut plan: Plan,
        dry_run: bool,
        cancel: CancelToken,
        progress: Option<mpsc::UnboundedSender<ActionProgress>>,
    ) -> Result<ExecutionReport> {
        for item in &mut plan.items {
            if item.entries.is_none() {
                item.entries = self.indexed_entries(&item.path);
            }
        }
        let exec = self.inner.exec_lock.lock().await;
        let executor = self.executor(dry_run)?;
        let events = self.inner.events.clone();
        let notify = move |p: ActionProgress| {
            if let Ok(value) = serde_json::to_value(&p) {
                let _ = events.send(Event::ActionProgress { value });
            }
            if let Some(tx) = &progress {
                let _ = tx.send(p);
            }
        };
        notify(ActionProgress::Started {
            total: plan.items.len(),
            dry_run: dry_run || plan.shadow,
        });
        let (jtx, mut jrx) = mpsc::unbounded_channel::<JournalEntry>();
        let inner = Arc::clone(&self.inner);
        let writer = tokio::spawn(async move {
            while let Some(entry) = jrx.recv().await {
                if let Err(e) = inner.journal.append(&entry).await {
                    log::error!("failed to journal {}: {e}", entry.path.display());
                }
            }
        });
        let (report, notify) = tokio::task::spawn_blocking(move || {
            let report = executor.execute(&plan, &cancel, |p| match p {
                Progress::Started { index, total, item } => notify(ActionProgress::ItemStarted {
                    index,
                    total,
                    path: item.path.clone(),
                }),
                Progress::Advanced {
                    index,
                    total,
                    removed,
                    entries,
                } => notify(ActionProgress::ItemAdvanced {
                    index,
                    total,
                    removed,
                    entries,
                }),
                Progress::Finished {
                    index,
                    total,
                    result,
                } => {
                    if let Some(entry) = &result.journal_entry {
                        let _ = jtx.send(entry.clone());
                    }
                    notify(ActionProgress::ItemFinished {
                        index,
                        total,
                        result: Box::new(result.clone()),
                    });
                }
            });
            (report, notify)
        })
        .await?;
        writer.await?;
        notify(ActionProgress::Finished {
            dry_run: report.dry_run,
            estimated_freed: report.estimated_freed,
            measured_freed: report.measured_freed,
            cancelled: report.cancelled,
        });
        if !report.dry_run {
            drop(exec);
            self.refresh_after_clean(&report).await;
        }
        Ok(report)
    }

    /// Refreshes the index around the items `report` cleaned.
    async fn refresh_after_clean(&self, report: &ExecutionReport) {
        let done: Vec<&Path> = report
            .results
            .iter()
            .filter(|r| r.outcome == ItemOutcome::Done)
            .map(|r| r.path.as_path())
            .collect();
        // What an action left in place (a trimmed `target/` with its release binaries) is
        // measured again: its parent's listing does not look inside it, so the index kept its
        // old size and offered it for cleaning again and again.
        let remaining: Vec<PathBuf> = done
            .iter()
            .filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
            .map(|p| p.to_path_buf())
            .collect();
        let parents: Vec<PathBuf> = done
            .iter()
            .filter_map(|p| p.parent().map(Path::to_path_buf))
            .collect();
        let refreshed = async {
            self.apply_dirs(remaining, RefreshMode::Deep { expand: false }, false)
                .await?;
            self.apply_dirty(parents).await
        };
        if let Err(e) = refreshed.await {
            log::warn!("failed to refresh the index after cleaning: {e}");
        }
    }

    /// Reverses a journaled action and refreshes the index around the restored path.
    /// Returns the undo record.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Undo`] if the entry does not exist, is not reversible, was already
    ///   undone, or the restore fails
    pub async fn undo(&self, id: &str) -> Result<JournalEntry> {
        let entry = bclean_actions::prepare_undo(&self.inner.journal, id).await?;
        let record =
            tokio::task::spawn_blocking(move || bclean_actions::perform_undo(&entry)).await??;
        self.inner.journal.append(&record).await?;
        if let Some(parent) = record.path.parent()
            && let Err(e) = self.apply_dirty(vec![parent.to_path_buf()]).await
        {
            log::warn!("failed to refresh the index after undo: {e}");
        }
        Ok(record)
    }

    /// Writes `subtree` to a new file under `<data>/expanded/` for an IPC client to read (and
    /// delete). Leftovers are removed when the engine opens.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Store`] if the file cannot be written
    /// * [`EngineError::Join`] if the writer panics
    pub async fn write_subtree(&self, subtree: Arc<Tree>) -> Result<PathBuf> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = self.inner.data_dir.join(EXPANDED_DIR);
        let path = dir.join(format!("{}-{n}.snap", std::process::id()));
        let file = path.clone();
        tokio::task::spawn_blocking(move || -> std::result::Result<(), StoreError> {
            std::fs::create_dir_all(&dir)?;
            let meta = SnapshotMeta {
                scanned_at: unix_now(),
                backend: String::new(),
                cursor: None,
            };
            bclean_index::snapshot::write_tree(&file, &subtree, &meta)?;
            Ok(())
        })
        .await??;
        Ok(path)
    }

    /// Entries the index holds at `path` (itself included), if it is indexed.
    fn indexed_entries(&self, path: &Path) -> Option<u64> {
        let root = self.root_for(path)?;
        let tree = self.slot(&root).state.read().tree.clone()?;
        tree.find(path).map(|id| tree.info(id).items)
    }

    /// Most recent journal entries, newest first.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Journal`] if the journal cannot be read
    pub async fn journal(&self, limit: usize) -> Result<Vec<JournalEntry>> {
        let mut entries = self.inner.journal.entries().await?;
        entries.reverse();
        entries.truncate(limit);
        Ok(entries)
    }

    // ----- monitoring -----

    /// Current usage of the monitored volumes (`monitor.volumes`).
    ///
    /// # Errors
    ///
    /// * [`EngineError::Volume`] if volumes cannot be listed
    pub async fn volumes(&self) -> Result<Vec<VolumeStats>> {
        let settings = self.settings();
        let specs = settings.config().monitor.volumes.clone();
        let expander = settings.expander.clone();
        tokio::task::spawn_blocking(move || monitored_volumes(&specs, &expander)).await?
    }

    /// Samples volumes, records them in history, and publishes a `VOLUMES` event.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Volume`] / [`EngineError::History`] on failures
    pub async fn sample_volumes(&self) -> Result<Vec<VolumeStats>> {
        let volumes = self.volumes().await?;
        self.inner.store.history().record_volumes(&volumes).await?;
        self.emit(Event::Volumes {
            volumes: volumes.clone(),
        });
        Ok(volumes)
    }

    /// Records a history rollup for every loaded root and prunes expired history.
    ///
    /// # Errors
    ///
    /// * [`EngineError::History`] if a write fails
    pub async fn record_rollups(&self) -> Result<()> {
        let settings = self.settings();
        let monitor = &settings.config().monitor;
        let now = unix_now();
        let history = self.inner.store.history();
        for slot in self.slots() {
            let tree = slot.state.read().tree.clone();
            if let Some(tree) = tree {
                history
                    .record_rollup(&tree, now, monitor.history_depth)
                    .await?;
            }
        }
        let pruned = history
            .prune_retention(monitor.history_retention.duration(), now)
            .await?;
        log::debug!("history rollup recorded; pruned {pruned:?}");
        Ok(())
    }

    /// Volume samples of `mount_point` since `since`.
    ///
    /// # Errors
    ///
    /// * [`EngineError::History`] if the query fails
    pub async fn volume_history(&self, mount_point: &str, since: i64) -> Result<Vec<VolumeStats>> {
        Ok(self
            .inner
            .store
            .history()
            .volume_series(mount_point, since)
            .await?)
    }

    /// Directories under `root` that grew the most since `since`.
    ///
    /// # Errors
    ///
    /// * [`EngineError::History`] if the query fails
    pub async fn top_growth(
        &self,
        root: &Path,
        since: i64,
        limit: usize,
    ) -> Result<Vec<GrowthEntry>> {
        let root = absolute(root)?;
        Ok(self
            .inner
            .store
            .history()
            .top_growth(&root, since, limit)
            .await?
            .into_iter()
            .map(|g| GrowthEntry {
                path: g.path,
                from: g.before_allocated,
                to: g.after_allocated,
            })
            .collect())
    }

    async fn prefetch_history(&self, volumes: &[VolumeStats], now: i64) -> Result<MemoryHistory> {
        let history = self.inner.store.history();
        let mut memory = MemoryHistory::default();
        for volume in volumes {
            for sample in history
                .volume_series(&volume.mount_point, now - VOLUME_LOOKBACK_SECS)
                .await?
            {
                memory.record_volume(&volume.mount_point, sample.at, sample.used());
            }
        }
        let settings = self.settings();
        for spec in settings.config().policies.values() {
            if let TriggerSpec::Growth { path, within, .. } = &spec.trigger {
                let key = bclean_actions::protect::expand_tilde(path);
                let since = now.saturating_sub(i64::try_from(within.as_secs()).unwrap_or(0) + 1);
                for point in history.size_series(&key, since).await? {
                    memory.record_dir(key.clone(), point.at, point.allocated);
                }
            }
        }
        Ok(memory)
    }

    /// Evaluates policies against `volumes`, plans and executes (shadow plans as dry runs),
    /// and raises alerts.
    ///
    /// # Errors
    ///
    /// * [`EngineError::History`] if history cannot be read
    /// * Same as [`Engine::execute`]
    pub async fn evaluate_policies(&self, volumes: &[VolumeStats]) -> Result<Vec<PolicyOutcome>> {
        let now = unix_now();
        let memory = self.prefetch_history(volumes, now).await?;
        let firings = self
            .inner
            .policy
            .lock()
            .await
            .evaluate(now, volumes, &memory, &memory);
        if firings.is_empty() {
            return Ok(Vec::new());
        }
        let candidates = self.automatic_candidates();
        let mut out = Vec::new();
        for firing in firings {
            let planned = self
                .inner
                .policy
                .lock()
                .await
                .plan(&firing, &candidates, None);
            log::info!("policy {} fired: {}", firing.policy_id, planned.event.body);
            self.raise(planned.event, &firing.notify).await;
            let report = if let Some(plan) = planned.plan.as_ref().filter(|p| !p.is_empty()) {
                let result = self
                    .execute(plan.clone(), false, CancelToken::new(), None)
                    .await?;
                if !result.dry_run {
                    self.raise(
                        bclean_policy::result_event(&firing, &result),
                        &firing.notify,
                    )
                    .await;
                }
                Some(result)
            } else {
                None
            };
            out.push(PolicyOutcome {
                firing,
                plan: planned.plan,
                report,
            });
        }
        Ok(out)
    }

    /// Publishes an alert, records it in the BMUX buffer, and delivers it to `sinks`.
    pub async fn raise(&self, event: AlertEvent, sinks: &[String]) {
        self.emit(Event::Alert(event.clone()));
        let settings = self.settings();
        let has_bmux_sink = sinks.iter().any(|s| {
            settings
                .config()
                .alerts
                .get(s)
                .is_some_and(|a| a.sink == AlertSink::Bmux)
        });
        if !has_bmux_sink {
            self.inner.bmux.push("engine", event.clone(), unix_now());
        }
        let router = Arc::clone(&self.inner.router.read());
        let sinks = sinks.to_vec();
        let delivered = tokio::task::spawn_blocking(move || router.dispatch(&event, &sinks)).await;
        if let Err(e) = delivered {
            log::warn!("alert delivery failed: {e}");
        }
    }

    /// Active (unacknowledged) alerts.
    #[must_use]
    pub fn alerts(&self) -> Vec<AlertEvent> {
        self.inner
            .bmux
            .active()
            .into_iter()
            .map(|a| a.event)
            .collect()
    }

    /// Acknowledges alerts with `key`; returns how many were acknowledged.
    #[must_use]
    pub fn ack_alert(&self, key: &str) -> usize {
        self.inner.bmux.acknowledge_key(key)
    }

    /// Status of every loaded root.
    #[must_use]
    pub fn root_statuses(&self) -> Vec<RootStatus> {
        self.slots()
            .iter()
            .map(|slot| {
                let state = slot.state.read();
                RootStatus {
                    root: slot.root.clone(),
                    scanning: state.progress.is_some(),
                    progress: state.progress.as_ref().map(|p| progress_info(p.snapshot())),
                    generation: state.generation,
                    scanned_at: state.scanned_at,
                    nodes: state.tree.as_ref().map_or(0, |t| t.len() as u64),
                    total_allocated: state
                        .tree
                        .as_ref()
                        .map_or(0, |t| t.size(NodeId::ROOT, SizeMode::Allocated)),
                    full_scans: state.full_scans,
                    refreshes: state.refreshes,
                    reconciles: state.reconciles,
                }
            })
            .collect()
    }

    /// Daemon status for this engine.
    #[must_use]
    pub fn status(&self, version: &str) -> DaemonStatus {
        let settings = self.settings();
        DaemonStatus {
            pid: std::process::id(),
            version: version.to_owned(),
            started_at: self.inner.started_at,
            roots: self.root_statuses(),
            policies: settings
                .config()
                .policies
                .values()
                .filter(|p| p.enabled)
                .count(),
            active_alerts: self.inner.bmux.active_count(),
            watchers: self.inner.watchers.lock().clone(),
        }
    }
}

/// The user's processes as last sampled (see [`Engine::in_use`]).
#[derive(Debug, Default)]
struct Working {
    sampler: bclean_actions::busy::ActivitySampler,
    at: Option<Instant>,
    processes: Arc<Processes>,
}

/// A process listing, with its paths indexed: [`Engine::in_use`] is asked about tens of
/// thousands of items at once, and comparing each with every process took a second.
#[derive(Debug, Default)]
struct Processes {
    list: Vec<RunningProcess>,
    /// Every process's working directory and executable.
    paths: BTreeSet<PathBuf>,
    /// Working directories of processes doing something (not shells).
    working_cwds: BTreeSet<PathBuf>,
}

impl Processes {
    fn new(list: Vec<RunningProcess>) -> Self {
        let paths = list
            .iter()
            .flat_map(|p| std::iter::once(p.cwd.clone()).chain(p.exe.clone()))
            .collect();
        let working_cwds = list
            .iter()
            .filter(|p| p.active && !p.shell)
            .map(|p| p.cwd.clone())
            .collect();
        Self {
            list,
            paths,
            working_cwds,
        }
    }
}

/// Whether `set` holds `dir` or a path inside it. Paths order by component, so everything
/// inside `dir` sorts right after it.
fn any_under(set: &BTreeSet<PathBuf>, dir: &Path) -> bool {
    set.range::<Path, _>((std::ops::Bound::Included(dir), std::ops::Bound::Unbounded))
        .next()
        .is_some_and(|p| p.starts_with(dir))
}

/// One process of [`Working`].
#[derive(Debug)]
struct RunningProcess {
    name: String,
    cwd: PathBuf,
    /// Executable, where known.
    exe: Option<PathBuf>,
    shell: bool,
    /// Used CPU since the previous sample.
    active: bool,
}

/// What cleaning with `action` keeps (a trim's `keep` globs), as a glob set.
fn kept_globs(action: &ActionSpec) -> Option<globset::GlobSet> {
    let ActionSpec::Trim { keep } = action else {
        return None;
    };
    keep.iter()
        .filter_map(|k| globset::Glob::new(&k.glob).ok())
        .fold(globset::GlobSetBuilder::new(), |mut set, glob| {
            set.add(glob);
            set
        })
        .build()
        .ok()
}

/// Whether `rel` (inside the cleaned item) lies in, or is, something `kept` matches.
fn is_kept(kept: Option<&globset::GlobSet>, rel: &Path) -> bool {
    kept.is_some_and(|kept| {
        rel.ancestors()
            .any(|dir| !dir.as_os_str().is_empty() && kept.is_match(dir))
    })
}

/// How long [`Engine::project_root`] reuses an answer.
const PROJECT_ROOT_TTL: Duration = Duration::from_secs(300);

/// Remembered project roots beyond this are dropped all at once.
const PROJECT_ROOT_CACHE_MAX: usize = 200_000;

/// How long [`Engine::in_use`] reuses a process listing.
const IN_USE_TTL: Duration = Duration::from_secs(30);

/// `path` as macOS firmlinks present it: the data volume, mounted at `/System/Volumes/Data`,
/// appears at `/` (`/System/Volumes/Data/Users/me` is `/Users/me`). Elsewhere, `path`.
pub(crate) fn firmlinked(path: &Path) -> PathBuf {
    if cfg!(target_os = "macos")
        && let Ok(rest) = path.strip_prefix("/System/Volumes/Data")
    {
        return Path::new("/").join(rest);
    }
    path.to_path_buf()
}

const fn size_mode(settings: &Settings) -> SizeMode {
    match settings.config().scan.size_mode {
        bclean_model::SizeModeSpec::Allocated => SizeMode::Allocated,
        bclean_model::SizeModeSpec::Apparent => SizeMode::Apparent,
    }
}

/// Builds the actions executor for `settings`, protecting the data directory (which holds the
/// journal).
///
/// # Errors
///
/// * [`EngineError::Protect`] if a protected-path pattern is invalid
pub fn executor_for(settings: &Settings, data_dir: &Path, dry_run: bool) -> Result<Executor> {
    let protector =
        Protector::from_config(&settings.config().protect)?.with_protected_dir(data_dir);
    Ok(Executor::new(
        protector,
        ExecutorOptions {
            dry_run,
            journal_path: Some(data_dir.join("journal.sqlite3")),
            ..ExecutorOptions::default()
        },
    ))
}

/// Why each item of `plan` would be skipped right now (`None` = actionable). Blocking.
///
/// # Errors
///
/// * [`EngineError::Protect`] if a protected-path pattern is invalid
pub fn preflight_plan(
    settings: &Settings,
    data_dir: &Path,
    plan: &Plan,
) -> Result<Vec<Option<String>>> {
    let executor = executor_for(settings, data_dir, true)?;
    Ok(plan
        .items
        .iter()
        .map(|item| executor.preflight(item).err().map(|r| r.to_string()))
        .collect())
}

/// Classification for an explicitly selected, unclassified path.
/// Marks a copy into outer roots finished, however its task ends (see
/// [`Engine::await_syncs`]).
struct SyncDone {
    done: Arc<tokio::sync::watch::Sender<u64>>,
    seq: u64,
}

impl Drop for SyncDone {
    fn drop(&mut self) {
        self.done.send_modify(|d| *d = (*d).max(self.seq));
    }
}

fn explicit_class(size: u64) -> Classification {
    Classification {
        rule_id: None,
        category: None,
        ephemeral: None,
        confidence: Confidence::High,
        staleness: Staleness::default(),
        size,
        score: 0.0,
        action: ActionSpec::Trash,
        auto: false,
        reasons: vec![Reason::new("EXPLICIT", "explicitly selected")],
    }
}

/// Converts scanner counters to protocol counters.
#[must_use]
pub const fn progress_info(p: ProgressSnapshot) -> ScanProgressInfo {
    ScanProgressInfo {
        dirs: p.dirs,
        files: p.files,
        bytes: p.bytes,
        errors: p.errors,
    }
}

fn monitored_volumes(specs: &[String], expander: &Expander) -> Result<Vec<VolumeStats>> {
    if specs.is_empty() || specs.iter().any(|s| s == "*") {
        return Ok(bclean_watch::list_volumes()?);
    }
    let mut out: BTreeMap<String, VolumeStats> = BTreeMap::new();
    for spec in specs {
        let path = expander.expand_path(spec)?;
        match bclean_watch::volume_for(&path) {
            Ok(v) => {
                out.insert(v.mount_point.clone(), v);
            }
            Err(e) => log::warn!("cannot stat volume {spec}: {e}"),
        }
    }
    Ok(out.into_values().collect())
}

/// Picks the newest completed, reversible, not-yet-undone entry from `entries` (any order).
#[must_use]
pub fn latest_undoable(entries: &[JournalEntry]) -> Option<&JournalEntry> {
    let undone: Vec<&str> = entries
        .iter()
        .filter(|e| e.outcome == bclean_actions::JournalOutcome::Done)
        .filter_map(|e| e.undoes.as_deref())
        .collect();
    entries
        .iter()
        .filter(|e| {
            e.outcome == bclean_actions::JournalOutcome::Done
                && e.undo.is_some()
                && e.undoes.is_none()
                && !undone.contains(&e.id.as_str())
        })
        .max_by(|a, b| a.at.cmp(&b.at).then_with(|| a.id.cmp(&b.id)))
}
