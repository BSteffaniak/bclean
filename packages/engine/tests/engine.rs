//! Engine integration tests: scan + classify, incremental grafting, expansion, policies.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bclean_config::{Expander, LoadOptions};
use bclean_engine::{Engine, EngineOptions};
use bclean_tree::NodeFlags;

fn write(path: &Path, bytes: usize) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, vec![1_u8; bytes]).unwrap();
}

const NO_TEMP_RULES: &str = "
[rules.macos_user_temp]
enabled = false
[rules.unix_temp]
enabled = false
[rules.windows_temp]
enabled = false
";

async fn setup(config: &str) -> (tempfile::TempDir, PathBuf, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let home = base.join("home");
    let root = base.join("root");
    write(&root.join("app/Cargo.toml"), 10);
    write(&root.join("app/target/debug/bin"), 40_000);
    write(&root.join("web/package.json"), 2);
    write(&root.join("web/node_modules/a/index.js"), 10_000);
    write(&home.join(".config/bclean/config.toml"), 0);
    // The fixture lives in a temporary directory, which the temp rules would claim whole.
    let config = format!("{NO_TEMP_RULES}\n{config}");
    std::fs::write(home.join(".config/bclean/config.toml"), config).unwrap();
    let expander = Expander::new(Some(home.clone()), BTreeMap::new());
    let engine = Engine::open(EngineOptions {
        load: LoadOptions::new(root.clone(), expander),
        data_dir: Some(home.join("data")),
        one_filesystem: true,
    })
    .await
    .unwrap();
    (dir, root, engine)
}

#[tokio::test(flavor = "multi_thread")]
async fn scan_classify_and_incremental_updates() {
    let (_dir, root, engine) = setup("").await;
    let report = engine.scan(&root).await.unwrap();
    assert_eq!(report.snapshot.generation, 1);
    assert!(report.snapshot.path.exists());
    let tree = engine.tree(&root).unwrap();
    let nm = tree.find(&root.join("web/node_modules")).unwrap();
    assert!(tree.flags(nm).contains(NodeFlags::SUMMARIZED));
    assert_eq!(engine.classifications_under(&root).len(), 2);

    // A new Rust project appears: rescan its parent and graft.
    write(&root.join("lib/Cargo.toml"), 10);
    write(&root.join("lib/target/x"), 20_000);
    engine.apply_dirty(vec![root.join("lib")]).await.unwrap();
    let classes = engine.classifications_under(&root);
    assert!(
        classes.iter().any(|c| c.path == root.join("lib/target")),
        "{classes:?}"
    );
    assert_eq!(engine.snapshot_ref(&root).unwrap().generation, 2);

    // Growth inside a summarized directory re-summarizes it (still no children).
    let before = engine.tree(&root).unwrap().info(nm).total_allocated;
    write(&root.join("web/node_modules/b/big.js"), 100_000);
    engine
        .apply_dirty(vec![root.join("web/node_modules/b")])
        .await
        .unwrap();
    let tree = engine.tree(&root).unwrap();
    let nm = tree.find(&root.join("web/node_modules")).unwrap();
    assert!(tree.flags(nm).contains(NodeFlags::SUMMARIZED));
    assert!(tree.info(nm).total_allocated > before);
    let class = engine
        .classifications_under(&root.join("web/node_modules"))
        .pop()
        .unwrap();
    assert!(class.classification.size > before);

    // Expansion materializes it.
    let (_, subtree) = engine
        .rescan(&root.join("web/node_modules"), true)
        .await
        .unwrap();
    assert!(subtree.is_some());
    let tree = engine.tree(&root).unwrap();
    assert!(tree.find(&root.join("web/node_modules/b/big.js")).is_some());

    // Deletion is reflected.
    std::fs::remove_dir_all(root.join("lib")).unwrap();
    engine.apply_dirty(vec![root.join("lib")]).await.unwrap();
    assert!(
        engine
            .tree(&root)
            .unwrap()
            .find(&root.join("lib"))
            .is_none()
    );
    assert!(
        engine
            .classifications_under(&root)
            .iter()
            .all(|c| !c.path.starts_with(root.join("lib")))
    );

    // Snapshot round trip in a fresh engine.
    let fresh = engine.clone();
    let meta = fresh.load_snapshot(&root).await.unwrap();
    assert!(meta.is_some());

    // Rollups + history queries work.
    engine.record_rollups().await.unwrap();
    let growth = engine.top_growth(&root, 0, 10).await.unwrap();
    assert!(growth.is_empty(), "only one rollup so far");
}

#[tokio::test(flavor = "multi_thread")]
async fn shadow_policy_fires_plans_and_alerts() {
    let config = r#"
[policies.always]
trigger = { kind = "USED_ABOVE", volume = "*", threshold = "0%" }
mode = "SHADOW"
# The fixture's projects were just created, so their build output is fresh: ask for it.
select = { ephemeral = true, stale = false, auto_only = false, min_size = "1B" }
"#;
    let (_dir, root, engine) = setup(config).await;
    engine.scan(&root).await.unwrap();
    let mut volumes = engine.sample_volumes().await.unwrap();
    assert!(!volumes.is_empty());
    // Exercise multiple-volume alert keys even on single-volume CI hosts.
    let mut extra_volume = volumes[0].clone();
    extra_volume.mount_point = root.join("other-volume").to_string_lossy().into_owned();
    volumes.push(extra_volume);
    let outcomes = engine.evaluate_policies(&volumes).await.unwrap();
    assert!(!outcomes.is_empty());
    // One firing per volume; candidates are restricted to the firing's volume.
    let outcome = outcomes
        .iter()
        .find(|o| o.plan.as_ref().is_some_and(|p| !p.is_empty()))
        .unwrap_or_else(|| panic!("no plan with items: {outcomes:#?}"));
    let plan = outcome.plan.as_ref().unwrap();
    assert!(plan.shadow);
    assert!(!plan.items.is_empty());
    assert!(outcome.report.as_ref().unwrap().dry_run);
    assert!(root.join("app/target").exists(), "shadow never acts");
    let alerts = engine.alerts();
    let keys: std::collections::BTreeSet<_> = alerts.iter().map(|a| a.key.clone()).collect();
    assert!(
        keys.len() >= 2,
        "expected distinct alerts for multiple volumes: {alerts:?}"
    );
    let key = &alerts[0].key;
    let acknowledged = alerts.iter().filter(|a| &a.key == key).count();
    assert_eq!(engine.ack_alert(key), acknowledged);
    let remaining = engine.alerts();
    assert_eq!(remaining.len(), alerts.len() - acknowledged);
    assert!(remaining.iter().all(|a| &a.key != key));
    assert_eq!(engine.ack_alert(key), 0, "acknowledgement is idempotent");
    for key in keys.iter().filter(|other| *other != key) {
        assert!(engine.ack_alert(key) > 0);
    }
    assert!(engine.alerts().is_empty());
    assert_eq!(engine.status("t").policies, 1);
}

/// The daemon's CPU regression: a change directly in the root (a dotfile saved in `~`) used to
/// rescan the whole root. It must only re-list the root.
#[tokio::test(flavor = "multi_thread")]
async fn root_level_changes_never_rescan_unchanged_subtrees() {
    let (_dir, root, engine) = setup("").await;
    write(&root.join("old.txt"), 100);
    let report = engine.scan(&root).await.unwrap();
    let snapshot = report.snapshot.path.clone();
    let saved = std::fs::metadata(&snapshot).unwrap().modified().unwrap();
    // Bytes in files (directory entries' own sizes vary by filesystem).
    let file_bytes = |engine: &Engine| {
        let tree = engine.tree(&root).unwrap();
        tree.descendants(bclean_tree::NodeId::ROOT)
            .filter(|id| tree.kind(*id) != bclean_tree::EntryKind::Dir)
            .map(|id| tree.info(id).own_apparent)
            .sum::<u64>()
    };
    let before = file_bytes(&engine);

    // Unreported change deep inside an existing subtree: any subtree rescan would find it.
    write(&root.join("app/src/sentinel.rs"), 7);
    // Reported changes in the root itself.
    write(&root.join("new.txt"), 5_000);
    std::fs::remove_file(root.join("old.txt")).unwrap();
    engine.apply_dirty(vec![root.clone()]).await.unwrap();

    let tree = engine.tree(&root).unwrap();
    assert!(tree.find(&root.join("new.txt")).is_some());
    assert!(tree.find(&root.join("old.txt")).is_none());
    assert!(
        tree.find(&root.join("app/src/sentinel.rs")).is_none(),
        "the unchanged app/ subtree was rescanned"
    );
    assert_eq!(file_bytes(&engine), before + 5_000 - 100);
    assert_eq!(engine.snapshot_ref(&root).unwrap().generation, 2);

    // Incremental updates are saved later, not on every change.
    assert_eq!(
        std::fs::metadata(&snapshot).unwrap().modified().unwrap(),
        saved
    );
    engine
        .persist_unsaved(std::time::Duration::from_secs(3600))
        .await
        .unwrap();
    assert_eq!(
        std::fs::metadata(&snapshot).unwrap().modified().unwrap(),
        saved
    );
    engine.persist_all().await.unwrap();
    assert_ne!(
        std::fs::metadata(&snapshot).unwrap().modified().unwrap(),
        saved
    );

    // The deep change is picked up once its own directory is reported.
    engine
        .apply_dirty(vec![root.join("app/src")])
        .await
        .unwrap();
    let tree = engine.tree(&root).unwrap();
    assert!(tree.find(&root.join("app/src/sentinel.rs")).is_some());

    // A report with no actual change does not bump the generation.
    engine
        .apply_dirty(vec![root.join("app/src")])
        .await
        .unwrap();
    assert_eq!(engine.snapshot_ref(&root).unwrap().generation, 3);

    // Status counts the one full scan and every incremental refresh.
    let status = &engine.root_statuses()[0];
    assert_eq!((status.full_scans, status.refreshes), (1, 3));
}

/// Build output of a project still being worked on is never picked automatically: by default
/// only once the project has been idle for the rule's `stale.project_idle`.
#[tokio::test(flavor = "multi_thread")]
async fn automatic_cleaning_skips_build_output_of_active_projects() {
    let (_dir, root, engine) = setup("").await;
    // Above the default selection's 1 MiB minimum.
    write(&root.join("app/target/debug/deps/libbig.rlib"), 2 << 20);
    engine.scan(&root).await.unwrap();
    let target = root.join("app/target");
    let class = engine
        .classifications_under(&root)
        .into_iter()
        .find(|c| c.path == target)
        .expect("app/target is classified")
        .classification;
    assert!(class.staleness.project_scoped && !class.staleness.stale);
    assert!(
        engine.plan_auto().items.iter().all(|i| i.path != target),
        "fresh build output is not planned automatically"
    );
    let summary = engine
        .dashboard(std::slice::from_ref(&root), false, None)
        .await
        .unwrap();
    assert!(summary.reclaimable.active >= class.size);
    assert!(
        summary.reclaimable.recent >= class.size,
        "used recently, not in use"
    );
    assert!(!summary.reclaimable.safe_paths.contains(&target));
    let item = summary
        .top_items
        .iter()
        .find(|i| i.path == target)
        .expect("listed");
    assert_eq!(item.status, bclean_model::ItemStatus::Recent);
    // Every window's safe total comes with it: "any time" takes the target.
    let any_time = summary
        .reclaimable
        .windows
        .iter()
        .find(|w| w.safe_after_secs == Some(0))
        .expect("every window is listed");
    assert!(any_time.bytes >= class.size);

    // Asked for anything idle at all (and nothing works in the project), it is safe.
    let summary = engine
        .dashboard(
            std::slice::from_ref(&root),
            false,
            Some(std::time::Duration::ZERO),
        )
        .await
        .unwrap();
    assert_eq!(summary.safe_after_secs, Some(0));
    assert!(
        !summary.loading.iter().any(|r| root.starts_with(r)),
        "the loaded root is covered: {:?}",
        summary.loading
    );
    assert!(summary.reclaimable.safe_paths.contains(&target));
    // What "clean safe" asks for is exactly what the dashboard counts.
    let window = Some(std::time::Duration::ZERO);
    assert_eq!(
        engine
            .safe_paths(std::slice::from_ref(&root), false, window)
            .await,
        summary.reclaimable.safe_paths
    );
    assert!(
        engine
            .safe_paths(std::slice::from_ref(&root), false, None)
            .await
            .is_empty()
    );
    // Statuses judge every item the same way, under any directory.
    let statuses = engine
        .statuses(std::slice::from_ref(&root), false, window, Some(&root))
        .await;
    let listed = statuses.iter().find(|i| i.path == target).expect("listed");
    assert_eq!(listed.status, bclean_model::ItemStatus::Safe);
    assert!(statuses.windows(2).all(|w| w[0].size >= w[1].size));
    let elsewhere = root.join("no-such-dir");
    assert!(
        engine
            .statuses(std::slice::from_ref(&root), false, window, Some(&elsewhere))
            .await
            .is_empty()
    );
    // History answers one series per directory asked about, in order.
    let history = engine
        .size_history(std::slice::from_ref(&root), 0)
        .await
        .unwrap();
    assert_eq!(history.series.len(), 1);
    assert_eq!(history.series[0].path, root);
}

/// Inside a `[trim]` path, cleaning a Cargo `target/` keeps its release binaries; elsewhere
/// the rule's own action (`cargo clean`) applies.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn trim_paths_keep_release_binaries() {
    use bclean_model::ActionSpec;
    use std::os::unix::fs::PermissionsExt as _;
    let (_dir, root, engine) = setup("[trim]\npaths = [\"**/app\"]\n").await;
    let release = root.join("app/target/release");
    write(&release.join("app"), 1_000);
    std::fs::set_permissions(release.join("app"), std::fs::Permissions::from_mode(0o755)).unwrap();
    write(&release.join("deps/app-0123"), 5_000);
    write(&root.join("lib/Cargo.toml"), 10);
    write(&root.join("lib/target/release/lib"), 1_000);
    engine.scan(&root).await.unwrap();

    let plan = engine.plan_for_paths(&[root.join("app/target"), root.join("lib/target")]);
    let action = |path: &Path| {
        plan.items
            .iter()
            .find(|i| i.path == path)
            .map(|i| i.action.clone())
            .unwrap()
    };
    assert!(matches!(
        action(&root.join("app/target")),
        ActionSpec::Trim { .. }
    ));
    assert!(matches!(
        action(&root.join("lib/target")),
        ActionSpec::Command { .. }
    ));

    let mut trim_only = plan.clone();
    trim_only
        .items
        .retain(|i| i.path == root.join("app/target"));
    let report = engine
        .execute(trim_only, false, bclean_actions::CancelToken::new(), None)
        .await
        .unwrap();
    let result = &report.results[0];
    assert!(
        matches!(result.outcome, bclean_actions::ItemOutcome::Done),
        "{result:?}"
    );
    assert!(release.join("app").is_file(), "the release binary stays");
    assert!(!release.join("deps").exists());
    assert!(!root.join("app/target/debug").exists());
    assert!(
        result
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("release/app")
    );

    // Trimmed, it holds only what a trim keeps: nothing left to offer.
    let class = engine
        .classifications_under(&root)
        .into_iter()
        .find(|c| c.path == root.join("app/target"))
        .map(|c| c.classification);
    assert!(
        class
            .as_ref()
            .is_none_or(|c| c.size == 0 && !c.is_reclaimable()),
        "{class:?}"
    );
    assert!(
        engine
            .plan_auto()
            .items
            .iter()
            .all(|i| i.path != root.join("app/target")),
        "a trimmed target is not cleaned again"
    );
}

/// What Cargo did not put in `target/` (a dev database) is never cleaned with it: the folder
/// is trimmed around it, its size leaves it out, and a process running in it doesn't keep the
/// rest from being cleaned.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn foreign_content_in_build_output_is_kept() {
    use bclean_model::ActionSpec;
    let (_dir, root, engine) = setup("").await;
    let target = root.join("app/target");
    write(&target.join("dev-db/data/base/1"), 300_000);
    // A custom target layout (`target/nix/<hash>/debug`) is still Cargo's.
    write(&target.join("nix/abc-rust/debug/.fingerprint/x"), 10);
    write(&target.join("nix/abc-rust/debug/deps/libx.rlib"), 50_000);
    engine.scan(&root).await.unwrap();

    let class = engine
        .classifications_under(&root)
        .into_iter()
        .find(|c| c.path == target)
        .expect("app/target is classified")
        .classification;
    let ActionSpec::Trim { keep } = &class.action else {
        panic!("expected a trim around dev-db, got {:?}", class.action);
    };
    assert!(keep.iter().any(|k| k.glob == "dev-db/**"), "{keep:?}");
    assert!(!keep.iter().any(|k| k.glob.starts_with("nix")), "{keep:?}");
    assert!(
        class.size < 300_000,
        "dev-db is left out of the size: {}",
        class.size
    );

    let mut db = std::process::Command::new("sleep")
        .arg("5")
        .current_dir(target.join("dev-db/data"))
        .spawn()
        .unwrap();
    // The engine's first look at processes samples them now, so the new one is seen.
    let around_it = engine.running_inside(&target, &class.action);
    let all_of_it = engine.running_inside(&target, &ActionSpec::Delete);
    db.kill().ok();
    db.wait().ok();
    assert!(around_it.is_none(), "the trim keeps dev-db, where it runs");
    assert!(all_of_it.is_some(), "deleting all of target would hit it");

    let plan = engine.plan_for_paths(std::slice::from_ref(&target));
    let report = engine
        .execute(plan, false, bclean_actions::CancelToken::new(), None)
        .await
        .unwrap();
    assert!(
        matches!(report.results[0].outcome, bclean_actions::ItemOutcome::Done),
        "{:?}",
        report.results[0]
    );
    assert_eq!(
        std::fs::read(target.join("dev-db/data/base/1"))
            .unwrap()
            .len(),
        300_000
    );
    assert!(!target.join("nix").exists());
    assert!(!target.join("debug").exists());
}

/// Losing change history for a whole root over and over (dropped events under heavy load)
/// must not turn into back-to-back passes over the root, let alone full scans.
#[tokio::test(flavor = "multi_thread")]
async fn lost_history_reconciles_are_rate_limited() {
    let (_dir, root, engine) = setup("[monitor]\nrescan_budget_percent = 1\n").await;
    engine.scan(&root).await.unwrap();
    let lost = || bclean_watch::ChangeBatch {
        dirty: vec![root.clone()],
        must_full_rescan: true,
        cursor: None,
    };
    let status = || engine.root_statuses()[0].clone();

    engine.apply_batch(lost()).await.unwrap();
    assert_eq!(
        status().reconciles,
        1,
        "the first loss is reconciled right away"
    );
    for _ in 0..5 {
        engine.apply_batch(lost()).await.unwrap();
        engine.refresh_deferred().await.unwrap();
    }
    assert_eq!(
        status().reconciles,
        1,
        "later losses wait for the rescan budget"
    );

    // The queued losses run once, together, when the budget allows.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while status().reconciles == 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        engine.refresh_deferred().await.unwrap();
    }
    assert_eq!(status().reconciles, 2);
    assert_eq!(
        status().full_scans,
        1,
        "lost history never cost a full scan"
    );

    // Explicit rescans are never limited.
    engine.rescan(&root, false).await.unwrap();
    assert_eq!(status().full_scans, 2);
}

/// After lost history, a reconcile finds what changed by directory modification times and
/// re-lists only those directories: additions, removals, renames, and replacements anywhere
/// in the tree, without a full scan.
#[tokio::test(flavor = "multi_thread")]
async fn lost_history_is_reconciled_without_a_full_scan() {
    let (_dir, root, engine) = setup("").await;
    write(&root.join("docs/a/b/c/old.txt"), 1_000);
    write(&root.join("docs/gone/x.txt"), 2_000);
    write(&root.join("docs/moved/y.txt"), 3_000);
    write(&root.join("docs/swap/z.txt"), 4_000);
    write(&root.join("quiet/q.txt"), 5_000);
    engine.scan(&root).await.unwrap();

    write(&root.join("docs/a/b/c/new.txt"), 7_000);
    std::fs::remove_dir_all(root.join("docs/gone")).unwrap();
    std::fs::rename(root.join("docs/moved"), root.join("docs/a/moved")).unwrap();
    std::fs::remove_dir_all(root.join("docs/swap")).unwrap();
    write(&root.join("docs/swap"), 6_000);
    write(&root.join("fresh/deep/er/f.txt"), 8_000);
    engine
        .apply_batch(bclean_watch::ChangeBatch {
            dirty: vec![root.clone()],
            must_full_rescan: true,
            cursor: None,
        })
        .await
        .unwrap();

    let status = engine.root_statuses()[0].clone();
    assert_eq!((status.full_scans, status.reconciles), (1, 1));
    let tree = engine.tree(&root).unwrap();
    let size = |p: &str| {
        tree.find(&root.join(p))
            .map(|n| tree.info(n).total_apparent)
    };
    assert_eq!(size("docs/a/b/c/new.txt"), Some(7_000));
    assert_eq!(size("docs/a/b/c/old.txt"), Some(1_000));
    assert_eq!(size("docs/gone"), None);
    assert_eq!(size("docs/moved"), None);
    assert_eq!(size("docs/a/moved/y.txt"), Some(3_000));
    assert_eq!(
        tree.find(&root.join("docs/swap")).map(|n| tree.kind(n)),
        Some(bclean_tree::EntryKind::File)
    );
    assert_eq!(size("fresh/deep/er/f.txt"), Some(8_000));
    assert_eq!(size("quiet/q.txt"), Some(5_000));
    // Aggregates match a scan from scratch.
    let total = tree.info(bclean_tree::NodeId::ROOT).total_apparent;
    drop(tree);
    engine.rescan(&root, false).await.unwrap();
    let rescanned = engine.tree(&root).unwrap();
    assert_eq!(
        rescanned.info(bclean_tree::NodeId::ROOT).total_apparent,
        total
    );
}

/// Once a root's last complete scan is older than `monitor.full_rescan_interval`, lost
/// history is answered with a complete rescan, which also sees files rewritten in place.
#[tokio::test(flavor = "multi_thread")]
async fn lost_history_rescans_completely_once_the_last_full_scan_is_old() {
    let (_dir, root, engine) = setup("[monitor]\nfull_rescan_interval = 0\n").await;
    write(&root.join("docs/log.txt"), 1_000);
    engine.scan(&root).await.unwrap();
    // Rewritten in place: the directory's own entries (and time) may not change.
    write(&root.join("docs/log.txt"), 9_000);
    engine
        .apply_batch(bclean_watch::ChangeBatch {
            dirty: vec![root.clone()],
            must_full_rescan: true,
            cursor: None,
        })
        .await
        .unwrap();
    let status = engine.root_statuses()[0].clone();
    assert_eq!((status.full_scans, status.reconciles), (2, 0));
    let tree = engine.tree(&root).unwrap();
    let log = tree.find(&root.join("docs/log.txt")).unwrap();
    assert_eq!(tree.info(log).total_apparent, 9_000);
}

/// A loss whose rescan waits for the rescan budget must survive a restart: until it is
/// reconciled, snapshots keep the cursor from before the loss, so it is replayed.
#[tokio::test(flavor = "multi_thread")]
async fn snapshots_keep_the_cursor_from_before_unreconciled_losses() {
    let (dir, root, engine) = setup("[monitor]\nrescan_budget_percent = 1\n").await;
    engine.scan(&root).await.unwrap();
    let cursor = |event_id| bclean_watch::WatchCursor::FsEvents {
        event_id,
        volume_uuids: BTreeMap::new(),
    };
    let lost = |event_id| bclean_watch::ChangeBatch {
        dirty: vec![root.clone()],
        must_full_rescan: true,
        cursor: Some(cursor(event_id)),
    };
    // Read through a second engine: loading replaces the first one's in-memory state.
    let saved = || async {
        let home = std::fs::canonicalize(dir.path()).unwrap().join("home");
        let reader = Engine::open(EngineOptions {
            load: LoadOptions::new(
                root.clone(),
                Expander::new(Some(home.clone()), BTreeMap::new()),
            ),
            data_dir: Some(home.join("data")),
            one_filesystem: true,
        })
        .await
        .unwrap();
        let meta = reader.load_snapshot(&root).await.unwrap().unwrap();
        bclean_watch::WatchCursor::from_bytes(&meta.cursor.unwrap()).unwrap()
    };

    // Reconciled at once: the next save moves on to the loss's cursor.
    engine.apply_batch(lost(1)).await.unwrap();
    engine.persist_all().await.unwrap();
    assert_eq!(saved().await, cursor(1));

    // Deferred by the budget: later saves keep the cursor from before the loss.
    engine.apply_batch(lost(2)).await.unwrap();
    write(&root.join("app/new.rs"), 10);
    engine
        .apply_batch(bclean_watch::ChangeBatch {
            dirty: vec![root.join("app")],
            must_full_rescan: false,
            cursor: Some(cursor(3)),
        })
        .await
        .unwrap();
    engine.persist_all().await.unwrap();
    assert_eq!(saved().await, cursor(1));

    // Once the deferred reconcile ran, the current cursor is saved again.
    let reconciles = || engine.root_statuses()[0].reconciles;
    let before = reconciles();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while reconciles() == before && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        engine.refresh_deferred().await.unwrap();
    }
    engine.persist_all().await.unwrap();
    assert_eq!(saved().await, cursor(3));
}

/// A root nothing watches (one opened ad hoc, like `bclean /`) is shown from its snapshot at
/// once, then rescanned: the snapshot may be days old.
#[tokio::test(flavor = "multi_thread")]
async fn unwatched_roots_opened_from_snapshots_are_rescanned() {
    let (dir, root, engine) = setup("").await;
    engine.scan(&root).await.unwrap();
    std::fs::remove_dir_all(root.join("web")).unwrap();

    let home = std::fs::canonicalize(dir.path()).unwrap().join("home");
    let reopened = Engine::open(EngineOptions {
        load: LoadOptions::new(
            root.clone(),
            Expander::new(Some(home.clone()), BTreeMap::new()),
        ),
        data_dir: Some(home.join("data")),
        one_filesystem: true,
    })
    .await
    .unwrap();
    reopened.ensure_scanned(&root, false).await.unwrap();
    // The rescan races any check of the snapshot itself, so only its outcome is asserted.
    let has_web = || {
        reopened
            .tree(&root)
            .unwrap()
            .find(&root.join("web"))
            .is_some()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while has_web() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!has_web(), "the stale snapshot is replaced by a rescan");
}

/// Expanding a directory indexed by nested roots (`/` and `~`) must reach the outer root's
/// tree too: a client browsing `/` waits for that tree to change.
#[tokio::test(flavor = "multi_thread")]
async fn expand_updates_every_root_containing_the_path() {
    let (_dir, root, engine) = setup("").await;
    let inner = root.join("web");
    engine.scan(&root).await.unwrap();
    engine.scan(&inner).await.unwrap();
    let nm = inner.join("node_modules");
    let expanded = |r: &Path| {
        let tree = engine.tree(r).unwrap();
        let id = tree.find(&nm).unwrap();
        tree.has_children(id)
    };
    assert!(!expanded(&root) && !expanded(&inner));

    let mut events = engine.subscribe();
    let (snapshot, subtree) = engine.rescan(&nm, true).await.unwrap();
    assert_eq!(
        snapshot.root, inner,
        "the deepest root's result is returned"
    );
    assert!(subtree.is_some());
    assert!(expanded(&inner));
    // The outer root catches up in the background and announces it. (Copies of the earlier
    // scan of `inner` may announce it first.)
    let mut updated = Vec::new();
    while !(updated.contains(&inner) && updated.contains(&root) && expanded(&root)) {
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
            .await
            .expect("outer root never updated")
            .unwrap();
        if let bclean_protocol::Event::TreeUpdated(s) = event {
            updated.push(s.root);
        }
    }
    assert!(updated.contains(&inner), "{updated:?}");
    assert!(expanded(&root), "the outer root was not updated");
}

/// Changes inside nested roots (`~` inside `/`) reach every root holding them, so a client
/// browsing the outer root never sees (and offers to delete) entries that are gone.
#[tokio::test(flavor = "multi_thread")]
async fn changes_update_every_root_containing_them() {
    let (_dir, root, engine) = setup("").await;
    let inner = root.join("app");
    engine.scan(&root).await.unwrap();
    engine.scan(&inner).await.unwrap();
    let has = |r: &Path, p: &Path| engine.tree(r).unwrap().find(p).is_some();
    let generation = |r: &Path| engine.snapshot_ref(r).unwrap().generation;
    let outer_before = generation(&root);

    // A new build output appears inside the inner root.
    write(&inner.join("cache/blob"), 5_000);
    engine.apply_dirty(vec![inner.clone()]).await.unwrap();
    let blob = inner.join("cache/blob");
    assert!(has(&inner, &blob));
    assert!(has(&root, &blob), "the outer root missed a new entry");
    assert!(generation(&root) > outer_before);

    // A directory is deleted (as after a clean): both trees and classifications drop it.
    let target = inner.join("target");
    assert!(has(&root, &target) && has(&inner, &target));
    std::fs::remove_dir_all(&target).unwrap();
    engine.apply_dirty(vec![inner.clone()]).await.unwrap();
    assert!(!has(&inner, &target));
    assert!(
        !has(&root, &target),
        "the outer root still lists a deleted entry"
    );
    assert!(
        engine
            .classifications_under(&root)
            .iter()
            .all(|c| !c.path.starts_with(&target)),
        "a deleted entry is still classified"
    );
}

/// A rescan inside a nested root runs there once; outer roots copy the result (with its
/// classifications) instead of rescanning the same subtree themselves. Lost history is
/// reconciled by the deepest root covering it, and outer roots re-list the same directories.
#[tokio::test(flavor = "multi_thread")]
async fn nested_roots_share_rescans_and_reconciles() {
    // No rescan budget: every loss is reconciled at once.
    let (_dir, root, engine) = setup("[monitor]\nrescan_budget_percent = 100\n").await;
    let inner = root.join("web");
    write(&inner.join("lib/main.js"), 1_000);
    engine.scan(&root).await.unwrap();
    engine.scan(&inner).await.unwrap();
    let lost = |dir: PathBuf| bclean_watch::ChangeBatch {
        dirty: vec![dir],
        must_full_rescan: true,
        cursor: None,
    };
    let has = |r: &Path, p: &Path| engine.tree(r).unwrap().find(p).is_some();
    let wait_for_outer = |path: PathBuf| {
        let engine = engine.clone();
        let root = root.clone();
        async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while engine.tree(&root).unwrap().find(&path).is_none() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{} never reached the outer root",
                    path.display()
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    };
    let status = |r: &Path| {
        engine
            .root_statuses()
            .into_iter()
            .find(|s| s.root == r)
            .unwrap()
    };

    // A subtree of the nested root.
    let lib = inner.join("lib/index.js");
    write(&lib, 3_000);
    engine.rescan(&inner.join("lib"), false).await.unwrap();
    assert!(has(&inner, &lib));
    wait_for_outer(lib.clone()).await;
    assert_eq!(
        status(&root).full_scans,
        1,
        "the outer root was fully rescanned"
    );

    // The nested root as a whole (a full scan there).
    let cargo = inner.join("api/Cargo.toml");
    write(&cargo, 10);
    write(&inner.join("api/target/debug/app"), 30_000);
    engine.rescan(&inner, false).await.unwrap();
    let target = inner.join("api/target");
    wait_for_outer(target.clone()).await;
    assert!(
        engine
            .classifications_under(&root)
            .iter()
            .any(|c| c.path == target),
        "the copied classifications are missing"
    );
    assert_eq!(status(&inner).full_scans, 2);
    assert_eq!(
        status(&root).full_scans,
        1,
        "the outer root was fully rescanned"
    );
    let sizes = |r: &Path| {
        let tree = engine.tree(r).unwrap();
        tree.info(tree.find(&inner).unwrap()).total_allocated
    };
    assert_eq!(
        sizes(&root),
        sizes(&inner),
        "the copy differs from the original"
    );

    // History lost for the outer root as a whole: each root reconciles its own part (the
    // outer one skips the nested root), and both learn of every change.
    let in_inner = inner.join("lib/more/new.js");
    let in_outer = root.join("app/src/main.rs");
    write(&in_inner, 5_000);
    write(&in_outer, 6_000);
    engine.apply_batch(lost(root.clone())).await.unwrap();
    assert!(has(&inner, &in_inner));
    assert!(has(&root, &in_inner));
    assert!(has(&root, &in_outer));
    assert_eq!(
        (status(&root).reconciles, status(&inner).reconciles),
        (1, 1)
    );
    assert_eq!(
        (status(&root).full_scans, status(&inner).full_scans),
        (1, 2)
    );
    assert_eq!(sizes(&root), sizes(&inner), "the roots disagree");
}

/// The dashboard summarizes reclaimable data by kind, category, and project, counting nested
/// classifications once.
#[tokio::test(flavor = "multi_thread")]
async fn dashboard_summarizes_reclaimable_data() {
    let (_dir, root, engine) = setup("").await;
    engine.scan(&root).await.unwrap();
    let summary = engine
        .dashboard(std::slice::from_ref(&root), false, None)
        .await
        .unwrap();

    assert_eq!(summary.roots.len(), 1);
    assert_eq!(summary.roots[0].path, root);
    let reclaim = &summary.reclaimable;
    assert_eq!(reclaim.items, 2, "{summary:#?}");
    assert!(reclaim.total >= 50_000, "{reclaim:?}");
    assert!(reclaim.safe <= reclaim.total);
    assert_eq!(
        reclaim.ephemeral_stale + reclaim.ephemeral_fresh + reclaim.durable_stale,
        reclaim.total
    );

    let kinds: Vec<_> = summary.by_kind.iter().map(|b| b.kind).collect();
    assert!(
        kinds.contains(&Some(bclean_model::EphemeralKind::BuildArtifact)),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&Some(bclean_model::EphemeralKind::Dependencies)),
        "{kinds:?}"
    );
    assert_eq!(
        summary.by_kind.iter().map(|b| b.bytes).sum::<u64>(),
        reclaim.total
    );
    assert_eq!(
        summary.by_category.iter().map(|b| b.bytes).sum::<u64>(),
        reclaim.total
    );
    assert_eq!(summary.top_items.len(), 2);
    assert!(
        summary.top_items[0].size >= summary.top_items[1].size,
        "largest first"
    );
    assert_eq!(
        summary.projects.iter().map(|p| p.safe).sum::<u64>(),
        reclaim.safe,
        "each project's safe part adds up"
    );

    // Each item is attributed to the directory holding its project marker.
    let projects: Vec<_> = summary.projects.iter().map(|p| p.path.clone()).collect();
    assert!(projects.contains(&root.join("app")), "{projects:?}");
    assert!(projects.contains(&root.join("web")), "{projects:?}");
    let app = summary
        .projects
        .iter()
        .find(|p| p.path == root.join("app"))
        .unwrap();
    assert_eq!(app.entries, ["target"]);
}

/// bclean's own snapshot and database writes must never feed back into the index.
#[tokio::test(flavor = "multi_thread")]
async fn own_data_dir_churn_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let home = root.join("home");
    write(&root.join("project/file"), 10);
    let expander = Expander::new(Some(home.clone()), BTreeMap::new());
    let engine = Engine::open(EngineOptions {
        load: LoadOptions::new(root.clone(), expander),
        data_dir: Some(root.join("data")),
        one_filesystem: true,
    })
    .await
    .unwrap();
    engine.scan(&root).await.unwrap();
    let generation = engine.snapshot_ref(&root).unwrap().generation;
    write(&root.join("data/extra.bin"), 1_000);
    engine
        .apply_dirty(vec![root.join("data"), root.join("data/snapshots")])
        .await
        .unwrap();
    assert_eq!(engine.snapshot_ref(&root).unwrap().generation, generation);
}

/// Changes inside a summarized directory (a build writing to `target/`) re-measure it at most
/// once per `monitor.summary_refresh_interval`.
#[tokio::test(flavor = "multi_thread")]
async fn summarized_directories_are_remeasured_at_most_once_per_interval() {
    let (_dir, root, engine) = setup("[monitor]\nsummary_refresh_interval = \"1h\"\n").await;
    engine.scan(&root).await.unwrap();
    let nm_size = |engine: &Engine| {
        let tree = engine.tree(&root).unwrap();
        let nm = tree.find(&root.join("web/node_modules")).unwrap();
        tree.info(nm).total_allocated
    };
    let initial = nm_size(&engine);

    write(&root.join("web/node_modules/b/one.js"), 100_000);
    engine
        .apply_dirty(vec![root.join("web/node_modules/b")])
        .await
        .unwrap();
    let first = nm_size(&engine);
    assert!(first > initial);

    // Within the interval: postponed, even through the maintenance hook.
    write(&root.join("web/node_modules/b/two.js"), 100_000);
    engine
        .apply_dirty(vec![root.join("web/node_modules/b")])
        .await
        .unwrap();
    engine.refresh_deferred().await.unwrap();
    assert_eq!(nm_size(&engine), first);

    // An explicit rescan is never postponed.
    engine
        .rescan(&root.join("web/node_modules"), false)
        .await
        .unwrap();
    assert!(nm_size(&engine) > first);
}

/// A program built in its own project and run from there (a tool used all day) does not keep
/// the project's build output in use when cleaning keeps it, as a trim does; cleaning that
/// deletes it does count as in use.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn programs_run_from_kept_build_output_do_not_hold_their_project() {
    use bclean_model::{ActionSpec, KeepSpec};
    use std::os::unix::fs::PermissionsExt as _;
    let (_dir, root, engine) = setup("").await;
    let project = root.join("tool");
    write(&project.join("Cargo.toml"), 10);
    let release = project.join("target/release");
    std::fs::create_dir_all(&release).unwrap();
    let exe = release.join("tool");
    std::fs::copy("/usr/bin/yes", &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    // macOS kills copies of system binaries until they are signed again.
    #[cfg(target_os = "macos")]
    assert!(
        std::process::Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .arg(&exe)
            .status()
            .unwrap()
            .success()
    );
    // Busy, so it counts as doing something in the project.
    let mut tool = std::process::Command::new(&exe)
        .current_dir(&project)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let target = project.join("target");
    let trim = ActionSpec::Trim {
        keep: vec![KeepSpec {
            glob: "**/release/*".to_owned(),
            executable: true,
        }],
    };
    let trimmed = engine.in_use(&target, &trim);
    let deleted = engine.in_use(&target, &ActionSpec::Delete);
    tool.kill().ok();
    tool.wait().ok();
    assert!(trimmed.is_none(), "{trimmed:?}");
    assert!(
        deleted
            .as_deref()
            .is_some_and(|why| why.contains("runs from it")),
        "{deleted:?}"
    );
}
