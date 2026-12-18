//! Headless tests of the app state machine and rendering.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bclean_model::{ActionSpec, AlertEvent, DashboardSummary, Severity, VolumeStats};
use bclean_tree::{EntryKind, EntryMeta, NodeFlags, NodeId, Tree};
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};

use crate::listing::ClassStore;
use crate::listing::tests::{class, file, sample_tree};
use crate::{
    ActionOverride, App, BackendEvent, EventReceiver, EventSink, ExecutionEvent, Handled,
    InMemoryBackend, Lens, Modal, ScanProgress, TuiOptions, View, render_to_text,
};

type TestApp = App<InMemoryBackend>;

fn setup(backend: InMemoryBackend) -> (TestApp, EventReceiver) {
    let (sink, rx) = EventSink::channel();
    let mut app = App::new(backend, TuiOptions::default(), sink);
    app.viewport_rows = 10;
    let mut rx = rx;
    pump(&mut app, &mut rx);
    (app, rx)
}

fn pump(app: &mut TestApp, rx: &mut EventReceiver) {
    while let Some(event) = rx.try_recv() {
        app.apply(event);
    }
}

fn key(code: KeyCode) -> KeyStroke {
    KeyStroke::simple(code)
}

fn ch(c: char) -> KeyStroke {
    if c.is_ascii_uppercase() {
        KeyStroke {
            key: KeyCode::Char(c.to_ascii_lowercase()),
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        }
    } else {
        key(KeyCode::Char(c))
    }
}

fn shift_tab() -> KeyStroke {
    KeyStroke {
        key: KeyCode::Tab,
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::NONE
        },
    }
}

fn press(app: &mut TestApp, rx: &mut EventReceiver, strokes: &[KeyStroke]) {
    for stroke in strokes {
        app.handle_key(*stroke);
        pump(app, rx);
    }
}

fn selected_name(app: &mut TestApp) -> String {
    let id = app.selected().expect("selection");
    app.tree().unwrap().name(id).to_string_lossy().into_owned()
}

fn backend() -> InMemoryBackend {
    InMemoryBackend::new(sample_tree()).with_classifications([
        (PathBuf::from("/r/c/target"), class(true, true, 9.0, 500)),
        (PathBuf::from("/r/b"), class(false, true, 3.0, 300)),
    ])
}

#[test]
fn navigates_in_and_out() {
    let (mut app, mut rx) = setup(backend());
    assert_eq!(selected_name(&mut app), "c");
    press(&mut app, &mut rx, &[key(KeyCode::Down), key(KeyCode::Down)]);
    assert_eq!(selected_name(&mut app), "a");
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert_eq!(app.tree().unwrap().path(app.cwd()), Path::new("/r/a"));
    assert_eq!(selected_name(&mut app), "x");
    press(&mut app, &mut rx, &[ch('G')]);
    assert_eq!(selected_name(&mut app), "y");
    press(&mut app, &mut rx, &[key(KeyCode::Left)]);
    assert_eq!(app.cwd(), NodeId::ROOT);
    assert_eq!(
        selected_name(&mut app),
        "a",
        "returns to the directory we left"
    );
    press(&mut app, &mut rx, &[ch('g')]);
    assert_eq!(selected_name(&mut app), "c");
    // Can't go above the root; files don't open.
    press(
        &mut app,
        &mut rx,
        &[key(KeyCode::Backspace), ch('j'), key(KeyCode::Enter)],
    );
    assert_eq!(app.cwd(), NodeId::ROOT);
}

#[test]
fn sort_keys_keep_selection() {
    let (mut app, mut rx) = setup(backend());
    press(&mut app, &mut rx, &[key(KeyCode::Down)]); // b
    press(&mut app, &mut rx, &[ch('n')]);
    assert_eq!(selected_name(&mut app), "b");
    assert_eq!(app.rows.selected, 2, ".hidden, a, b");
    press(&mut app, &mut rx, &[ch('n')]);
    assert!(app.sort.reverse);
    press(&mut app, &mut rx, &[ch('.')]);
    assert!(!app.show_hidden);
}

#[test]
fn filter_typing() {
    let (mut app, mut rx) = setup(backend());
    press(&mut app, &mut rx, &[ch('/'), ch('a')]);
    assert!(app.filter_editing);
    assert_eq!(app.listing().len(), 1);
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert!(!app.filter_editing);
    assert_eq!(app.filter, "a");
    press(&mut app, &mut rx, &[key(KeyCode::Escape)]);
    assert_eq!(app.filter, "");
    assert_eq!(app.listing().len(), 4);
}

#[test]
fn lenses_flatten_and_jump() {
    let (mut app, mut rx) = setup(backend());
    app.set_lens(Lens::Reclaimable);
    assert_eq!(app.lens(), Lens::Reclaimable);
    assert_eq!(selected_name(&mut app), "target", "sorted by score");
    press(&mut app, &mut rx, &[key(KeyCode::Tab)]);
    assert_eq!(app.lens(), Lens::All, "tab skips the unavailable lens");
    press(&mut app, &mut rx, &[key(KeyCode::Tab)]);
    assert_eq!(app.listing().len(), 1);
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert_eq!(app.lens(), Lens::All);
    assert_eq!(app.tree().unwrap().path(app.cwd()), Path::new("/r/c"));
    assert_eq!(selected_name(&mut app), "target");
    app.set_lens(Lens::GrewSince);
    assert_eq!(app.lens(), Lens::All, "grew-since is a hook only");
    assert!(app.message.is_some());
}

#[test]
fn mark_plan_execute_report() {
    let (mut app, mut rx) = setup(backend());
    // Mark c and b (space moves down).
    press(
        &mut app,
        &mut rx,
        &[key(KeyCode::Space), key(KeyCode::Space)],
    );
    assert_eq!(app.marked().len(), 2);
    assert_eq!(app.marked_bytes(), 800);
    press(&mut app, &mut rx, &[ch('p')]);
    let Some(Modal::PlanPreview { plan, action, .. }) = app.modal().cloned() else {
        panic!("expected plan preview, got {:?}", app.modal());
    };
    assert_eq!(action, ActionOverride::RuleDefault);
    assert_eq!(plan.items.len(), 2);
    assert_eq!(plan.estimated_bytes(), 800);

    // Cycle the action override: rebuilds the plan.
    press(&mut app, &mut rx, &[ch('a')]);
    let Some(Modal::PlanPreview { action, .. }) = app.modal().cloned() else {
        panic!("expected plan preview");
    };
    assert_eq!(action, ActionOverride::Force(ActionSpec::Trash));

    press(&mut app, &mut rx, &[ch('y')]);
    let Some(Modal::Execution(exec)) = app.modal().cloned() else {
        panic!("expected execution");
    };
    let report = exec.report.expect("report");
    assert_eq!(report.done, 2);
    assert_eq!(report.estimated_bytes, 800);
    assert_eq!(report.measured_freed_bytes, Some(800));
    // Items were removed locally and unmarked.
    let tree = app.tree().unwrap();
    assert!(tree.find(Path::new("/r/b")).is_none());
    assert!(tree.find(Path::new("/r/c")).is_none());
    assert!(app.marked().is_empty());
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert!(app.modal().is_none());
    assert_eq!(app.listing().len(), 2);
}

#[test]
fn execution_shows_progress_inside_a_large_item() {
    let backend = backend().with_item_delay(std::time::Duration::from_secs(30));
    let (mut app, mut rx) = setup(backend);
    // Mark c (500 B) and clean it.
    press(&mut app, &mut rx, &[key(KeyCode::Space), ch('p'), ch('y')]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !matches!(app.modal(), Some(Modal::Execution(exec)) if exec.current == Some(0)) {
        assert!(std::time::Instant::now() < deadline, "item never started");
        std::thread::sleep(std::time::Duration::from_millis(5));
        pump(&mut app, &mut rx);
    }
    app.apply(BackendEvent::Execution(ExecutionEvent::ItemProgress {
        index: 0,
        removed: 2,
        entries: Some(4),
    }));
    let Some(Modal::Execution(exec)) = app.modal().cloned() else {
        panic!("expected execution");
    };
    assert_eq!(exec.done_estimated_bytes(), 250);
    let text = render_to_text(&mut app, 120, 30).join("\n");
    assert!(text.contains("250 B / 500 B · 0/1 items"), "{text}");
    assert!(text.contains("2 of 4 entries"), "{text}");
}

#[test]
fn dry_run_changes_nothing() {
    let (mut app, mut rx) = setup(backend());
    press(&mut app, &mut rx, &[ch('p'), ch('t')]);
    let Some(Modal::Execution(exec)) = app.modal().cloned() else {
        panic!("expected execution");
    };
    assert!(exec.dry_run);
    assert_eq!(exec.report.unwrap().measured_freed_bytes, None);
    assert!(app.tree().unwrap().find(Path::new("/r/c")).is_some());
}

#[test]
fn delete_goes_through_plan_and_cancel_works() {
    let (mut app, mut rx) = setup(backend());
    press(&mut app, &mut rx, &[ch('d')]);
    let Some(Modal::PlanPreview { plan, action, .. }) = app.modal().cloned() else {
        panic!("expected plan preview");
    };
    assert_eq!(action, ActionOverride::Force(ActionSpec::Delete));
    assert_eq!(plan.items[0].path, PathBuf::from("/r/c"));
    assert_eq!(plan.items[0].action, ActionSpec::Delete);
    press(&mut app, &mut rx, &[key(KeyCode::Escape)]);
    assert!(app.modal().is_none());
    assert!(app.tree().unwrap().find(Path::new("/r/c")).is_some());
}

#[test]
fn stale_plan_answers_are_ignored() {
    let (sink, mut rx) = EventSink::channel();
    // A backend that never answers by itself: drop its events.
    let mut app = App::new(
        InMemoryBackend::new(sample_tree()),
        TuiOptions::default(),
        sink,
    );
    pump(&mut app, &mut rx);
    app.handle_key(ch('p'));
    let mut events = Vec::new();
    while let Some(e) = rx.try_recv() {
        events.push(e);
    }
    let Some(BackendEvent::Plan(mut plan)) = events.pop() else {
        panic!("expected a plan event");
    };
    plan.request_id += 100;
    app.apply(BackendEvent::Plan(plan));
    assert!(matches!(app.modal(), Some(Modal::PlanPending { .. })));
    assert_eq!(app.handle_key(key(KeyCode::Escape)), Handled::Redraw);
    assert!(app.modal().is_none());
}

#[test]
fn expands_summarized_directories() {
    let mut tree = sample_tree();
    let mut meta =
        EntryMeta::new(EntryKind::Dir, 1_000, 1_000, 0).with_flags(NodeFlags::SUMMARIZED);
    meta.items = 3;
    tree.add_child(NodeId::ROOT, OsStr::new("node_modules"), meta);
    let mut sub = Tree::new("/r/node_modules", EntryMeta::dir());
    sub.add_child_raw(NodeId::ROOT, OsStr::new("left-pad"), file(600, 1));
    sub.add_child_raw(NodeId::ROOT, OsStr::new("lodash"), file(400, 1));
    sub.recompute_aggregates();
    let backend = InMemoryBackend::new(tree).with_subtree(PathBuf::from("/r/node_modules"), sub);
    let (mut app, mut rx) = setup(backend);
    assert_eq!(selected_name(&mut app), "node_modules");
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert!(
        app.backend()
            .log
            .iter()
            .any(|l| l == "expand /r/node_modules")
    );
    let tree = app.tree().unwrap();
    assert_eq!(tree.path(app.cwd()), Path::new("/r/node_modules"));
    assert_eq!(app.listing().len(), 2);
    assert_eq!(selected_name(&mut app), "left-pad");
    assert_eq!(
        app.tree()
            .unwrap()
            .size(NodeId::ROOT, bclean_tree::SizeMode::Allocated),
        1_960
    );
}

/// A tree with another drive mounted at `/r/usb`, plus that drive's own tree.
fn drive_backend() -> InMemoryBackend {
    let mut tree = sample_tree();
    tree.add_child(
        NodeId::ROOT,
        OsStr::new("usb"),
        EntryMeta::new(EntryKind::Dir, 0, 0, 0).with_flags(NodeFlags::OTHER_FS),
    );
    let mut usb = Tree::new("/r/usb", EntryMeta::dir());
    usb.add_child_raw(NodeId::ROOT, OsStr::new("photos"), file(5_000, 1));
    usb.add_child_raw(NodeId::ROOT, OsStr::new("music"), file(3_000, 1));
    usb.recompute_aggregates();
    InMemoryBackend::new(tree).with_root(usb)
}

fn select(app: &mut TestApp, rx: &mut EventReceiver, name: &str) {
    press(app, rx, &[ch('g')]);
    for _ in 0..app.listing().len() {
        if selected_name(app) == name {
            return;
        }
        press(app, rx, &[ch('j')]);
    }
    panic!("{name} not listed");
}

#[test]
fn mount_points_open_their_drive_and_go_back() {
    let (mut app, mut rx) = setup(drive_backend());
    select(&mut app, &mut rx, "usb");
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert!(app.backend().log.iter().any(|l| l == "open root /r/usb"));
    let tree = app.tree().unwrap();
    assert_eq!(tree.root_path(), Path::new("/r/usb"));
    assert_eq!(app.cwd(), NodeId::ROOT);
    assert_eq!(app.listing().len(), 2);
    // Up from the drive's top returns to the parent tree with the mount point selected.
    press(&mut app, &mut rx, &[key(KeyCode::Left)]);
    assert_eq!(app.tree().unwrap().root_path(), Path::new("/r"));
    assert_eq!(app.cwd(), NodeId::ROOT);
    assert_eq!(selected_name(&mut app), "usb");
    // Further up stays put.
    press(&mut app, &mut rx, &[key(KeyCode::Left)]);
    assert_eq!(app.tree().unwrap().root_path(), Path::new("/r"));
}

#[test]
fn one_filesystem_keeps_mount_points_closed() {
    let (sink, mut rx) = EventSink::channel();
    let options = TuiOptions {
        one_filesystem: true,
        ..TuiOptions::default()
    };
    let mut app = App::new(drive_backend(), options, sink);
    app.viewport_rows = 10;
    pump(&mut app, &mut rx);
    select(&mut app, &mut rx, "usb");
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert!(!app.backend().log.iter().any(|l| l.starts_with("open root")));
    assert_eq!(app.tree().unwrap().root_path(), Path::new("/r"));
}

/// The daemon backend reports a finished expansion only by publishing the updated tree.
#[test]
fn expansion_completes_from_a_tree_update() {
    let summarized = || {
        let mut meta =
            EntryMeta::new(EntryKind::Dir, 1_000, 1_000, 0).with_flags(NodeFlags::SUMMARIZED);
        meta.items = 3;
        meta
    };
    let mut tree = sample_tree();
    tree.add_child(NodeId::ROOT, OsStr::new("node_modules"), summarized());
    let (mut app, mut rx) = setup(InMemoryBackend::new(tree));
    assert_eq!(selected_name(&mut app), "node_modules");
    app.handle_key(key(KeyCode::Enter));
    // Drop the in-memory backend's reply (an error: it has no subtree for this path).
    while rx.try_recv().is_some() {}
    let text = render_to_text(&mut app, 120, 14).join("\n");
    assert!(text.contains("expanding"), "{text}");

    // An unrelated update leaves the expansion pending.
    let mut unrelated = sample_tree();
    unrelated.add_child(NodeId::ROOT, OsStr::new("node_modules"), summarized());
    app.apply(BackendEvent::Tree(Arc::new(unrelated)));
    assert_eq!(app.tree().unwrap().path(app.cwd()), Path::new("/r"));

    // The daemon publishes the root's tree with node_modules materialized.
    let mut expanded = sample_tree();
    let nm = expanded.add_child_raw(NodeId::ROOT, OsStr::new("node_modules"), EntryMeta::dir());
    expanded.add_child_raw(nm, OsStr::new("left-pad"), file(600, 1));
    expanded.recompute_aggregates();
    app.apply(BackendEvent::Tree(Arc::new(expanded)));
    assert_eq!(
        app.tree().unwrap().path(app.cwd()),
        Path::new("/r/node_modules")
    );
    assert_eq!(selected_name(&mut app), "left-pad");
    let text = render_to_text(&mut app, 120, 14).join("\n");
    assert!(!text.contains("expanding"), "{text}");
}

#[test]
fn new_trees_keep_position_and_defer_during_modals() {
    let (mut app, mut rx) = setup(backend());
    press(
        &mut app,
        &mut rx,
        &[ch('j'), ch('j'), key(KeyCode::Enter), ch('j')],
    );
    assert_eq!(selected_name(&mut app), "y");
    let mut fresh = sample_tree();
    let a = fresh.find(Path::new("/r/a")).unwrap();
    fresh.add_child(a, OsStr::new("z"), file(1, 1));
    app.apply(BackendEvent::Tree(Arc::new(fresh.clone())));
    assert_eq!(app.tree().unwrap().path(app.cwd()), Path::new("/r/a"));
    assert_eq!(selected_name(&mut app), "y");
    assert_eq!(app.listing().len(), 3);
    // Classifications survive the swap (re-resolved by path).
    let target = app.tree().unwrap().find(Path::new("/r/c/target")).unwrap();
    assert!(app.classification(target).is_some());

    press(&mut app, &mut rx, &[ch('?')]);
    assert!(matches!(app.modal(), Some(Modal::Help { .. })));
    press(&mut app, &mut rx, &[key(KeyCode::Escape)]);
    press(&mut app, &mut rx, &[ch('p')]);
    assert!(matches!(app.modal(), Some(Modal::PlanPreview { .. })));
    app.apply(BackendEvent::Tree(Arc::new(sample_tree())));
    assert_eq!(app.listing().len(), 3, "deferred while the plan is open");
    press(&mut app, &mut rx, &[key(KeyCode::Escape)]);
    assert_eq!(app.listing().len(), 2, "applied when it closes");
}

#[test]
fn reloads_replace_tree_and_classifications_together() {
    let (mut app, mut rx) = setup(backend());
    pump(&mut app, &mut rx);
    let old = app.tree().unwrap().find(Path::new("/r/c/target")).unwrap();
    assert!(app.classification(old).is_some());

    let mut fresh = sample_tree();
    fresh.add_child(NodeId::ROOT, OsStr::new("d"), file(5, 1));
    let classes = ClassStore::build(
        &fresh,
        vec![(PathBuf::from("/r/d"), class(true, true, 1.0, 5))],
    );
    app.apply(BackendEvent::Reloaded {
        tree: Arc::new(fresh),
        classes,
    });
    let tree = app.tree().unwrap().clone();
    let d = tree.find(Path::new("/r/d")).unwrap();
    assert!(
        app.classification(d).is_some(),
        "indexed against the new tree"
    );
    let target = tree.find(Path::new("/r/c/target")).unwrap();
    assert!(
        app.classification(target).is_none(),
        "old classifications replaced"
    );

    // Held back while a plan is open; a plain tree arriving meanwhile keeps them.
    press(&mut app, &mut rx, &[ch('p')]);
    assert!(matches!(app.modal(), Some(Modal::PlanPreview { .. })));
    let mut held = sample_tree();
    held.add_child(NodeId::ROOT, OsStr::new("e"), file(7, 1));
    let classes = ClassStore::build(
        &held,
        vec![(PathBuf::from("/r/e"), class(true, true, 1.0, 7))],
    );
    app.apply(BackendEvent::Reloaded {
        tree: Arc::new(held.clone()),
        classes,
    });
    let mut newer = held;
    newer.add_child(NodeId::ROOT, OsStr::new("f"), file(1, 1));
    app.apply(BackendEvent::Tree(Arc::new(newer)));
    assert!(app.tree().unwrap().find(Path::new("/r/e")).is_none());
    press(&mut app, &mut rx, &[key(KeyCode::Escape)]);
    let tree = app.tree().unwrap().clone();
    assert!(tree.find(Path::new("/r/f")).is_some());
    let e = tree.find(Path::new("/r/e")).unwrap();
    assert!(app.classification(e).is_some());
}

#[test]
fn dashboard_toggle_and_quit() {
    let (mut app, mut rx) = setup(backend());
    press(&mut app, &mut rx, &[ch('D')]);
    assert_eq!(app.view(), View::Overview);
    press(&mut app, &mut rx, &[key(KeyCode::Escape)]);
    assert_eq!(app.view(), View::Files);
    assert_eq!(app.handle_key(ch('q')), Handled::Quit);
}

fn dashboard_backend() -> InMemoryBackend {
    let volume = VolumeStats {
        mount_point: "/".into(),
        fs_type: "apfs".into(),
        total: 1_000 << 30,
        free: 50 << 30,
        available: 50 << 30,
        purgeable: Some(5 << 30),
        at: 1_700_000_000,
    };
    backend()
        .with_volumes(vec![volume.clone()])
        .with_dashboard(sample_summary(volume.clone()))
        .with_alerts(vec![AlertEvent {
            key: "k".into(),
            policy_id: None,
            severity: Severity::Critical,
            title: "Disk almost full".into(),
            body: "5% free".into(),
            volume: Some(volume),
            at: 1_700_000_000,
        }])
}

#[test]
fn render_browser_snapshot() {
    let (mut app, _rx) = setup(backend());
    let screen = render_to_text(&mut app, 120, 14);
    let text = screen.join("\n");
    assert!(screen[0].starts_with(" bclean "), "{text}");
    assert!(
        screen[0].contains("2 Files") && screen[0].contains("3 Map"),
        "{text}"
    );
    assert!(screen[1].contains("/r"), "{text}");
    assert!(
        screen[2].contains("1 All") && screen[2].contains("4 Reclaimable"),
        "{text}"
    );
    assert!(
        screen[3].contains("↓Size") && screen[3].contains("Name"),
        "{text}"
    );
    // Rows: c (500 B, contains target), b (300 B, stale), a, .hidden.
    assert!(
        screen[4].contains("500 B") && screen[4].contains("c/"),
        "{text}"
    );
    assert!(screen[4].contains("inside"), "{text}");
    assert!(
        screen[5].contains("300 B") && screen[5].contains("stale 40d"),
        "{text}"
    );
    assert!(screen[5].contains("3.00"), "score column: {text}");
    assert!(screen[6].contains("a/"), "{text}");
    assert!(
        screen[13].contains("open") && screen[13].contains("mark"),
        "{text}"
    );
    assert!(screen[12].contains("960 B"), "status shows totals: {text}");
}

#[test]
fn size_bars_are_scaled_to_the_whole_listing() {
    let mut tree = Tree::new("/r", EntryMeta::dir());
    tree.add_child_raw(NodeId::ROOT, OsStr::new("big"), file(1_000, 1));
    for i in 0..20 {
        tree.add_child_raw(
            NodeId::ROOT,
            OsStr::new(&format!("small{i:02}")),
            file(10, 1),
        );
    }
    tree.recompute_aggregates();
    let (mut app, mut rx) = setup(InMemoryBackend::new(tree));
    let screen = render_to_text(&mut app, 120, 12);
    let text = screen.join("\n");
    assert!(
        screen[4].contains("big") && screen[4].contains("██████████"),
        "{text}"
    );

    // Scrolled past `big`: 10 B rows are 1% of the largest entry, not full bars.
    press(&mut app, &mut rx, &[key(KeyCode::End)]);
    let screen = render_to_text(&mut app, 120, 12);
    let text = screen.join("\n");
    assert!(!text.contains("big"), "{text}");
    let small: Vec<_> = screen
        .iter()
        .filter(|line| line.contains("small"))
        .collect();
    assert!(!small.is_empty(), "{text}");
    // The bar column (not the scrollbar thumb at the right edge) is at most a sliver.
    assert!(
        small
            .iter()
            .all(|line| line.chars().take(40).all(|c| c != '█')),
        "{text}"
    );
}

/// The plan review is a list: arrows move a cursor (not the whole modal), the highlighted
/// item's details are shown in full, and space leaves items out of the clean.
#[test]
fn plan_review_moves_a_cursor_shows_details_and_leaves_items_out() {
    let (mut app, mut rx) = setup(backend());
    press(
        &mut app,
        &mut rx,
        &[key(KeyCode::Space), key(KeyCode::Space), ch('p')],
    );
    let text = render_to_text(&mut app, 120, 30).join("\n");
    assert!(text.contains("Clean plan — 2 of 2 item(s)"), "{text}");
    assert!(text.contains("[x]") && text.contains("details"), "{text}");
    assert!(text.contains("Path") && text.contains("Action"), "{text}");

    press(&mut app, &mut rx, &[key(KeyCode::Down)]);
    let Some(Modal::PlanPreview { plan, cursor, .. }) = app.modal().cloned() else {
        panic!("expected plan review, got {:?}", app.modal());
    };
    assert_eq!(cursor, 1);
    let second = plan.items[1].path.clone();
    let text = render_to_text(&mut app, 120, 30).join("\n");
    assert!(text.contains(&second.display().to_string()), "{text}");

    // Space leaves the highlighted item out; enter cleans only the rest.
    press(&mut app, &mut rx, &[key(KeyCode::Space)]);
    let Some(Modal::PlanPreview { excluded, .. }) = app.modal().cloned() else {
        panic!("expected plan review");
    };
    assert!(excluded.contains(&second));
    let text = render_to_text(&mut app, 120, 30).join("\n");
    assert!(
        text.contains("1 of 2 item(s)") && text.contains("[ ]"),
        "{text}"
    );
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    let Some(Modal::Execution(exec)) = app.modal().cloned() else {
        panic!("expected execution");
    };
    assert_eq!(exec.report.expect("report").done, 1);
    assert!(
        app.tree().unwrap().find(&second).is_some(),
        "left out, so kept"
    );
}

/// The clean-safe idle window is chosen in a picker showing what each window cleans; an open
/// clean-safe review steps it with i/I and is rebuilt for it right away.
#[test]
fn safe_window_is_picked_and_rebuilds_the_clean_safe_plan() {
    let (mut app, mut rx) = dashboard_app();
    let text = render_to_text(&mut app, 200, 50).join("\n");
    assert!(text.contains("idle per rule"), "{text}");

    press(&mut app, &mut rx, &[ch('c')]);
    assert!(matches!(app.modal(), Some(Modal::PlanPreview { .. })));
    let text = render_to_text(&mut app, 140, 30).join("\n");
    assert!(text.contains("safe when idle per rule"), "{text}");
    assert!(text.contains("i ≥ 7d → 500 B"), "{text}");

    // Shorter in the review: rebuilt for the new window at once.
    press(&mut app, &mut rx, &[ch('i')]);
    assert_eq!(app.safe_after, Some(7 * 86_400));
    assert!(
        matches!(app.modal(), Some(Modal::PlanPreview { .. })),
        "{:?}",
        app.modal()
    );
    assert!(
        app.backend()
            .log
            .contains(&format!("safe plan {:?}", Some(7 * 86_400))),
        "{:?}",
        app.backend().log
    );
    let text = render_to_text(&mut app, 140, 30).join("\n");
    assert!(text.contains("safe when idle ≥ 7d"), "{text}");

    // The picker lists every window with what it cleans; enter chooses.
    press(&mut app, &mut rx, &[key(KeyCode::Escape), ch('i')]);
    assert!(matches!(
        app.modal(),
        Some(Modal::WindowPicker { cursor: 1 })
    ));
    let text = render_to_text(&mut app, 140, 30).join("\n");
    assert!(
        text.contains("Safe when idle") && text.contains("800 B"),
        "{text}"
    );
    press(&mut app, &mut rx, &[ch('j'); 5]);
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert_eq!(app.safe_after, Some(3_600));
    assert!(app.modal().is_none());
    let text = render_to_text(&mut app, 200, 50).join("\n");
    assert!(text.contains("idle ≥ 1h"), "{text}");

    // I steps back up, wrapping from the rules' thresholds to "any time".
    press(&mut app, &mut rx, &[ch('I')]);
    assert_eq!(app.safe_after, Some(3 * 3_600));
}

/// Right after the window changes, the dashboard shows the new window's safe total (known
/// from every window's totals) while it recomputes, and c asks the backend for exactly that
/// window, never planning from the summary of the old one.
#[test]
fn clean_safe_right_after_a_window_change_uses_the_new_window() {
    let (mut app, mut rx) = dashboard_app();
    press(
        &mut app,
        &mut rx,
        &[
            ch('i'),
            ch('j'),
            ch('j'),
            ch('j'),
            ch('j'),
            ch('j'),
            ch('j'),
        ],
    );
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert_eq!(app.safe_after, Some(3_600));
    // A summary still computed for the old window arrives late.
    let mut late = app.dashboard.as_deref().unwrap().clone();
    late.safe_after_secs = None;
    app.apply(BackendEvent::Dashboard(Box::new(late)));
    let text = render_to_text(&mut app, 200, 50).join("\n");
    assert!(text.contains("recomputing"), "{text}");
    assert!(text.contains("800 B in 2 items"), "{text}");

    press(&mut app, &mut rx, &[ch('c')]);
    assert!(
        app.backend()
            .log
            .contains(&format!("safe plan {:?}", Some(3_600))),
        "{:?}",
        app.backend().log
    );
}

/// From the picker, c chooses the window and opens its clean-safe review in one step.
#[test]
fn picker_c_chooses_and_reviews() {
    let (mut app, mut rx) = dashboard_app();
    press(&mut app, &mut rx, &[ch('i'), ch('G'), ch('c')]);
    assert_eq!(app.safe_after, Some(0));
    assert!(
        matches!(app.modal(), Some(Modal::PlanPreview { .. })),
        "{:?}",
        app.modal()
    );
}

#[test]
fn render_modals_and_dashboard() {
    let (mut app, mut rx) = setup(dashboard_backend());
    press(&mut app, &mut rx, &[key(KeyCode::Space), ch('p')]);
    let text = render_to_text(&mut app, 100, 20).join("\n");
    assert!(text.contains("Clean plan"), "{text}");
    assert!(text.contains("/r/c"), "{text}");
    press(&mut app, &mut rx, &[ch('y')]);
    let text = render_to_text(&mut app, 100, 20).join("\n");
    assert!(text.contains("Clean complete"), "{text}");
    assert!(text.contains("measured freed"), "{text}");
    press(&mut app, &mut rx, &[key(KeyCode::Enter), ch('?')]);
    let text = render_to_text(&mut app, 100, 30).join("\n");
    assert!(text.contains("Views") && text.contains("Mouse"), "{text}");
    press(&mut app, &mut rx, &[ch('j'); 50]);
    let text = render_to_text(&mut app, 100, 30).join("\n");
    assert!(
        text.contains("dry run") && !text.contains("Mouse"),
        "{text}"
    );
    press(&mut app, &mut rx, &[key(KeyCode::Escape), ch('D')]);
    let text = render_to_text(&mut app, 120, 40).join("\n");
    assert!(
        text.contains("950.0 GiB of 1000.0 GiB used (95%)"),
        "{text}"
    );
    assert!(text.contains("Disk almost full"), "{text}");
}

/// A summary over the sample tree: `/r/c/target` (build output, safe) and `/r/b` (stale).
fn sample_summary(volume: VolumeStats) -> DashboardSummary {
    use bclean_model::{
        ActivitySummary, CategoryBucket, EphemeralKind, GrowthItem, KindBucket, ProjectSummary,
        ReclaimSummary, VolumeSummary,
    };
    DashboardSummary {
        generated_at: 1_700_000_000,
        safe_after_secs: None,
        loading: Vec::new(),
        volumes: vec![VolumeSummary {
            stats: volume,
            indexed: 600 << 30,
            reclaimable: 80 << 30,
            trend: vec![900 << 30, 920 << 30, 950 << 30],
            trend_span_secs: 30 * 86_400,
            growth_per_day: Some(2 << 30),
            full_in_secs: Some(25 * 86_400),
            own_used: None,
            active: 0,
            safe: 500,
        }],
        roots: Vec::new(),
        reclaimable: ReclaimSummary {
            total: 800,
            items: 2,
            safe: 500,
            safe_items: 1,
            safe_paths: vec![PathBuf::from("/r/c/target")],
            ephemeral_stale: 500,
            ephemeral_fresh: 0,
            durable_stale: 300,
            active: 0,
            in_use: 0,
            recent: 0,
            windows: sample_windows(),
        },
        by_kind: vec![
            KindBucket {
                kind: Some(EphemeralKind::BuildArtifact),
                bytes: 500,
                items: 1,
                safe: 500,
            },
            KindBucket {
                kind: None,
                bytes: 300,
                items: 1,
                safe: 0,
            },
        ],
        by_category: vec![CategoryBucket {
            category: Some("rust".into()),
            bytes: 800,
            items: 2,
            safe: 500,
        }],
        top_items: sample_items(),
        projects: vec![ProjectSummary {
            path: PathBuf::from("/r/c"),
            bytes: 500,
            items: 1,
            safe: 500,
            entries: vec!["target".into()],
            paths: vec![PathBuf::from("/r/c/target")],
            last_activity: None,
        }],
        growth_day: vec![GrowthItem {
            path: PathBuf::from("/r/a"),
            from: 50,
            to: 150,
        }],
        growth_week: vec![
            GrowthItem {
                path: PathBuf::from("/r/c"),
                from: 0,
                to: 500,
            },
            GrowthItem {
                path: PathBuf::from("/r/a"),
                from: 0,
                to: 150,
            },
        ],
        activity: ActivitySummary {
            freed_week: 3 << 30,
            actions_week: 2,
            alerts: 1,
            top_alert: Some("Disk almost full".into()),
            full_scans: 1,
            refreshes: 42,
            watchers: vec!["FSEVENTS".into()],
            ..ActivitySummary::default()
        },
    }
}

/// Safe totals per window: windows of an hour or less find both sample items.
fn sample_windows() -> Vec<bclean_model::WindowTotal> {
    bclean_model::SAFE_AFTER_STEPS
        .iter()
        .map(|&step| {
            let short = step.is_some_and(|s| s <= 3_600);
            bclean_model::WindowTotal {
                safe_after_secs: step,
                bytes: if short { 800 } else { 500 },
                items: if short { 2 } else { 1 },
            }
        })
        .collect()
}

fn sample_items() -> Vec<bclean_model::DashboardItem> {
    use bclean_model::{DashboardItem, EphemeralKind};
    vec![
        DashboardItem {
            path: PathBuf::from("/r/c/target"),
            size: 500,
            category: Some("rust".into()),
            kind: Some(EphemeralKind::BuildArtifact),
            idle_secs: Some(86_400 * 3),
            stale: true,
            score: 9.0,
            safe: true,
            active: false,
            status: bclean_model::ItemStatus::Safe,
            note: None,
        },
        DashboardItem {
            path: PathBuf::from("/r/b"),
            size: 300,
            category: None,
            kind: None,
            idle_secs: Some(86_400 * 40),
            stale: true,
            score: 3.0,
            safe: false,
            active: false,
            status: bclean_model::ItemStatus::Review,
            note: Some("durable data: not regenerable".into()),
        },
    ]
}

fn dashboard_app() -> (TestApp, EventReceiver) {
    let (mut app, mut rx) = setup(dashboard_backend());
    press(&mut app, &mut rx, &[ch('D')]);
    assert_eq!(app.view(), View::Overview);
    (app, rx)
}

#[test]
fn dashboard_renders_every_panel_at_any_width() {
    let (mut app, _rx) = dashboard_app();
    for (width, height) in [(200, 50), (120, 40), (80, 40)] {
        let text = render_to_text(&mut app, width, height).join("\n");
        for title in [
            "Disk",
            "Safe to clean",
            "By kind",
            "Largest items",
            "Projects",
        ] {
            assert!(text.contains(title), "{width}x{height}: no {title}\n{text}");
        }
        assert!(
            text.contains("500 B in 1 item") && text.contains("c review"),
            "{text}"
        );
        assert!(text.contains("needs review"), "{text}");
        assert!(text.contains("build output"), "{text}");
        assert!(text.contains("/r/c/target"), "{text}");
        assert!(text.contains("full in ~"), "{text}");
        assert!(
            text.contains("reclaimable") && text.contains("unindexed"),
            "{text}"
        );
    }
    let wide = render_to_text(&mut app, 200, 50).join("\n");
    assert!(wide.contains("Grew") && wide.contains("Activity"), "{wide}");
    assert!(
        wide.contains("freed") && wide.contains("1 alert: Disk almost full"),
        "{wide}"
    );
    // Tiny terminals degrade instead of panicking.
    let _ = render_to_text(&mut app, 30, 10);
}

#[test]
fn dashboard_waits_for_its_summary() {
    let (mut app, mut rx) = setup(backend());
    press(&mut app, &mut rx, &[ch('D')]);
    let text = render_to_text(&mut app, 120, 30).join("\n");
    assert!(text.contains("computing the dashboard"), "{text}");
}

#[test]
fn dashboard_kinds_open_a_filtered_lens() {
    let (mut app, mut rx) = dashboard_app();
    // Build output → the Reclaimable lens with only build output.
    press(
        &mut app,
        &mut rx,
        &[key(KeyCode::Tab), key(KeyCode::Tab), key(KeyCode::Enter)],
    );
    assert_eq!(app.view(), View::Files);
    assert_eq!(app.lens(), Lens::Reclaimable);
    assert_eq!(app.listing().len(), 1);
    assert_eq!(selected_name(&mut app), "target");
    let text = render_to_text(&mut app, 120, 14).join("\n");
    assert!(text.contains("build output"), "{text}");
    // Esc clears the filter.
    press(&mut app, &mut rx, &[key(KeyCode::Escape)]);
    assert_eq!(app.listing().len(), 2);

    // The durable row filters to unused durable items.
    press(
        &mut app,
        &mut rx,
        &[ch('D'), key(KeyCode::Down), key(KeyCode::Enter)],
    );
    assert_eq!(app.listing().len(), 1);
    assert_eq!(selected_name(&mut app), "b");
    // Switching lenses drops the filter.
    app.set_lens(Lens::Ephemeral);
    app.set_lens(Lens::Reclaimable);
    assert_eq!(app.listing().len(), 2);

    // Grouping by ecosystem.
    press(&mut app, &mut rx, &[ch('D'), ch('v')]);
    let text = render_to_text(&mut app, 120, 40).join("\n");
    assert!(
        text.contains("By ecosystem") && text.contains("rust"),
        "{text}"
    );
}

#[test]
fn dashboard_rows_open_in_the_browser() {
    let (mut app, mut rx) = dashboard_app();
    // Largest items (focused first): shown at its location, selected.
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert_eq!(app.view(), View::Files);
    assert_eq!(app.tree().unwrap().path(app.cwd()), Path::new("/r/c"));
    assert_eq!(selected_name(&mut app), "target");
    // Projects: opened.
    press(
        &mut app,
        &mut rx,
        &[ch('D'), key(KeyCode::Tab), key(KeyCode::Enter)],
    );
    assert_eq!(app.tree().unwrap().path(app.cwd()), Path::new("/r/c"));
    // Growth, past the kinds (24h, then 7d).
    press(
        &mut app,
        &mut rx,
        &[
            ch('D'),
            key(KeyCode::Tab),
            key(KeyCode::Tab),
            key(KeyCode::Enter),
        ],
    );
    assert_eq!(app.tree().unwrap().path(app.cwd()), Path::new("/r/a"));
    press(&mut app, &mut rx, &[ch('D'), ch('w'), key(KeyCode::Enter)]);
    assert_eq!(app.tree().unwrap().path(app.cwd()), Path::new("/r/c"));
}

#[test]
fn dashboard_marks_and_plans() {
    let (mut app, mut rx) = dashboard_app();
    // A project marks its reclaimable entries, never the project itself.
    press(&mut app, &mut rx, &[key(KeyCode::Tab), key(KeyCode::Space)]);
    assert_eq!(
        app.marked().iter().collect::<Vec<_>>(),
        [Path::new("/r/c/target")]
    );
    press(&mut app, &mut rx, &[key(KeyCode::Space)]);
    assert!(app.marked().is_empty(), "space again unmarks");
    // A candidate marks itself; p plans the marks.
    press(
        &mut app,
        &mut rx,
        &[
            shift_tab(),
            key(KeyCode::Down),
            key(KeyCode::Space),
            ch('p'),
        ],
    );
    let Some(Modal::PlanPreview { plan, .. }) = app.modal().cloned() else {
        panic!("expected a plan, got {:?}", app.modal());
    };
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].path, Path::new("/r/b"));
    press(&mut app, &mut rx, &[key(KeyCode::Escape), ch('x')]);

    // c plans everything safe.
    press(&mut app, &mut rx, &[ch('c')]);
    let Some(Modal::PlanPreview { plan, .. }) = app.modal().cloned() else {
        panic!("expected a plan, got {:?}", app.modal());
    };
    assert_eq!(
        plan.items
            .iter()
            .map(|i| i.path.clone())
            .collect::<Vec<_>>(),
        [PathBuf::from("/r/c/target")]
    );
}

#[test]
fn dashboard_reports_paths_outside_the_browsed_tree() {
    let mut summary = sample_summary(VolumeStats {
        mount_point: "/".into(),
        fs_type: "apfs".into(),
        total: 100,
        free: 50,
        available: 50,
        purgeable: None,
        at: 0,
    });
    summary.top_items[0].path = PathBuf::from("/elsewhere/cache");
    let (mut app, mut rx) = setup(backend().with_dashboard(summary));
    press(&mut app, &mut rx, &[ch('D'), key(KeyCode::Enter)]);
    assert_eq!(app.view(), View::Overview);
    let text = render_to_text(&mut app, 120, 40).join("\n");
    assert!(text.contains("is outside"), "{text}");
}

/// A volume sharing its disk (an APFS container) shows its own usage, and the disk's other
/// volumes as their own segment rather than as part of it.
#[test]
fn dashboard_separates_volumes_sharing_a_disk() {
    let mut summary = sample_summary(VolumeStats {
        mount_point: "/System/Volumes/Data".into(),
        fs_type: "apfs".into(),
        total: 460 << 30,
        free: 25 << 30,
        available: 25 << 30,
        purgeable: None,
        at: 0,
    });
    let volume = &mut summary.volumes[0];
    volume.own_used = Some(305 << 30);
    volume.indexed = 311 << 30;
    let (mut app, mut rx) = setup(backend().with_dashboard(summary));
    press(&mut app, &mut rx, &[ch('D')]);
    let text = render_to_text(&mut app, 200, 50).join("\n");
    assert!(text.contains("435.0 GiB of 460.0 GiB used"), "{text}");
    assert!(text.contains("other APFS volumes 130.0 GiB"), "{text}");
    // Clones make the index larger than the volume; it is capped, never "negative" outside.
    assert!(!text.contains("unindexed"), "{text}");
}

#[test]
fn starts_on_the_dashboard_and_opens_the_initial_directory() {
    let (sink, mut rx) = EventSink::channel();
    let options = TuiOptions {
        start_on_dashboard: true,
        initial_path: Some(PathBuf::from("/r/a")),
        ..TuiOptions::default()
    };
    let mut app = App::new(dashboard_backend(), options, sink);
    pump(&mut app, &mut rx);
    assert_eq!(app.view(), View::Overview);
    assert_eq!(app.tree().unwrap().path(app.cwd()), Path::new("/r/a"));
}

#[test]
fn the_explain_panel_docks_resizes_and_falls_back_to_a_modal() {
    let (mut app, mut rx) = setup(backend());
    press(&mut app, &mut rx, &[ch('j'), ch('i')]);
    let divider = |app: &App<InMemoryBackend>| {
        app.frame_hits
            .iter()
            .find(|(_, t)| matches!(t, Target::Split(crate::hits::Split::Explain, _)))
            .map(|(area, _)| *area)
    };
    let wide = render_to_text(&mut app, 140, 24).join("\n");
    assert!(wide.contains("Explain (i)"), "{wide}");
    // 40% of the width, on the right.
    let area = divider(&app).expect("a docked explain panel");
    assert_eq!(area.x, 84);
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        Point::new(area.x, area.y),
    )));
    // Dragged past its minimum, the file list keeps 40 columns.
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Drag(MouseButton::Left),
        Point::new(10, area.y),
    )));
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Up(MouseButton::Left),
        Point::new(10, area.y),
    )));
    let _ = render_to_text(&mut app, 140, 24);
    assert_eq!(divider(&app).map(|area| area.x), Some(40));
    // Dropped between both minimums, it lands on the dropped column.
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        Point::new(40, area.y),
    )));
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Drag(MouseButton::Left),
        Point::new(77, area.y),
    )));
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Up(MouseButton::Left),
        Point::new(77, area.y),
    )));
    let _ = render_to_text(&mut app, 140, 24);
    assert_eq!(divider(&app).map(|area| area.x), Some(77));
    // Narrower than 120 columns it is a modal, without a divider.
    let narrow = render_to_text(&mut app, 100, 24).join("\n");
    assert!(narrow.contains("i/esc to close"), "{narrow}");
    assert_eq!(divider(&app), None);
    // Closed, it is neither.
    press(&mut app, &mut rx, &[ch('i')]);
    let closed = render_to_text(&mut app, 140, 24).join("\n");
    assert!(!closed.contains("Explain (i)"), "{closed}");
    assert_eq!(divider(&app), None);
}

#[test]
fn render_explain_and_progress() {
    let (mut app, mut rx) = setup(backend());
    press(&mut app, &mut rx, &[ch('j'), ch('i')]);
    // Docked on wide terminals …
    let wide = render_to_text(&mut app, 140, 24).join("\n");
    assert!(
        wide.contains("Explain") && wide.contains("Quadrant"),
        "{wide}"
    );
    assert!(wide.contains("durable + stale"), "{wide}");
    // … modal on narrow ones.
    let narrow = render_to_text(&mut app, 80, 24).join("\n");
    assert!(
        narrow.contains("Explain") && narrow.contains("RULE") || narrow.contains("Rule"),
        "{narrow}"
    );

    let (sink, _rx) = EventSink::channel();
    let mut empty = App::new(InMemoryBackend::default(), TuiOptions::default(), sink);
    empty.apply(BackendEvent::Progress(ScanProgress {
        root: PathBuf::from("/home"),
        running: true,
        files: 12_345,
        dirs: 678,
        allocated_bytes: 3 << 30,
        ..ScanProgress::default()
    }));
    let text = render_to_text(&mut empty, 100, 24).join("\n");
    assert!(
        text.contains("Scanning") && text.contains("/home"),
        "{text}"
    );
    assert!(
        text.contains("12,345") && text.contains("3.0 GiB"),
        "{text}"
    );
}

#[test]
fn huge_directory_renders_only_visible_rows() {
    let mut tree = Tree::new("/big", EntryMeta::dir());
    for i in 0..200_000_u64 {
        tree.add_child_raw(NodeId::ROOT, OsStr::new(&format!("f{i}")), file(i, 0));
    }
    tree.recompute_aggregates();
    let (mut app, mut rx) = setup(InMemoryBackend::new(tree));
    let start = std::time::Instant::now();
    for _ in 0..50 {
        press(&mut app, &mut rx, &[key(KeyCode::PageDown)]);
        let _ = render_to_text(&mut app, 120, 40);
    }
    assert_eq!(app.cache.computed, 1, "listing sorted once, then cached");
    assert!(start.elapsed().as_secs() < 20);
}

// ----- views and the mouse ------------------------------------------------------------------

use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::Point;

use crate::hits::Target;

/// Renders, then sends a mouse event of `kind` at the top-left cell of `target`.
fn mouse_on(app: &mut TestApp, rx: &mut EventReceiver, target: &Target, kind: MouseEventKind) {
    let _ = render_to_text(app, 120, 32);
    let area = app
        .frame_hits
        .area_of(target)
        .unwrap_or_else(|| panic!("{target:?} was not drawn"));
    let event = Event::Mouse(MouseEvent::new(kind, Point::new(area.x, area.y)));
    app.handle_event(&event);
    pump(app, rx);
}

fn click(app: &mut TestApp, rx: &mut EventReceiver, target: &Target) {
    mouse_on(app, rx, target, MouseEventKind::Down(MouseButton::Left));
}

fn double_click(app: &mut TestApp, rx: &mut EventReceiver, target: &Target) {
    click(app, rx, target);
    click(app, rx, target);
}

fn scope(app: &TestApp) -> PathBuf {
    app.tree().unwrap().path(app.cwd())
}

#[test]
fn number_keys_switch_views_that_share_one_scope() {
    let (mut app, mut rx) = setup(dashboard_backend());
    press(&mut app, &mut rx, &[ch('3')]);
    assert_eq!(app.view(), View::Map);
    assert!(
        app.backend().log.iter().any(|l| l == "statuses /r"),
        "the map asks for statuses: {:?}",
        app.backend().log
    );
    let text = render_to_text(&mut app, 120, 30).join("\n");
    assert!(text.contains("c/"), "{text}");
    assert!(
        text.contains("safe") && text.contains("review"),
        "legend: {text}"
    );
    // Zoom toward the selection (the largest tile, inside c/).
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert_eq!(scope(&app), Path::new("/r/c"));
    press(&mut app, &mut rx, &[ch('2')]);
    assert_eq!(app.view(), View::Files);
    assert_eq!(scope(&app), Path::new("/r/c"), "files show the same folder");
    press(&mut app, &mut rx, &[ch('6'), key(KeyCode::Backspace)]);
    assert_eq!(app.view(), View::Flame);
    assert_eq!(scope(&app), Path::new("/r"));
    press(&mut app, &mut rx, &[ch(']'), ch('[')]);
    assert_eq!(app.view(), View::Flame);
}

#[test]
fn every_view_renders_at_any_size() {
    let now = crate::analysis::unix_now();
    let backend = dashboard_backend()
        .with_history(
            PathBuf::from("/r"),
            vec![(now - 20 * 86_400, 600), (now - 86_400, 960)],
        )
        .with_history(
            PathBuf::from("/r/c"),
            vec![(now - 20 * 86_400, 100), (now - 86_400, 500)],
        );
    let (mut app, mut rx) = setup(backend);
    let expect: [(char, &[&str]); 8] = [
        ('1', &["Safe to clean"]),
        ('2', &["Name"]),
        ('3', &["c/", "colors: status"]),
        ('4', &["(no extension)", "By extension"]),
        ('5', &["modified", "c/", "older"]),
        ('6', &["/r", "target"]),
        ('7', &["last 30 days", "c"]),
        ('8', &["/r/b", "Never ask", "durable data"]),
    ];
    for (digit, needles) in expect {
        press(&mut app, &mut rx, &[ch(digit)]);
        for (width, height) in [(160, 40), (120, 30), (80, 24), (40, 12)] {
            let text = render_to_text(&mut app, width, height).join("\n");
            if width >= 120 {
                for needle in needles {
                    assert!(
                        text.contains(needle),
                        "view {digit} at {width}: {needle}\n{text}"
                    );
                }
            }
        }
    }
    // Dense cushions draw half blocks.
    press(&mut app, &mut rx, &[ch('3'), ch('z')]);
    let text = render_to_text(&mut app, 120, 30).join("\n");
    assert!(text.contains('▀'), "{text}");
}

#[test]
fn types_and_age_break_the_scope_down() {
    let mut tree = Tree::new("/r", EntryMeta::dir());
    let movies = tree.add_child_raw(NodeId::ROOT, OsStr::new("movies"), EntryMeta::dir());
    tree.add_child_raw(movies, OsStr::new("a.mov"), file(900, 1));
    tree.add_child_raw(NodeId::ROOT, OsStr::new("b.zip"), file(100, 1));
    tree.recompute_aggregates();
    let (mut app, mut rx) = setup(InMemoryBackend::new(tree));
    press(&mut app, &mut rx, &[ch('4')]);
    let analysis = app
        .analysis
        .clone()
        .expect("small trees are analyzed at once");
    assert_eq!(analysis.types[0].label, ".mov");
    let text = render_to_text(&mut app, 120, 30).join("\n");
    assert!(text.contains(".mov") && text.contains(".zip"), "{text}");
    // The largest .mov opens in the file list; M lights .mov files on the map.
    press(&mut app, &mut rx, &[ch('M')]);
    assert_eq!(app.view(), View::Map);
    assert_eq!(app.map.highlight.as_deref(), Some("mov"));
    press(&mut app, &mut rx, &[key(KeyCode::Escape), ch('4'), ch('g')]);
    assert_eq!(app.type_rows()[0].label, "video");
    press(&mut app, &mut rx, &[key(KeyCode::Tab), key(KeyCode::Enter)]);
    assert_eq!(app.view(), View::Files);
    assert_eq!(selected_name(&mut app), "a.mov");
    // Age: enter zooms into the selected folder.
    press(
        &mut app,
        &mut rx,
        &[key(KeyCode::Backspace), ch('5'), key(KeyCode::Enter)],
    );
    assert_eq!(scope(&app), Path::new("/r/movies"));
}

#[test]
fn review_decisions_shrink_the_queue_and_are_remembered() {
    let (mut app, mut rx) = setup(dashboard_backend());
    press(&mut app, &mut rx, &[ch('8')]);
    assert_eq!(app.review_queue().len(), 1, "only what is not safe yet");
    click(&mut app, &mut rx, &Target::char('k'));
    assert_eq!(app.review_queue().len(), 0);
    assert!(app.review_memory().kept.contains_key(Path::new("/r/b")));
    press(&mut app, &mut rx, &[ch('a')]);
    assert_eq!(app.review_queue().len(), 1, "everything: the safe item too");
    press(&mut app, &mut rx, &[ch('x')]);
    assert!(
        app.review_memory()
            .ignored
            .contains(Path::new("/r/c/target"))
    );
}

#[test]
fn clicks_switch_views_open_rows_and_sort() {
    let (mut app, mut rx) = setup(backend());
    click(&mut app, &mut rx, &Target::View(View::Map));
    assert_eq!(app.view(), View::Map);
    click(&mut app, &mut rx, &Target::View(View::Files));
    // Rows: c, b, a, .hidden; a double click opens a.
    double_click(&mut app, &mut rx, &Target::Row(2));
    assert_eq!(scope(&app), Path::new("/r/a"));
    click(&mut app, &mut rx, &Target::Dir(PathBuf::from("/r")));
    assert_eq!(scope(&app), Path::new("/r"));
    click(&mut app, &mut rx, &Target::Sort(crate::SortBy::Name));
    assert_eq!(app.sort.by, crate::SortBy::Name);
    click(&mut app, &mut rx, &Target::Lens(Lens::Reclaimable));
    assert_eq!(app.lens(), Lens::Reclaimable);
    // A key hint acts like its key.
    click(&mut app, &mut rx, &Target::char('?'));
    assert!(matches!(app.modal(), Some(Modal::Help { .. })));
    // A click outside a modal closes it.
    click(&mut app, &mut rx, &Target::Backdrop);
    assert!(app.modal().is_none());
}

#[test]
fn shift_and_ctrl_clicks_mark_rows() {
    let (mut app, mut rx) = setup(backend());
    click(&mut app, &mut rx, &Target::Row(0));
    let _ = render_to_text(&mut app, 120, 32);
    let area = app.frame_hits.area_of(&Target::Row(2)).unwrap();
    let mut event = MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        Point::new(area.x, area.y),
    );
    event.modifiers.shift = true;
    app.handle_event(&Event::Mouse(event));
    assert_eq!(app.marked().len(), 3, "c, b, a: {:?}", app.marked());
    event.modifiers = bmux_tui::event::MouseModifiers {
        ctrl: true,
        ..bmux_tui::event::MouseModifiers::NONE
    };
    app.handle_event(&Event::Mouse(event));
    assert_eq!(app.marked().len(), 2, "ctrl-click toggles a back off");
}

#[test]
fn right_click_opens_a_menu_of_actions() {
    let (mut app, mut rx) = setup(backend());
    mouse_on(
        &mut app,
        &mut rx,
        &Target::Row(1),
        MouseEventKind::Down(MouseButton::Right),
    );
    let Some(Modal::Menu(menu)) = app.modal().cloned() else {
        panic!("{:?}", app.modal());
    };
    assert_eq!(menu.path, Path::new("/r/b"));
    let mark = menu
        .items
        .iter()
        .position(|i| *i == crate::MenuAction::Mark)
        .unwrap();
    let text = render_to_text(&mut app, 120, 32).join("\n");
    assert!(text.contains("Mark / unmark"), "{text}");
    click(&mut app, &mut rx, &Target::MenuItem(mark));
    assert!(app.modal().is_none());
    assert!(app.marked().contains(Path::new("/r/b")));
}

#[test]
fn map_tiles_select_on_click_and_zoom_on_double_click() {
    let (mut app, mut rx) = setup(dashboard_backend());
    press(&mut app, &mut rx, &[ch('3')]);
    let _ = render_to_text(&mut app, 120, 32);
    let tile = Target::Node(PathBuf::from("/r/b"));
    mouse_on(&mut app, &mut rx, &tile, MouseEventKind::Move);
    assert_eq!(app.hover, Some(tile.clone()));
    click(&mut app, &mut rx, &tile);
    assert_eq!(app.map.selected.as_deref(), Some(Path::new("/r/b")));
    let text = render_to_text(&mut app, 120, 32).join("\n");
    assert!(
        text.contains("durable data"),
        "the strip explains it: {text}"
    );
    // The wheel zooms in toward the tile under the pointer and back out.
    let c = Target::Node(PathBuf::from("/r/c/target"));
    mouse_on(&mut app, &mut rx, &c, MouseEventKind::ScrollUp);
    assert_eq!(scope(&app), Path::new("/r/c"));
    mouse_on(&mut app, &mut rx, &c, MouseEventKind::ScrollDown);
    assert_eq!(scope(&app), Path::new("/r"));
    // Arrow keys move between tiles.
    let before = app.map.selected.clone();
    press(
        &mut app,
        &mut rx,
        &[key(KeyCode::Right), key(KeyCode::Down)],
    );
    assert_ne!(app.map.selected, before);
}

#[test]
fn clean_safe_in_a_view_covers_only_its_scope() {
    let (mut app, mut rx) = setup(dashboard_backend());
    press(&mut app, &mut rx, &[ch('3'), ch('c')]);
    let Some(Modal::PlanPreview { plan, .. }) = app.modal().cloned() else {
        panic!("{:?}", app.modal());
    };
    assert_eq!(plan.items.len(), 1, "c/target");
    press(&mut app, &mut rx, &[key(KeyCode::Escape)]);
    let a = app.tree().unwrap().find(Path::new("/r/a")).unwrap();
    app.set_scope(a);
    press(&mut app, &mut rx, &[ch('c')]);
    let Some(Modal::PlanPreview { plan, .. }) = app.modal().cloned() else {
        panic!("{:?}", app.modal());
    };
    assert!(plan.items.is_empty(), "nothing safe under /r/a");
}

#[test]
fn the_idle_chip_and_picker_rows_are_clickable() {
    let (mut app, mut rx) = setup(dashboard_backend());
    click(&mut app, &mut rx, &Target::IdleWindow);
    assert!(matches!(app.modal(), Some(Modal::WindowPicker { .. })));
    click(&mut app, &mut rx, &Target::PickerRow(2));
    assert_eq!(app.safe_after, bclean_model::SAFE_AFTER_STEPS[2]);
    assert!(app.modal().is_none());
}

#[test]
fn dividers_drag_to_resize() {
    let (mut app, mut rx) = setup(dashboard_backend());
    press(&mut app, &mut rx, &[ch('1')]);
    let _ = render_to_text(&mut app, 140, 40);
    let (area, target) = app
        .frame_hits
        .iter()
        .find(|(_, t)| matches!(t, Target::Split(..)))
        .cloned()
        .expect("a divider");
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        Point::new(area.x, area.y),
    )));
    assert!(matches!(
        target,
        Target::Split(crate::hits::Split::Overview, _)
    ));
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Drag(MouseButton::Left),
        Point::new(42, area.y),
    )));
    // The divider is drawn where it was dropped.
    let _ = render_to_text(&mut app, 140, 40);
    let moved = app
        .frame_hits
        .iter()
        .find(|(_, t)| matches!(t, Target::Split(..)))
        .map(|(area, _)| area.x);
    assert_eq!(moved, Some(42));
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Up(MouseButton::Left),
        Point::new(42, area.y),
    )));
    assert!(app.drag.is_none());
}

#[test]
fn timeline_shows_what_grew() {
    let now = crate::analysis::unix_now();
    let backend = backend()
        .with_history(
            PathBuf::from("/r"),
            vec![(now - 20 * 86_400, 600), (now - 2 * 86_400, 960)],
        )
        .with_history(
            PathBuf::from("/r/c"),
            vec![(now - 20 * 86_400, 100), (now - 2 * 86_400, 500)],
        );
    let (mut app, mut rx) = setup(backend);
    press(&mut app, &mut rx, &[ch('7')]);
    assert!(app.backend().log.iter().any(|l| l.starts_with("history")));
    let text = render_to_text(&mut app, 120, 30).join("\n");
    assert!(text.contains("+400 B"), "c grew over the span: {text}");
    // Drag across the chart: the readout covers the range.
    let _ = render_to_text(&mut app, 120, 30);
    let first = app.frame_hits.area_of(&Target::Day(0)).unwrap();
    let last = app
        .frame_hits
        .area_of(&Target::Day(app.node_layout_width - 1))
        .unwrap();
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        Point::new(first.x, first.y),
    )));
    let _ = render_to_text(&mut app, 120, 30);
    app.handle_event(&Event::Mouse(MouseEvent::new(
        MouseEventKind::Drag(MouseButton::Left),
        Point::new(last.x, last.y),
    )));
    assert!(app.timeline.range.is_some());
    let text = render_to_text(&mut app, 120, 30).join("\n");
    assert!(text.contains("over the range"), "{text}");
    // Enter zooms into what grew most.
    press(&mut app, &mut rx, &[key(KeyCode::Enter)]);
    assert_eq!(scope(&app), Path::new("/r/c"));
}

#[test]
fn partial_dashboards_keep_the_last_complete_numbers() {
    let (mut app, mut rx) = dashboard_app();
    pump(&mut app, &mut rx);
    let mut complete = app.dashboard.clone().expect("a summary");
    complete.roots = vec![bclean_model::RootSummary {
        path: PathBuf::from("/r"),
        size: 960,
        scanned_at: None,
        refreshed_at: None,
        scanning: false,
    }];
    app.apply(BackendEvent::Dashboard(complete.clone()));
    // A restarted daemon reports the root as loading and leaves its numbers out.
    let mut partial = complete.clone();
    partial.loading = vec![complete.roots[0].path.clone()];
    partial.roots.clear();
    partial.reclaimable = bclean_model::ReclaimSummary::default();
    app.apply(BackendEvent::Dashboard(partial));
    assert_eq!(
        app.dashboard.as_deref().unwrap().reclaimable.total,
        complete.reclaimable.total
    );
    let text = render_to_text(&mut app, 140, 40).join("\n");
    assert!(text.contains("the daemon is loading 1 folder"), "{text}");
    assert!(app.complete_dashboard().is_some());
    // Once loaded, the current summary replaces it.
    app.apply(BackendEvent::Dashboard(complete));
    let text = render_to_text(&mut app, 140, 40).join("\n");
    assert!(!text.contains("loading"), "{text}");
}

#[test]
fn a_cached_summary_shows_until_a_current_one_arrives() {
    let volume = VolumeStats {
        mount_point: "/".into(),
        fs_type: "apfs".into(),
        total: 1_000 << 30,
        free: 50 << 30,
        available: 50 << 30,
        purgeable: None,
        at: 1_700_000_000,
    };
    let cached = Box::new(sample_summary(volume));
    let (sink, mut rx) = EventSink::channel();
    let options = TuiOptions {
        start_on_dashboard: true,
        dashboard: Some(cached.clone()),
        ..TuiOptions::default()
    };
    // No canned summary: the backend never answers with one.
    let mut app = App::new(InMemoryBackend::new(sample_tree()), options, sink);
    pump(&mut app, &mut rx);
    let text = render_to_text(&mut app, 140, 40).join("\n");
    assert!(
        text.contains("Safe to clean") && text.contains("updating"),
        "{text}"
    );
    assert!(
        app.complete_dashboard().is_none(),
        "not re-cached as if current"
    );
    app.apply(BackendEvent::Dashboard(cached));
    let text = render_to_text(&mut app, 140, 40).join("\n");
    assert!(!text.contains("updating"), "{text}");
}
