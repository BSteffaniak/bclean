//! [`bclean_tui::Backend`] implementations: [`LocalBackend`] (in-process engine) and
//! [`DaemonBackend`] (IPC client; trees are loaded from snapshot files, never sent over the
//! socket).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bclean_actions::{CancelToken, ExecutionReport, ItemResult, Plan};
use bclean_client::{Client, ClientOptions};
use bclean_engine::{ActionProgress, Engine, Settings};
use bclean_protocol::{Event, Request, Response, SnapshotRef, Topic};
use bclean_tree::{NodeId, Tree};
use bclean_tui::listing::ClassStore;
use bclean_tui::{
    ActionOverride, Backend, BackendEvent, BackendMode, BackendStatus, CleanPlan, CleanReport,
    EventSink, ExecutionEvent, PlanRequest, ScanProgress,
};
use parking_lot::Mutex;
use tokio::runtime::Handle;

use crate::conn::VERSION;

/// Shared plan bookkeeping.
#[derive(Debug, Default)]
struct Plans {
    next_id: u64,
    by_id: BTreeMap<u64, Plan>,
    cancel: Option<CancelToken>,
}

/// Minimum time between dashboard summaries recomputed for background changes.
const DASHBOARD_INTERVAL: Duration = Duration::from_secs(2);

/// What asks the dashboard refresher for a new summary.
#[derive(Debug, Default)]
struct DashboardNudge {
    /// The index changed: refetch, at most once per [`DASHBOARD_INTERVAL`].
    changed: tokio::sync::Notify,
    /// The user asked (a new idle window): refetch right away.
    now: tokio::sync::Notify,
}

impl DashboardNudge {
    fn changed(&self) {
        self.changed.notify_one();
    }

    fn now(&self) {
        self.now.notify_one();
    }
}

/// Runs `fetch` whenever `nudge` asks: right away for [`DashboardNudge::now`], at most once
/// per [`DASHBOARD_INTERVAL`] for [`DashboardNudge::changed`] (nudges meanwhile are coalesced
/// into one more fetch). Stops once the UI is gone.
fn spawn_dashboard_refresher<F, Fut>(
    handle: &Handle,
    nudge: Arc<DashboardNudge>,
    sink: EventSink,
    fetch: F,
) where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    handle.spawn(async move {
        let mut urgent = false;
        loop {
            if !urgent {
                tokio::select! {
                    () = nudge.changed.notified() => {}
                    () = nudge.now.notified() => {}
                }
            }
            if sink.is_closed() {
                break;
            }
            fetch().await;
            // A summary computed for an idle window the user already left is useless: a new
            // request cuts the pause short.
            urgent = tokio::select! {
                () = tokio::time::sleep(DASHBOARD_INTERVAL) => false,
                () = nudge.now.notified() => true,
            };
        }
    });
}

fn apply_override(plan: &mut Plan, action: &ActionOverride) {
    if let ActionOverride::Force(spec) = action {
        for item in &mut plan.items {
            item.action = spec.clone();
        }
    }
}

fn to_clean_plan(id: u64, request_id: u64, plan: &Plan, blocked: &[Option<String>]) -> CleanPlan {
    CleanPlan {
        id,
        request_id,
        items: plan
            .items
            .iter()
            .enumerate()
            .map(|(i, item)| bclean_tui::PlanItem {
                path: item.path.clone(),
                action: item.action.clone(),
                estimated_bytes: item.size,
                blocked: blocked.get(i).cloned().flatten(),
                note: item.rule_id.clone(),
            })
            .collect(),
    }
}

/// Filters a stored `actions_plan` down to the non-blocked items still present in the UI's
/// `plan` (respecting both preflight blocks and user deselections), and returns the mapping
/// from each retained item's execution index back to its index in `plan.items`.
fn filter_plan_for_execution(actions_plan: &mut Plan, plan: &CleanPlan) -> Vec<usize> {
    let included: BTreeSet<&Path> = plan
        .items
        .iter()
        .filter(|i| i.blocked.is_none())
        .map(|i| i.path.as_path())
        .collect();
    actions_plan
        .items
        .retain(|i| included.contains(i.path.as_path()));
    actions_plan
        .items
        .iter()
        .filter_map(|i| plan.items.iter().position(|p| p.path == i.path))
        .collect()
}

fn item_outcome(result: &ItemResult) -> bclean_tui::ItemOutcome {
    use bclean_actions::ItemOutcome as A;
    match &result.outcome {
        A::Done => bclean_tui::ItemOutcome::Done {
            freed_bytes: Some(
                result
                    .measured_freed
                    .map_or(result.estimated_freed, |m| u64::try_from(m).unwrap_or(0)),
            ),
        },
        A::DryRun => bclean_tui::ItemOutcome::Done { freed_bytes: None },
        A::Skipped(reason) => bclean_tui::ItemOutcome::Skipped {
            reason: reason.to_string(),
        },
        A::Failed(error) => bclean_tui::ItemOutcome::Failed {
            error: error.clone(),
        },
        A::Cancelled => bclean_tui::ItemOutcome::Skipped {
            reason: "cancelled".to_owned(),
        },
    }
}

fn clean_report(
    plan_id: u64,
    report: &ExecutionReport,
    elapsed: Duration,
    journal: Option<String>,
) -> CleanReport {
    use bclean_actions::ItemOutcome as A;
    let count = |f: fn(&A) -> bool| report.results.iter().filter(|r| f(&r.outcome)).count();
    CleanReport {
        plan_id,
        dry_run: report.dry_run,
        estimated_bytes: report.estimated_freed,
        measured_freed_bytes: report.measured_freed.map(|m| u64::try_from(m).unwrap_or(0)),
        done: count(|o| matches!(o, A::Done | A::DryRun)),
        skipped: count(|o| matches!(o, A::Skipped(_) | A::Cancelled)),
        failed: count(|o| matches!(o, A::Failed(_))),
        cancelled: report.cancelled,
        elapsed,
        journal,
    }
}

/// Maps an execution progress message to a TUI event (`Finished` is reported separately).
fn execution_event(progress: &ActionProgress) -> Option<ExecutionEvent> {
    match progress {
        ActionProgress::ItemStarted { index, .. } => {
            Some(ExecutionEvent::ItemStarted { index: *index })
        }
        ActionProgress::ItemAdvanced {
            index,
            removed,
            entries,
            ..
        } => Some(ExecutionEvent::ItemProgress {
            index: *index,
            removed: *removed,
            entries: *entries,
        }),
        ActionProgress::ItemFinished { index, result, .. } => Some(ExecutionEvent::ItemFinished {
            index: *index,
            outcome: item_outcome(result),
        }),
        ActionProgress::Started { .. } | ActionProgress::Finished { .. } => None,
    }
}

fn scan_progress(
    root: &Path,
    p: bclean_protocol::ScanProgressInfo,
    started: Instant,
) -> ScanProgress {
    ScanProgress {
        root: root.to_path_buf(),
        running: true,
        files: p.files,
        dirs: p.dirs,
        apparent_bytes: p.bytes,
        allocated_bytes: p.bytes,
        errors: p.errors,
        current: None,
        elapsed: started.elapsed(),
        expected_entries: None,
    }
}

// ----- local -----

/// Backend running the engine in-process (`--no-daemon`).
pub struct LocalBackend {
    engine: Engine,
    handle: Handle,
    /// The browsed root (changed by [`Backend::open_root`]).
    root: Arc<Mutex<PathBuf>>,
    sink: Option<EventSink>,
    plans: Arc<Mutex<Plans>>,
    dashboard: Arc<DashboardNudge>,
    one_filesystem: bool,
    /// See [`Backend::set_safe_after`].
    safe_after: Arc<Mutex<Option<u64>>>,
}

impl LocalBackend {
    /// Creates a backend browsing `root`; work runs on `handle`.
    #[must_use]
    pub fn new(engine: Engine, handle: Handle, root: PathBuf) -> Self {
        Self {
            engine,
            handle,
            root: Arc::new(Mutex::new(root)),
            sink: None,
            plans: Arc::new(Mutex::new(Plans::default())),
            dashboard: Arc::new(DashboardNudge::default()),
            one_filesystem: false,
            safe_after: Arc::new(Mutex::new(None)),
        }
    }

    /// Keeps the dashboard to the browsed root's filesystem (`-x`).
    #[must_use]
    pub const fn with_one_filesystem(mut self, one_filesystem: bool) -> Self {
        self.one_filesystem = one_filesystem;
        self
    }

    fn sink(&self) -> EventSink {
        self.sink.clone().expect("Backend::start is called first")
    }

    /// Starts the dashboard refresher: summaries over the index roots plus the browsed root,
    /// re-computed when [`Self::dashboard`] is nudged.
    fn spawn_dashboard(&self, sink: &EventSink) {
        let (engine, root) = (self.engine.clone(), Arc::clone(&self.root));
        let one_filesystem = self.one_filesystem;
        let safe_after = Arc::clone(&self.safe_after);
        let fetch_sink = sink.clone();
        spawn_dashboard_refresher(
            &self.handle,
            Arc::clone(&self.dashboard),
            sink.clone(),
            move || {
                let (engine, sink, root) =
                    (engine.clone(), fetch_sink.clone(), root.lock().clone());
                let window = safe_after.lock().map(std::time::Duration::from_secs);
                async move {
                    match engine.dashboard(&[root], one_filesystem, window).await {
                        Ok(summary) => sink.send(BackendEvent::Dashboard(Box::new(summary))),
                        Err(e) => sink.send(BackendEvent::Error(format!("dashboard: {e}"))),
                    };
                }
            },
        );
    }
}

fn send_tree(engine: &Engine, sink: &EventSink, root: &Path) {
    if let Some(tree) = engine.tree(root) {
        let items = engine
            .classifications_under(root)
            .into_iter()
            .map(|c| (c.path, c.classification))
            .collect();
        let classes = ClassStore::build(&tree, items);
        sink.send(BackendEvent::Reloaded { tree, classes });
    }
}

impl Backend for LocalBackend {
    fn start(&mut self, sink: EventSink) {
        self.sink = Some(sink.clone());
        let engine = self.engine.clone();
        let root = self.root.lock().clone();
        let mut events = engine.subscribe();
        let started = Instant::now();
        let listener_sink = sink.clone();
        let listener_engine = engine.clone();
        let listener_root = Arc::clone(&self.root);
        let dashboard = Arc::clone(&self.dashboard);
        self.spawn_dashboard(&sink);
        self.handle.spawn(async move {
            while let Ok(event) = events.recv().await {
                if listener_sink.is_closed() {
                    break;
                }
                if matches!(
                    event,
                    Event::TreeUpdated(_) | Event::Volumes { .. } | Event::Alert(_)
                ) {
                    dashboard.changed();
                }
                let current = listener_root.lock().clone();
                match event {
                    Event::ScanProgress { root, progress } if root == current => {
                        listener_sink.send(BackendEvent::Progress(scan_progress(
                            &root, progress, started,
                        )));
                    }
                    Event::TreeUpdated(s) if s.root == current => {
                        send_tree(&listener_engine, &listener_sink, &current);
                    }
                    _ => {}
                }
            }
        });
        self.handle.spawn(async move {
            match engine.scan(&root).await {
                Ok(report) => {
                    let mut done =
                        scan_progress(&root, bclean_engine::progress_info(report.stats), started);
                    done.running = false;
                    done.elapsed = report.elapsed;
                    sink.send(BackendEvent::Progress(done));
                }
                Err(e) => {
                    sink.send(BackendEvent::Error(format!("scan failed: {e}")));
                }
            }
        });
    }

    fn expand(&mut self, path: PathBuf) {
        let engine = self.engine.clone();
        let sink = self.sink();
        self.handle.spawn(async move {
            if let Err(e) = engine.rescan(&path, true).await {
                sink.send(BackendEvent::Error(format!(
                    "cannot expand {}: {e}",
                    path.display()
                )));
            }
        });
    }

    fn rescan(&mut self, path: PathBuf) {
        let engine = self.engine.clone();
        let sink = self.sink();
        let root = self.root.lock().clone();
        self.handle.spawn(async move {
            let result = if path == root {
                engine.scan(&root).await.map(drop)
            } else {
                engine.rescan(&path, false).await.map(drop)
            };
            if let Err(e) = result {
                sink.send(BackendEvent::Error(format!(
                    "rescan of {} failed: {e}",
                    path.display()
                )));
            }
        });
    }

    fn open_root(&mut self, path: PathBuf) {
        path.clone_into(&mut self.root.lock());
        let engine = self.engine.clone();
        let sink = self.sink();
        self.handle.spawn(async move {
            match engine.ensure_scanned(&path, false).await {
                Ok(_) => send_tree(&engine, &sink, &path),
                Err(e) => {
                    sink.send(BackendEvent::Error(format!(
                        "cannot open {}: {e}",
                        path.display()
                    )));
                }
            }
        });
    }

    fn build_plan(&mut self, request: PlanRequest) {
        let engine = self.engine.clone();
        let sink = self.sink();
        let plans = Arc::clone(&self.plans);
        let (root, one_filesystem) = (self.root.lock().clone(), self.one_filesystem);
        self.handle.spawn(async move {
            let paths = match &request.safe {
                Some(safe) => {
                    let window = safe.safe_after.map(std::time::Duration::from_secs);
                    safe.filter(engine.safe_paths(&[root], one_filesystem, window).await)
                }
                None => request.paths.clone(),
            };
            let mut plan = engine.plan_for_paths(&paths);
            apply_override(&mut plan, &request.action);
            let blocked = match engine.preflight(&plan).await {
                Ok(b) => b,
                Err(e) => {
                    sink.send(BackendEvent::Error(format!("cannot plan: {e}")));
                    return;
                }
            };
            let id = {
                let mut p = plans.lock();
                p.next_id += 1;
                let id = p.next_id;
                p.by_id.insert(id, plan.clone());
                id
            };
            sink.send(BackendEvent::Plan(to_clean_plan(
                id,
                request.request_id,
                &plan,
                &blocked,
            )));
        });
    }

    fn execute_plan(&mut self, plan: CleanPlan, dry_run: bool) {
        let engine = self.engine.clone();
        let sink = self.sink();
        let cancel = CancelToken::new();
        let Some(mut actions_plan) = ({
            let mut p = self.plans.lock();
            p.cancel = Some(cancel.clone());
            p.by_id.get(&plan.id).cloned()
        }) else {
            sink.send(BackendEvent::Error(format!("unknown plan {}", plan.id)));
            return;
        };
        let index_of = filter_plan_for_execution(&mut actions_plan, &plan);
        let journal = engine.journal_path().display().to_string();
        self.handle.spawn(async move {
            let started = Instant::now();
            sink.send(BackendEvent::Execution(ExecutionEvent::Started {
                plan_id: plan.id,
            }));
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let forward_sink = sink.clone();
            let forward = tokio::spawn(async move {
                while let Some(p) = rx.recv().await {
                    if let Some(mut ev) = execution_event(&p) {
                        remap_index(&mut ev, &index_of);
                        forward_sink.send(BackendEvent::Execution(ev));
                    }
                }
            });
            let result = engine
                .execute(actions_plan, dry_run, cancel, Some(tx))
                .await;
            let _ = forward.await;
            match result {
                Ok(report) => sink.send(BackendEvent::Execution(ExecutionEvent::Finished(
                    clean_report(plan.id, &report, started.elapsed(), Some(journal)),
                ))),
                Err(e) => sink.send(BackendEvent::Error(format!("clean failed: {e}"))),
            };
        });
    }

    fn cancel_execution(&mut self) {
        if let Some(cancel) = &self.plans.lock().cancel {
            cancel.cancel();
        }
    }

    fn set_safe_after(&mut self, secs: Option<u64>) {
        *self.safe_after.lock() = secs;
    }

    fn request_statuses(&mut self, under: PathBuf) {
        let engine = self.engine.clone();
        let sink = self.sink();
        let (root, one_filesystem) = (self.root.lock().clone(), self.one_filesystem);
        let safe_after = *self.safe_after.lock();
        self.handle.spawn(async move {
            let window = safe_after.map(std::time::Duration::from_secs);
            let items = engine
                .statuses(&[root], one_filesystem, window, Some(&under))
                .await;
            sink.send(BackendEvent::Statuses {
                under,
                safe_after,
                items,
            });
        });
    }

    fn request_history(&mut self, paths: Vec<PathBuf>, since: i64) {
        let engine = self.engine.clone();
        let sink = self.sink();
        self.handle.spawn(async move {
            match engine.size_history(&paths, since).await {
                Ok(history) => sink.send(BackendEvent::History(Box::new(history))),
                Err(e) => sink.send(BackendEvent::Error(format!("history: {e}"))),
            };
        });
    }

    fn refresh_dashboard(&mut self) {
        self.dashboard.now();
        let engine = self.engine.clone();
        let Some(sink) = self.sink.clone() else {
            return;
        };
        self.handle.spawn(async move {
            match engine.volumes().await {
                Ok(v) => {
                    sink.send(BackendEvent::Volumes(v));
                }
                Err(e) => {
                    sink.send(BackendEvent::Error(format!("volumes: {e}")));
                }
            }
            sink.send(BackendEvent::Alerts(engine.alerts()));
            sink.send(BackendEvent::Status(BackendStatus {
                mode: BackendMode::Local,
                connected: true,
                version: Some(VERSION.to_owned()),
                detail: Some(format!(
                    "in-process engine (data {})",
                    engine.data_dir().display()
                )),
            }));
        });
    }
}

fn remap_index(event: &mut ExecutionEvent, index_of: &[usize]) {
    match event {
        ExecutionEvent::ItemStarted { index }
        | ExecutionEvent::ItemProgress { index, .. }
        | ExecutionEvent::ItemFinished { index, .. } => {
            if let Some(&i) = index_of.get(*index) {
                *index = i;
            }
        }
        ExecutionEvent::Started { .. } | ExecutionEvent::Finished(_) => {}
    }
}

// ----- daemon -----

#[derive(Debug, Default)]
struct DaemonShared {
    /// The browsed path (changed by [`Backend::open_root`]).
    path: PathBuf,
    /// Root of the daemon tree containing the browse path.
    tree_root: Option<PathBuf>,
    /// Index remapping of the running execution (plan index -> UI index), if any.
    executing: Option<Vec<usize>>,
    /// See [`Backend::set_safe_after`].
    safe_after: Option<u64>,
}

/// Backend talking to the daemon.
pub struct DaemonBackend {
    options: ClientOptions,
    settings: Arc<Settings>,
    data_dir: PathBuf,
    handle: Handle,
    sink: Option<EventSink>,
    plans: Arc<Mutex<Plans>>,
    shared: Arc<Mutex<DaemonShared>>,
    dashboard: Arc<DashboardNudge>,
    one_filesystem: bool,
}

impl DaemonBackend {
    /// Creates a backend browsing `path` through the daemon reachable with `options`.
    #[must_use]
    pub fn new(
        options: ClientOptions,
        settings: Arc<Settings>,
        data_dir: PathBuf,
        handle: Handle,
        path: PathBuf,
    ) -> Self {
        Self {
            options,
            settings,
            data_dir,
            handle,
            sink: None,
            plans: Arc::new(Mutex::new(Plans::default())),
            shared: Arc::new(Mutex::new(DaemonShared {
                path,
                ..DaemonShared::default()
            })),
            dashboard: Arc::new(DashboardNudge::default()),
            one_filesystem: false,
        }
    }

    /// Keeps the dashboard to the browsed path's filesystem (`-x`).
    #[must_use]
    pub const fn with_one_filesystem(mut self, one_filesystem: bool) -> Self {
        self.one_filesystem = one_filesystem;
        self
    }

    fn sink(&self) -> EventSink {
        self.sink.clone().expect("Backend::start is called first")
    }

    /// Starts the dashboard refresher: summaries over the daemon's index roots plus the
    /// browsed path, re-fetched when [`Self::dashboard`] is nudged.
    fn spawn_dashboard(&self, sink: &EventSink) {
        let (options, shared) = (self.options.clone(), Arc::clone(&self.shared));
        let one_filesystem = self.one_filesystem;
        let fetch_sink = sink.clone();
        spawn_dashboard_refresher(
            &self.handle,
            Arc::clone(&self.dashboard),
            sink.clone(),
            move || {
                let (options, sink) = (options.clone(), fetch_sink.clone());
                let (path, safe_after_secs) = {
                    let shared = shared.lock();
                    (shared.path.clone(), shared.safe_after)
                };
                async move {
                    let summary = async {
                        let mut client = Client::connect(&options).await?;
                        match client
                            .request(Request::Dashboard {
                                roots: vec![path],
                                one_filesystem,
                                safe_after_secs,
                            })
                            .await?
                        {
                            Response::Dashboard(summary) => Ok(summary),
                            other => Err(anyhow::anyhow!("unexpected response {other:?}")),
                        }
                    };
                    match summary.await {
                        Ok(summary) => sink.send(BackendEvent::Dashboard(summary)),
                        Err(e) => sink.send(BackendEvent::Error(format!("dashboard: {e:#}"))),
                    };
                }
            },
        );
    }

    /// Runs `f` with a fresh client connection on the runtime, reporting errors to the UI.
    /// Loads the tree of the browsed path (scanning it first if the daemon has not indexed it)
    /// and sends it to the UI.
    fn load_tree(&self, what: &'static str) {
        let shared = Arc::clone(&self.shared);
        let path = shared.lock().path.clone();
        self.with_client(what, move |mut client, sink| async move {
            // A daemon that just started takes a minute to load and classify a large root.
            // Its last saved snapshot is on disk already: show that tree right away (reading
            // it takes a fraction of a second); classifications follow with the loaded one.
            if let Ok(Response::Snapshot(saved)) = client
                .request(Request::Scan {
                    root: path.clone(),
                    force: false,
                    wait: false,
                })
                .await
                && saved.path.is_file()
                && path.starts_with(&saved.root)
                && let Ok(tree) = load_snapshot(saved.clone(), path.clone()).await
            {
                let current = {
                    let mut shared = shared.lock();
                    let current = shared.path == path;
                    if current {
                        shared.tree_root.get_or_insert(saved.root);
                    }
                    current
                };
                if current {
                    sink.send(BackendEvent::Tree(tree));
                }
            }
            let snapshot = match client
                .request(Request::Scan {
                    root: path.clone(),
                    force: false,
                    wait: true,
                })
                .await?
            {
                Response::Snapshot(s) => s,
                other => anyhow::bail!("unexpected response {other:?}"),
            };
            {
                let mut shared = shared.lock();
                if shared.path != path {
                    // Another root was opened meanwhile.
                    return Ok(());
                }
                shared.tree_root = Some(snapshot.root.clone());
            }
            push_tree_and_classes(&mut client, &sink, snapshot, &path).await
        });
    }

    fn with_client<F, Fut>(&self, what: &'static str, f: F)
    where
        F: FnOnce(Client, EventSink) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send,
    {
        let options = self.options.clone();
        let sink = self.sink();
        self.handle.spawn(async move {
            let result = match Client::connect(&options).await {
                Ok(client) => f(client, sink.clone()).await,
                Err(e) => Err(e.into()),
            };
            if let Err(e) = result {
                sink.send(BackendEvent::Error(format!("{what}: {e:#}")));
            }
        });
    }
}

async fn load_snapshot(snapshot: SnapshotRef, path: PathBuf) -> anyhow::Result<Arc<Tree>> {
    tokio::task::spawn_blocking(move || {
        let tree = bclean_index::snapshot::read(&snapshot.path, Some(&snapshot.root))?.tree;
        let node = tree
            .find(&path)
            .ok_or_else(|| anyhow::anyhow!("{} is not in the daemon's tree", path.display()))?;
        Ok(Arc::new(if node == NodeId::ROOT {
            tree
        } else {
            tree.extract(node)
        }))
    })
    .await?
}

/// After a reload that took `T`, the next one waits `T × RELOAD_IDLE_FACTOR`, so reloading
/// (the daemon saving the snapshot, then this process reading it) takes at most a sixth of
/// the time.
const RELOAD_IDLE_FACTOR: u32 = 5;

/// Reloads the browsed tree after each `TREE_UPDATED`, latest snapshot first and only.
///
/// Reloading reads the whole snapshot (hundreds of megabytes for `/`) and every
/// classification. Handled inline, one per event, a root that changes every second fell
/// further behind with every reload while the queued events kept the UI busy and
/// unresponsive. Here updates arriving during a reload or its pause replace each other.
async fn reload_trees(
    mut updates: tokio::sync::watch::Receiver<Option<SnapshotRef>>,
    options: ClientOptions,
    sink: EventSink,
    shared: Arc<Mutex<DaemonShared>>,
) {
    while updates.changed().await.is_ok() {
        if sink.is_closed() {
            break;
        }
        let Some(snapshot) = updates.borrow_and_update().clone() else {
            continue;
        };
        let path = {
            let shared = shared.lock();
            if shared.tree_root.as_ref() != Some(&snapshot.root) {
                // Another root was opened meanwhile.
                continue;
            }
            shared.path.clone()
        };
        let started = Instant::now();
        let result = async {
            let mut client = Client::connect(&options).await?;
            // `TREE_UPDATED` does not save the snapshot; asking for it does.
            let snapshot = match client
                .request(Request::Snapshot {
                    root: snapshot.root.clone(),
                })
                .await?
            {
                Response::Snapshot(saved) => saved,
                _ => snapshot,
            };
            push_tree_and_classes(&mut client, &sink, snapshot, &path).await
        }
        .await;
        if let Err(e) = result {
            sink.send(BackendEvent::Error(format!("reload: {e:#}")));
        }
        tokio::time::sleep(started.elapsed() * RELOAD_IDLE_FACTOR).await;
    }
}

/// Sends the snapshot's tree (or the subtree at `path`) with its classifications, indexed
/// off the UI thread.
async fn push_tree_and_classes(
    client: &mut Client,
    sink: &EventSink,
    snapshot: SnapshotRef,
    path: &Path,
) -> anyhow::Result<()> {
    let (tree, response) = tokio::join!(
        load_snapshot(snapshot, path.to_path_buf()),
        client.request(Request::Classifications {
            root: path.to_path_buf(),
        })
    );
    let tree = tree?;
    let Response::Classifications { items } = response? else {
        sink.send(BackendEvent::Tree(tree));
        return Ok(());
    };
    let event = tokio::task::spawn_blocking(move || {
        let items = items
            .into_iter()
            .map(|c| (c.path, c.classification))
            .collect();
        let classes = ClassStore::build(&tree, items);
        BackendEvent::Reloaded { tree, classes }
    })
    .await?;
    sink.send(event);
    Ok(())
}

impl Backend for DaemonBackend {
    fn start(&mut self, sink: EventSink) {
        self.sink = Some(sink.clone());
        let shared = Arc::clone(&self.shared);
        let options = self.options.clone();
        let dashboard = Arc::clone(&self.dashboard);
        self.spawn_dashboard(&sink);
        let (reload, updates) = tokio::sync::watch::channel(None);
        self.handle.spawn(reload_trees(
            updates,
            options.clone(),
            sink.clone(),
            Arc::clone(&shared),
        ));
        // Event subscription.
        let event_sink = sink;
        self.handle.spawn(async move {
            let started = Instant::now();
            let mut client = match Client::connect(&options).await {
                Ok(c) => c,
                Err(e) => {
                    event_sink.send(BackendEvent::Error(format!("daemon: {e}")));
                    return;
                }
            };
            let topics = vec![Topic::Scans, Topic::Volumes, Topic::Alerts, Topic::Actions];
            if client.request(Request::Subscribe { topics }).await.is_err() {
                return;
            }
            while let Ok(Some(event)) = client.next_event().await {
                if event_sink.is_closed() {
                    break;
                }
                if matches!(
                    event,
                    Event::TreeUpdated(_) | Event::Volumes { .. } | Event::Alert(_)
                ) {
                    dashboard.changed();
                }
                let (event_path, tree_root) = {
                    let shared = shared.lock();
                    (shared.path.clone(), shared.tree_root.clone())
                };
                match event {
                    Event::ScanProgress { root, progress }
                        if tree_root.as_ref() == Some(&root) || root == event_path =>
                    {
                        event_sink.send(BackendEvent::Progress(scan_progress(
                            &root, progress, started,
                        )));
                    }
                    Event::TreeUpdated(snapshot) if tree_root.as_ref() == Some(&snapshot.root) => {
                        reload.send_replace(Some(snapshot));
                    }
                    Event::Volumes { volumes } => {
                        event_sink.send(BackendEvent::Volumes(volumes));
                    }
                    Event::ActionProgress { value } => {
                        let index_of = shared.lock().executing.clone();
                        if let (Some(index_of), Ok(p)) =
                            (index_of, serde_json::from_value::<ActionProgress>(value))
                            && let Some(mut ev) = execution_event(&p)
                        {
                            remap_index(&mut ev, &index_of);
                            event_sink.send(BackendEvent::Execution(ev));
                        }
                    }
                    Event::Alert(_) | Event::ScanProgress { .. } | Event::TreeUpdated(_) => {}
                }
            }
            event_sink.send(BackendEvent::Status(BackendStatus {
                mode: BackendMode::Daemon,
                connected: false,
                version: None,
                detail: Some("daemon connection closed".to_owned()),
            }));
        });
        self.load_tree("initial scan");
    }

    fn open_root(&mut self, path: PathBuf) {
        {
            let mut shared = self.shared.lock();
            shared.path = path;
            shared.tree_root = None;
        }
        self.load_tree("open");
    }

    fn expand(&mut self, path: PathBuf) {
        self.with_client("expand", move |mut client, sink| async move {
            // The reply carries the expanded directory on its own, so it is grafted right away;
            // the root's TREE_UPDATED reload that follows only keeps the rest in sync.
            if let Response::Expanded { subtree } = client
                .request(Request::Rescan {
                    path: path.clone(),
                    expand: true,
                })
                .await?
            {
                let file = subtree.path.clone();
                let tree = tokio::task::spawn_blocking(move || {
                    let tree = bclean_index::snapshot::read(&file, None).map(|s| s.tree);
                    let _ = std::fs::remove_file(&file);
                    tree
                })
                .await??;
                sink.send(BackendEvent::Expanded {
                    path,
                    subtree: Arc::new(tree),
                });
            }
            Ok(())
        });
    }

    fn rescan(&mut self, path: PathBuf) {
        let root = self.shared.lock().path.clone();
        self.with_client("rescan", move |mut client, _sink| async move {
            let request = if path == root {
                Request::Scan {
                    root,
                    force: true,
                    wait: true,
                }
            } else {
                Request::Rescan {
                    path,
                    expand: false,
                }
            };
            client.request(request).await?;
            Ok(())
        });
    }

    fn build_plan(&mut self, request: PlanRequest) {
        let plans = Arc::clone(&self.plans);
        let settings = Arc::clone(&self.settings);
        let data_dir = self.data_dir.clone();
        let (path, one_filesystem) = (self.shared.lock().path.clone(), self.one_filesystem);
        self.with_client("plan", move |mut client, sink| async move {
            let paths = match &request.safe {
                Some(safe) => match client
                    .request(Request::SafePaths {
                        roots: vec![path],
                        one_filesystem,
                        safe_after_secs: safe.safe_after,
                    })
                    .await?
                {
                    Response::Paths { paths } => safe.filter(paths),
                    other => anyhow::bail!("unexpected response {other:?}"),
                },
                None => request.paths.clone(),
            };
            // An empty plan request means "select by policy" to the daemon.
            let mut plan: Plan = if paths.is_empty() {
                Plan::from_candidates(&[])
            } else {
                match client.request(Request::Plan { paths }).await? {
                    Response::Plan { plan } => serde_json::from_value(plan)?,
                    other => anyhow::bail!("unexpected response {other:?}"),
                }
            };
            apply_override(&mut plan, &request.action);
            let checked = plan.clone();
            let blocked = tokio::task::spawn_blocking(move || {
                bclean_engine::preflight_plan(&settings, &data_dir, &checked)
            })
            .await??;
            let id = {
                let mut p = plans.lock();
                p.next_id += 1;
                let id = p.next_id;
                p.by_id.insert(id, plan.clone());
                id
            };
            sink.send(BackendEvent::Plan(to_clean_plan(
                id,
                request.request_id,
                &plan,
                &blocked,
            )));
            Ok(())
        });
    }

    fn execute_plan(&mut self, plan: CleanPlan, dry_run: bool) {
        let Some(mut actions_plan) = self.plans.lock().by_id.get(&plan.id).cloned() else {
            self.sink()
                .send(BackendEvent::Error(format!("unknown plan {}", plan.id)));
            return;
        };
        let index_of = filter_plan_for_execution(&mut actions_plan, &plan);
        let shared = Arc::clone(&self.shared);
        self.with_client("clean", move |mut client, sink| async move {
            let started = Instant::now();
            shared.lock().executing = Some(index_of);
            sink.send(BackendEvent::Execution(ExecutionEvent::Started {
                plan_id: plan.id,
            }));
            let response = client
                .request(Request::Execute {
                    plan: serde_json::to_value(&actions_plan)?,
                    dry_run,
                })
                .await;
            // Give in-flight progress events a moment to arrive before finishing.
            tokio::time::sleep(Duration::from_millis(100)).await;
            shared.lock().executing = None;
            let report: ExecutionReport = match response? {
                Response::Actions { value } => serde_json::from_value(value)?,
                other => anyhow::bail!("unexpected response {other:?}"),
            };
            sink.send(BackendEvent::Execution(ExecutionEvent::Finished(
                clean_report(
                    plan.id,
                    &report,
                    started.elapsed(),
                    Some("daemon journal".to_owned()),
                ),
            )));
            Ok(())
        });
    }

    fn set_safe_after(&mut self, secs: Option<u64>) {
        self.shared.lock().safe_after = secs;
    }

    fn request_statuses(&mut self, under: PathBuf) {
        let (path, safe_after) = {
            let shared = self.shared.lock();
            (shared.path.clone(), shared.safe_after)
        };
        let one_filesystem = self.one_filesystem;
        self.with_client("statuses", move |mut client, sink| async move {
            match client
                .request(Request::Statuses {
                    roots: vec![path],
                    one_filesystem,
                    safe_after_secs: safe_after,
                    under: Some(under.clone()),
                })
                .await?
            {
                Response::Items { items } => {
                    sink.send(BackendEvent::Statuses {
                        under,
                        safe_after,
                        items,
                    });
                    Ok(())
                }
                other => anyhow::bail!("unexpected response {other:?}"),
            }
        });
    }

    fn request_history(&mut self, paths: Vec<PathBuf>, since: i64) {
        self.with_client("history", move |mut client, sink| async move {
            match client
                .request(Request::SizeHistory { paths, since })
                .await?
            {
                Response::SizeHistory(history) => {
                    sink.send(BackendEvent::History(history));
                    Ok(())
                }
                other => anyhow::bail!("unexpected response {other:?}"),
            }
        });
    }

    fn refresh_dashboard(&mut self) {
        self.dashboard.now();
        self.with_client("dashboard", |mut client, sink| async move {
            if let Response::Volumes { volumes } = client.request(Request::Volumes).await? {
                sink.send(BackendEvent::Volumes(volumes));
            }
            if let Response::Alerts { alerts } = client.request(Request::Alerts).await? {
                sink.send(BackendEvent::Alerts(alerts));
            }
            if let Response::Status(status) = client.request(Request::Status).await? {
                sink.send(BackendEvent::Status(BackendStatus {
                    mode: BackendMode::Daemon,
                    connected: true,
                    version: Some(status.version),
                    detail: Some(format!(
                        "daemon pid {}, {} root(s), {} active alert(s)",
                        status.pid,
                        status.roots.len(),
                        status.active_alerts
                    )),
                }));
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bclean_model::ActionSpec;

    fn actions_item(id: u64, path: &str) -> bclean_actions::PlanItem {
        bclean_actions::PlanItem {
            id,
            path: PathBuf::from(path),
            kind: None,
            size: 100,
            action: ActionSpec::Trash,
            rule_id: None,
            category: None,
            reason: "test".to_owned(),
            entries: None,
        }
    }

    fn tui_item(path: &str, blocked: Option<&str>) -> bclean_tui::PlanItem {
        bclean_tui::PlanItem {
            path: PathBuf::from(path),
            action: ActionSpec::Trash,
            estimated_bytes: 100,
            blocked: blocked.map(str::to_owned),
            note: None,
        }
    }

    #[test]
    fn filter_plan_drops_deselected_and_blocked_items() {
        let mut actions_plan = Plan {
            items: vec![
                actions_item(0, "/tmp/keep-a"),
                actions_item(1, "/tmp/deselected"),
                actions_item(2, "/tmp/blocked"),
                actions_item(3, "/tmp/keep-b"),
            ],
            ..Plan::default()
        };
        // Simulate TUI removing `/tmp/deselected` via `included()` while `/tmp/blocked`
        // remains in `plan.items` marked as blocked.
        let clean_plan = CleanPlan {
            id: 1,
            request_id: 1,
            items: vec![
                tui_item("/tmp/keep-a", None),
                tui_item("/tmp/blocked", Some("in use")),
                tui_item("/tmp/keep-b", None),
            ],
        };

        let index_of = filter_plan_for_execution(&mut actions_plan, &clean_plan);

        let kept: Vec<&Path> = actions_plan
            .items
            .iter()
            .map(|i| i.path.as_path())
            .collect();
        assert_eq!(
            kept,
            vec![Path::new("/tmp/keep-a"), Path::new("/tmp/keep-b")]
        );
        assert_eq!(index_of, vec![0, 2]);
    }
}
