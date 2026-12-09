# bclean architecture plan

bclean is an ncdu-style disk usage browser that is also a cleaner (it knows what is
**ephemeral** and what is **stale**) and a monitor (a daemon watches disk usage, raises
alarms, and can auto-clean).

## Core concepts

|               | Fresh                     | Stale                          |
| ------------- | ------------------------- | ------------------------------ |
| **Ephemeral** | clean under pressure      | prime auto-clean candidates    |
| **Durable**   | leave alone               | review suggestions (trash)     |

- **Ephemeral** = regenerable (what it *is*): build output, dependencies, caches, logs, temp,
  simulators, container layers. Each rule declares `kind` and `regen_cost`.
- **Stale** = unused (how it is *used*), from four signal providers:
  - `FS_TIMES`: newest mtime/atime/ctime in the subtree
  - `PROJECT_ACTIVITY`: owning project's last commit / HEAD reflog / source mtimes
  - `OS_LAST_USED`: Spotlight `kMDItemLastUsedDate`, Windows last access
  - `GIT_STATE`: merged/deleted-branch worktrees, orphaned worktree dirs
- **Confidence**: anchored detection (`target/` only with sibling `Cargo.toml`), `CACHEDIR.TAG`
  is always high confidence, a gitignored subtree is a low-confidence guess. Those two generic
  matches give way to specific rules inside them (`~/.cargo/git` is tagged, but its checkouts
  and repositories have rules of their own; an ignored folder of worktrees holds `target/`s).
- **In use** (`not_live`, for temp files): sockets, `*.pid`, and lock files mark a folder as
  possibly in use only if they are: touched in the last hour, a socket that accepts a
  connection, a pid file of a running process, or a lock file someone holds a lock on.
  Programs that exit leave these behind; taken at face value, their folders were never
  cleaned.
- **Score** = reclaimable bytes × staleness factor × confidence ÷ regen cost.
- `bclean explain <path>` shows the rule, signals, score, and action.

## Crates

| crate               | role                                                                   |
| ------------------- | ---------------------------------------------------------------------- |
| `bclean`            | binary                                                                 |
| `bclean_cli`        | clap commands; auto-spawns the daemon                                  |
| `bclean_model`      | shared domain + config schema types (contract)                         |
| `bclean_tree`       | compact SoA arena tree with aggregates (contract)                      |
| `bclean_config`     | layered loading via `bmux_config_composition` (catalog → global → project) |
| `bclean_catalog`    | built-in rules as embedded TOML                                        |
| `bclean_rules`      | matcher, classifier, scorer                                            |
| `bclean_staleness`  | signal providers (fs, project, OS metadata, git via gix)               |
| `bclean_scan`       | parallel walker + native bulk-metadata backends                        |
| `bclean_index`      | persistent snapshots, history rollups, action journal (SQLite)         |
| `bclean_watch`      | FS event sources + volume usage polling                                |
| `bclean_actions`    | delete / trash / command / archive / move; protected paths; journal; undo |
| `bclean_policy`     | triggers, auto-clean planning, shadow mode                             |
| `bclean_alerts`     | desktop, command hook, webhook, bmux                                   |
| `bclean_protocol`   | versioned IPC messages                                                 |
| `bclean_client`     | IPC client + daemon autostart                                          |
| `bclean_daemon`     | server, index ownership, watchers, policies, service install           |
| `bclean_tui`        | interactive UI on bmux TUI                                             |

## Scanner

1. Bulk metadata: macOS `getattrlistbulk`; Linux `getdents64` + `statx` (minimal mask);
   Windows `NtQueryDirectoryFile` (sizes come with enumeration), optional MFT reader when
   elevated. Portable `std::fs` fallback.
2. Work-stealing parallel traversal per directory; (dev, ino) hard-link dedupe only for
   `nlink > 1`; stays on one filesystem; allocated size by default.
3. Rule-aware pruning: directories matching ephemeral rules are summarized (sizes only, no child
   nodes) via the `PruneOracle` trait; expanded lazily on demand. The daemon answers an expand
   with just that subtree (in its own file) as soon as it is scanned, before saving the root;
   outer roots containing it (`/` around `~`) catch up in the background.
4. Streaming progress so the UI is usable mid-scan, including inside single directories with
   millions of entries (counted every 4096 entries while they are listed). The Nix store's
   hard-link directory `/nix/store/.links` is excluded by default.
5. Benchmarks vs ncdu/gdu/dua (`scripts/bench.sh`).

## Index & incremental updates

- Snapshot of `TreeParts` on disk; SQLite for history rollups and the action journal.
- macOS FSEvents and Windows USN journal replay changes since the last event id, even after
  downtime. Linux uses fanotify when privileged, else inotify + periodic dirty rescans.
- inotify needs one watch per directory and its per-user limit is shared with every other
  program, so directories are watched one by one from a background thread (never blocking
  scans): breadth first, never following symlinks or crossing filesystems, skipping
  directories it cannot watch, and stopping at `monitor.max_watches` (default 40% of
  `fs.inotify.max_user_watches`). Subtrees left over are reported for budgeted rescans every
  5 minutes and watched later if the budget frees up; new directories are watched as they
  appear.
- Other drives are roots of their own (`monitor.index_volumes`, `monitor.exclude_volumes`,
  `-x`): the daemon re-detects them on every volume poll, scans new ones (configured roots
  first), unloads removed ones (keeping their snapshots), and restarts the change source on the
  new set of roots. A scan never crosses into another filesystem; the mount point stays a leaf
  that the browser opens as that drive's root.
- Change events name directories whose *own entries* changed. Each is reconciled shallowly:
  re-list that one directory, update changed entries, drop removed ones, and scan only new
  subdirectories. Unchanged subtrees are never read, so a dotfile saved in `~` costs one
  directory listing, not a rescan of the home directory.
- When event history is incomplete (dropped events, FSEvents `MustScanSubDirs`, root moved),
  the affected subtrees are *reconciled*: one `lstat` per directory (in parallel, at
  background priority) finds those whose modification time differs from the tree's, or falls
  within 5 minutes of the loss, and only those are re-listed as above, in every root covering
  them. A directory's time changes with every entry added, removed, or renamed in it, so this
  finds what a complete rescan would, for a home directory of 1M directories in seconds
  instead of a 30-second scan of 4.5M files on every core. It cannot see files rewritten in
  place (their directory's time does not change) or changes deep inside summarized
  directories, so once a root's last complete scan is older than
  `monitor.full_rescan_interval` (default 1d), lost history is answered with a complete
  rescan instead. A loss above a nested root (`/Users` around `~`) is handed to that root;
  every root reconciles only what no root inside it covers.
- A change inside nested roots (`~` inside `/`) is reconciled in every loaded root whose tree
  covers it, deepest first, so browsing the outer root is as current as browsing the inner
  one. Outer roots skip paths on another filesystem or excluded from their scan. Subtree
  rescans and full scans run in the deepest root only; outer roots copy the rescanned
  subtrees and their classifications from it, in order, instead of rescanning them.
- Subtree rescans and those copies work on a copy of the tree, so readers (the dashboard) keep
  the current one meanwhile; shallow reconciles (milliseconds) take the tree itself, and the
  dashboard waits up to a second for it to come back. Shallow refreshes of more than 256
  directories (after a reconcile) work on a copy too.
- `TREE_UPDATED` goes to subscribers at most once a second per root and does not save the
  snapshot; a client that wants the tree asks for `SNAPSHOT`, which saves it first. Saving
  every changed root for subscribers rewrote `/` and `~` (hundreds of megabytes, fsynced)
  every few seconds while anything under `~` changed, though a client browses one root at
  most. Clients reload the browsed tree on `TREE_UPDATED`, latest snapshot only, pausing five
  times as long as the last reload (save included) took. Clients index the classifications against
  the new tree on a worker thread and hand the UI both at once, so a reload of `/` (tens of
  thousands of classifications) costs the UI thread nothing. Resolving many paths indexes the
  children of wide directories (`/nix/store`) by name once (`PathFinder`) instead of scanning
  them per lookup.
- Those reconciles (and complete rescans) are budgeted per root
  (`monitor.rescan_budget_percent`, default 5% of wall time): after a pass taking `T`, the
  next waits `T × 19`, and requests arriving meanwhile are merged. Under heavy filesystem load
  FSEvents can lose history for a whole root every few seconds; unbudgeted, each loss cost a
  full home-directory scan on every core, back to back.
- The FSEvents callback queue runs at user-initiated QoS although the daemon is a background
  process: under a build on every core, a starved queue made fseventsd drop events
  (`UserDropped`), each costing a pass over the root. The callback only hands paths to a
  channel.
- Changes inside a summarized directory (`target/` during a build) re-measure it at most once
  per `monitor.summary_refresh_interval` (default 5m), or less often when re-measuring
  takes more than `monitor.rescan_budget_percent` of wall time.
- bclean's own data, cache, and runtime directories are ignored by the watcher, so its snapshot
  and database writes never feed back into the index.
- Incremental updates are saved when an IPC client needs the snapshot file (a request) and
  otherwise after `monitor.persist_interval` (default 5m) and at shutdown. The watch cursor is
  saved with the snapshot, so unsaved changes are replayed after a crash.
- History rollups (every `monitor.history_interval`, down to `monitor.history_depth`) skip
  directories under 1 MiB (the root is always recorded): they were ~96% of the rows. Rollups
  older than two days are thinned to one per root per day. The history database has one
  connection, and every operation waits its turn on an async lock: `switchy_database` fails
  an operation at once (`Database is busy`) while another holds the connection, which lost
  volume samples during every rollup.
- After any action, measure actual freed space via volume stats (APFS clones/snapshots make
  estimates fuzzy). Cleaned items' parents are reconciled, and items an action leaves in place
  (a trimmed `target/`) are rescanned, since their parent's listing does not look inside them.
- A `TRIM` classification is sized by what a trim would free: a directory holding little
  besides what the trim keeps is listed (bounded) and sized exactly, so a trimmed `target/`
  drops out of the candidates instead of being "cleaned" for zero bytes every time.
- Outer roots reconcile only after the copies from inner roots queued before them have
  landed; a copy of `~` taken before a clean, applied after `/` reconciled it, put the
  cleaned directories back.

## Dashboard

- `Engine::dashboard` builds one compact `DashboardSummary` (`bclean_model`) from the in-memory
  index, volume history, and the journal; `Request::Dashboard` serves it, and the TUI, `bclean
  status`, and the bmux plugin all render the same numbers. Paths inside nested roots are taken
  from the deepest root and counted once.
- "Safe now" is exactly what `SelectSpec::safe()` picks (stale items of automatic rules), so
  the number matches what `c` plans; the idle window decides what counts as stale. Each item
  gets one verdict for every window (`safe`, `in use`, `recent`, `review`, with a note: what
  uses it, what forced it stale, why it needs a decision), so the summary carries the safe
  total of every window (`ReclaimSummary::windows`): the picker (`i`) shows them, and a new
  window's total shows at once while the summary is recomputed. `c` never plans from a
  summary: the backend asks `Request::SafePaths` for the current window, the same selection
  the summary counts, so a window changed a moment ago is the one cleaned. The last window
  is remembered in `tui-state.json` in the data directory.
  Automatic is opt-out: built-in rules for anything ephemeral, high-confidence, and not
  expensive to regenerate (build output, temp files, logs, package caches, dependencies) are
  `auto`; kept manual are browser and IDE caches (held open by running apps), virtualenvs
  (may hold hand-installed packages), trash, VM and container images. A user layer can set
  `[rules.<id>] auto = false`. Projects are the nearest directories holding a project
  marker (`.git`, `Cargo.toml`, `package.json`, ...), outside tool-managed trees.
- Build output of a project in use is never safe: a process doing something (at least 5% of a
  core since the previous sample; shells and programs left open don't count) works in the
  project, or any process works inside the item or runs a program from it. A program run from
  the item that the clean keeps (a trimmed `target/` keeps `release/*`) does not count: tools
  built in their own repository and run from there all day kept it in use for good. A process
  started since the previous sample counts only if it used the CPU (a polling loop's `sleep`
  does not).
- Volume composition matches roots to volumes by device id; the forecast is a least-squares
  trend over the last 7 days of samples (shown after 6 hours of history).
- A summary over half a million directories and ~30k items takes ~0.3 s: process paths are
  indexed (one range lookup per item instead of comparing each with every process), project
  roots come from the in-memory tree, not the filesystem, and project lookups walk parent
  links. The largest items are listed whatever their status (the biggest space matters on a
  full disk); trimmed items left at zero bytes are not listed. Growth lists the directory that
  explains the growth, not every ancestor rollups recorded.
- A summary lists the roots it should cover but could not (`loading`: a daemon that just
  started, or a root whose tree is out). The TUI keeps showing the last summary that covered
  them, marked as such, instead of a half-empty one, and starts from the last complete
  summary of the previous session (`tui-dashboard.json`) until a current one arrives. The
  daemon backend shows the browsed root's saved snapshot from disk at once (a fraction of a
  second) while the daemon is still loading and classifying it.
- Refreshes re-classify with the tree back in place, so readers never wait on (or leave out) a
  root for the seconds classification of a busy subtree takes. Classification answers
  repository roots and `.gitignore` absence from the tree's listings and memoizes the pattern
  lists per directory, keyed by path bytes: classifying a 4M-entry home index went from about
  100 s to about 50 s, nearly all of it spent on the filesystem and path comparisons before.
- TUI backends refresh the summary on tree, volume, and alert events, at most every 2 seconds,
  and right away when the user asks (a new window cuts the pause short).
  Plain `bclean` opens it (`tui.start_view`), with the browser rooted at the index root holding
  the current directory so every dashboard row can drill into it.

## TUI views

- Eight views, switched with the number keys or the clickable view bar: Overview (the
  dashboard), Files (the browser and its lenses), Map, Types, Age, Flame, Timeline, Review.
  Every view but the overview shows one shared scope, the browser's current directory:
  zooming the map into a folder and switching to Types shows that folder's types. The last
  view, map style and colors, and review decisions are remembered in `tui-state.json`.
- Map: a squarified treemap (`layout::squarify`) of the scope, labeled tiles with directory
  title rows or dense half-block "cushions" (`z`), 1–4 levels deep (`d`), colored by status,
  file type, kind, or age (`m`). Children too small to see fold into one "N small" tile.
  Status colors come from `Request::Statuses`: every reclaimable item under a directory with
  the verdict the dashboard gives it (`Engine::statuses`); paths inside an item take its
  status, directories holding items a tint of the largest one's. Flame: an icicle chart of the
  same data (`layout::partition`); arrows walk parent, largest child, and siblings.
- Types and Age come from one pass over the scope's subtree in the UI (`analysis::analyze`):
  bytes and largest files per extension and family, and per child per modification-age
  bucket. Summarized directories (never listed by file) are counted apart. Subtrees over 150k
  entries are analyzed on a worker thread; live tree updates re-run it at most every 10 s.
- Timeline: `Request::SizeHistory` returns the rollup series of the scope and its largest
  subfolders plus the journal's cleans; the chart stacks the subfolders (the rest is
  "other"), marks cleans, and reads out what changed at a point or across a dragged range.
- Review: the items under the scope that are not safe yet (needs review, used recently),
  largest first, one decision at a time: clean, keep for 30 days, never ask, or skip.
  Decisions live in the UI state file, not the config.
- Mouse-first: renderers register a target for every interactive rectangle as they paint
  (`hits`), and the same rectangle goes into bmux's interaction scene with a role, so the
  terminal shows a hand over rows, tabs, and buttons and resize arrows over dividers. Input
  is routed against the last painted frame, topmost first. Clicks select, double clicks open
  or zoom, right clicks open a context menu, the wheel scrolls lists and zooms the map and
  flame chart, dividers and timeline ranges drag, shift- and ctrl-clicks mark rows. Key hints,
  breadcrumbs, the idle-window chip, and plan-review buttons are clickable.

## Daemon

- `bclean` connects to the daemon and spawns it detached if absent; version handshake restarts
  stale daemons. A daemon asked to shut down stops listening at once, cancels running scans,
  refreshes, and reconciles (a root whose update was cancelled is not saved: its snapshot and
  cursor on disk stay consistent and the changes are replayed), and saves the rest. Its
  replacement waits for the data-directory lock up to 5 minutes, giving up early if another
  daemon starts listening, and the client waits as long as the replacement runs. `bclean watch` runs the same engine in the foreground; `--no-daemon` does a
  standalone scan.
- Unix socket (macOS/Linux) / named pipe (Windows), newline-delimited JSON frames.
- `bclean service install` registers launchd / systemd `--user` / Task Scheduler.
- The daemon runs at background CPU priority (nice 10, below-normal on Windows), whether
  installed as a service or spawned by a client (`daemon.background_priority`, default on).
  Disk I/O is not throttled process-wide, because user-requested deletions run in the daemon.
  Watcher-driven work (change batches, reconciles, re-measurements) runs on threads moved to
  the background band (`bclean_scan::priority`: `PRIO_DARWIN_BG` on macOS, which also means
  efficiency cores and throttled I/O; background mode on Windows; `SCHED_BATCH` on Linux):
  nice barely matters on macOS, where scheduling follows the thread's QoS.
- `bclean status` shows full scans, incremental refreshes, and reconciles per root since the
  daemon started: after the initial scan, full scans should stay flat while refreshes climb.

## Configuration

Rules, policies, and alerts are keyed maps so layers compose (a user layer can set
`[rules.cargo_target] auto = false` to tweak a built-in). Layers: built-in catalog →
`~/.config/bclean/config.toml` → `<project>/.bclean.toml`. Lua scripting is a future layer and
rules-engine implementation.

## Safety

Deletion is a work-stealing parallel traversal (every subdirectory is a task; on Unix,
`openat`/`unlinkat` relative to directory handles with `O_NOFOLLOW`). It counts removed
entries against the index's entry count for the target, so progress advances within one huge
item (a `target/` directory) and cancellation stops between entries.

Never-touch list; skip busy targets (lock files, processes with cwd inside); per-run budgets;
battery/idle conditions; every action journaled; `bclean undo` for reversible actions; new
policies default to `SHADOW` mode.

## Phases

0. Scaffold. 1. Scanner + tree + benches. 2. Config/catalog/rules/staleness/actions + `ls`,
`explain`, `clean`. 3. TUI. 4. Index + daemon + IPC. 5. Watchers + alerts. 6. Policies.
7. bmux plugin, service install, MFT, history UI. 8. Lua.
