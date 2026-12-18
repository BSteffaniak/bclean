# bclean bmux plugin

A [bmux](https://github.com/BSteffaniak/bmux) plugin (`id = "bclean"`) that surfaces bclean
disk-pressure status and alerts inside bmux:

- **`bclean status`**: daemon, volume, and alert details (plus alerts raised since the last check)
- **`bclean segment`**: a compact status segment such as `◕ 87% /  ⚠ 2`, using the most pressured
  monitored volume, colored by threshold with `--ansi`
- **`bclean ack-alerts`**: acknowledge every active alert
- **`bclean open`**: open a pane running the `bclean` TUI (through the `bmux.tabs` service)
- **Tab bar**: the same segment as a `bmux.tab_bar` status item, plus a toast for each new alert,
  published by the background monitor.

The plugin never starts the bclean daemon unless you set `autostart = true`. While the daemon is
down the segment shows a dim `◌ bclean` (or nothing, with `offline_indicator = false`), and the
plugin keeps retrying with exponential backoff.

## Install

The plugin is written against bmux's plugin author API: its manifest is generated from
`bpdl/bclean.bpdl`, and bmux's plugin packager (`scripts/package-plugin.py` in a bmux checkout)
builds the loadable library from this crate. A plain `cargo build` produces only an rlib. bmux
discovers plugin manifests (`plugin.toml`) under `<bmux data dir>/plugins/` and under any directory
listed in `plugins.search_paths`. Third-party plugins are discovered but stay disabled until you
enable them.

### With the install script

```sh
plugins/bmux-plugin/scripts/install.sh --release --bmux-dir ~/GitHub/bmux
```

This packages `bclean_bmux_plugin`, copies the library to `<bmux data dir>/plugins/bclean/` and
writes `plugin.toml` there: the manifest embedded in the library plus an absolute `entry` path.
`--bmux-dir` names a bmux checkout at the revision this repository's `Cargo.lock` uses (default:
`$BMUX_SRC`, else `../bmux` next to this repository); the packager needs Python 3.11. The bmux data
dir is `$BMUX_DATA_DIR`, or `~/Library/Application Support/bmux` (macOS), `$XDG_DATA_HOME/bmux` /
`~/.local/share/bmux` (Linux), `%APPDATA%\bmux` (Windows). Use `--print-path` to see the target and
`--force` to overwrite. The script does not touch your bmux config.

### Manually

```sh
python3 ~/GitHub/bmux/scripts/package-plugin.py \
  --implementation-manifest plugins/bmux-plugin/Cargo.toml --component backend --build --release
# prints the built library's path; then, in a directory bmux searches:
mkdir -p ~/bmux-plugins/bclean && cp <library> ~/bmux-plugins/bclean/
{ echo 'entry = "/home/you/bmux-plugins/bclean/libbclean_bmux_plugin.so"'
  python3 ~/GitHub/bmux/scripts/package-plugin.py --declaration-of <library> | grep -v '^entry '
} > ~/bmux-plugins/bclean/plugin.toml
```

and add `~/bmux-plugins` to `plugins.search_paths`.

### Enable

In your bmux config (`bmux config path` prints its location):

```toml
[plugins]
enabled = ["bclean"]
# search_paths = ["~/bmux-plugins"]   # only for a manual install outside the data dir
```

Restart the bmux server (`bmux server stop`; it starts again on the next attach) so the plugin is
activated and its background monitor starts. Check it with:

```sh
bmux plugin list          # shows: bclean [enabled] - bclean (0.1.0)
bmux plugin doctor
bmux bclean status
```

The plugin must be packaged against the same bmux plugin SDK as your bmux binary. Repackage it
after upgrading bmux.

## Keybindings

The plugin does not claim any keys. Bind its commands yourself:

```toml
[keybindings.global]
"ctrl+alt+o" = "plugin:bclean:open"
"ctrl+alt+b" = "plugin:bclean:status"
"ctrl+alt+a" = "plugin:bclean:ack-alerts"
```

From a keybinding, `status`, `ack-alerts`, and `open` report through a one-line command status
message instead of writing to the terminal.

## Shell prompt / external status bars

`bclean segment` prints the segment, so you can use it anywhere that runs a command, for example in
a zsh prompt:

```sh
RPROMPT='$(bmux bclean segment --ansi 2>/dev/null)'
```

## Settings

All settings are optional and live in the bmux config:

```toml
[plugins.settings."bclean"]
socket = "~/run/bclean.sock"   # daemon socket / pipe name; default: bclean's daemon.socket,
                               # then <bclean runtime dir>/bclean.sock (\\.\pipe\bclean-<user> on Windows)
autostart = false              # start `bclean daemon run` when the daemon is down
daemon_exe = "bclean"          # executable used for autostart
monitor = true                 # run the background monitor inside the bmux server
warning_percent = 80           # yellow at or above this usage
critical_percent = 90          # bold red at or above this usage
volumes = []                   # mount points to consider; empty = all volumes the daemon reports
show_when_ok = true            # show the volume even below the warning threshold
offline_indicator = true       # dim "◌ bclean" while the daemon is unreachable
show_reclaimable = true        # append "♻ 61.2 GiB" (safe to clean now) once it reaches 1 GiB
tab_bar = true                 # mirror the segment to bmux's tab bar (status item id "disk")
notify = true                  # toast new alerts in the tab bar and queue them for the next `status`
open_program = "bclean"        # what `open` runs
open_args = []
open_layout = "SPLIT_VERTICAL" # SPLIT_VERTICAL | SPLIT_HORIZONTAL | FLOATING (lowercase also accepted)
refresh_secs = 30              # full refresh interval while connected
retry_min_secs = 2             # reconnect backoff start
retry_max_secs = 60            # reconnect backoff cap
```

Invalid settings make commands fail with a usage error. During activation they disable the monitor
with a message in the bmux server log; they never abort bmux startup.

## How it works

- **Flavor:** one `bmux_plugin_sdk::author::Plugin` (`bmux_plugin_sdk::plugin!`), with its
  manifest (commands, optional capabilities and dependencies) generated from `bpdl/bclean.bpdl`.
  The commands are BPDL `cli-command`s; their synchronous bodies run on the host's blocking pool.
- **Monitor:** `activate` in the bmux server starts a `bclean-bmux-monitor` thread with its own
  current-thread Tokio runtime. It connects through `bclean_client` (no autostart by default), sends
  `Status`, `Volumes`, `Alerts`, and `Dashboard` (for the reclaimable amount), then `Subscribe { topics: [Volumes, Alerts] }`. A reader task
  forwards pushed events over a channel, a separate connection does a full refresh every
  `refresh_secs`, and on disconnect it marks the state offline and retries with backoff.
  `deactivate` stops and joins the thread. A one-shot CLI command gets a fresh plugin instance of
  its own, which starts no monitor.
- **Commands** read the monitor's state when they run on the instance that runs it. Otherwise (for
  example `bmux bclean ...` run from a shell) they make one short-lived query. `ack-alerts` sends `Alerts` and then one `AckAlert { key }` per alert.
- **`open`** calls the `bmux.tabs` typed service (`tabs-commands/launch-pane`, or
  `create-floating-pane`) through the generated `bmux_tabs_plugin_api` request types. The plugin
  declares `bmux.tabs.write` as an optional capability and `bmux.tabs` as an optional dependency.
  The dynamic library links its own copy of `bmux_plugin`, whose service-location map the host
  never fills, so `open` marks `bmux.tabs` as host-routed first (as bmux does for CLI processes).
- **Tab bar:** with `monitor` and `tab_bar` on, the monitor keeps one `bmux.tab_bar` status item
  (`id = "disk"`) in sync with the segment. It sends only changes of text or severity. Severity is
  `critical`/`warning` by the volume thresholds or the worst active alert, `info` for info-only
  alerts, and `normal` otherwise. The item is cleared when the segment is empty, or while the
  daemon is offline with `offline_indicator = false` (otherwise it shows `◌ bclean`). With
  `notify`, each newly raised or escalated alert becomes a toast (title, body, and severity from
  the alert), at most once per alert key and severity. `deactivate` stops the monitor and then
  calls `clear-status-items`. The calls run on the monitor thread through the activation's host
  services, which bmux attributes to `bclean` and closes when the activation ends. The tab-bar capabilities (`bmux.tab_bar.status.write`,
  `bmux.tab_bar.status.read`, `bmux.tab_bar.notify`) and the `bmux.tab_bar` dependency are
  optional, so the plugin still loads when the tab bar is disabled.
- **Attribution check:** the tab bar namespaces items by the caller plugin id that bmux attaches to
  each request. After its first successful `set-status-item`, the plugin calls
  `list-status-items` and continues only if the item is owned by `bclean`. If bmux attributed it to
  another id, the plugin removes the item and disables tab-bar publishing for this activation. A
  transport failure also disables it. Either way it logs one `bclean: tab-bar status and toasts
  disabled: ...` line to the bmux server's stderr. The commands keep working.

## Limitations (current bmux plugin API)

- `open` from a shell with no attached client fails with `current client has no selected session`.
  Use it from a keybinding inside an attached session.
- `bmux plugin run bclean <cmd>` prints nothing for successful commands, because bmux does not mark
  that path as a CLI invocation. Use `bmux bclean <cmd>`.
