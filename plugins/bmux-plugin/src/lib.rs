#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! bmux plugin surfacing bclean disk-pressure status and alerts.
//!
//! This is a bmux plugin written against the bmux plugin author API: one [`author::Plugin`]
//! whose manifest is generated from `bpdl/bclean.bpdl`, packaged as a dynamic library by bmux's
//! plugin packager. When the bmux server activates it, it starts a background
//! [`monitor::Monitor`] thread that keeps a live view of the bclean daemon (status, volumes,
//! alerts, plus a `Subscribe { Volumes, Alerts }` event stream), reconnecting with backoff while
//! the daemon is down. The monitor mirrors that view to bmux's tab bar (a status item plus toasts
//! for new alerts) through the activation's host services; see [`tab_bar`]. Commands read the
//! same view:
//!
//! * `status`: detailed report (CLI) or a one-line status message (keybinding)
//! * `segment`: the compact status segment (e.g. `◕ 87% /  ⚠ 2`), for prompts and bars
//! * `ack-alerts`: acknowledge every active alert
//! * `open`: open a pane running the `bclean` TUI through the `bmux.tabs` service

pub mod daemon;
pub mod monitor;
pub mod settings;
pub mod status;
pub mod tab_bar;

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/bclean.bpdl",
        manifest: true,
    }
}

use std::sync::{Arc, Mutex, PoisonError};

use bclean_model::AlertEvent;
use bclean_protocol::Endpoint;
use bmux_plugin::ServiceCaller as _;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::{
    COMMAND_OUTCOME_STATUS_MESSAGE_KEY, EXIT_OK, EXIT_USAGE, NativeCommandContext,
    NativeLifecycleContext, PluginCommandError, ServiceKind, record_command_outcome_metadata,
};
use bmux_tabs_plugin_api::tabs_commands::{
    self, PaneAck, PaneDirection, PaneMutationError,
    client::{CreateFloatingPaneRequest, LaunchPaneRequest},
};

use crate::monitor::{Monitor, Shared};
use crate::settings::{OpenLayout, Settings};
use crate::status::{Connection, Snapshot, Style};
use crate::tab_bar::{Publisher, ServiceTabBar, TabBar};

/// The generated plugin manifest.
pub const PLUGIN_MANIFEST: &str = declaration::PLUGIN_MANIFEST;

/// Capability required to call `bmux.tabs` mutating commands.
const TABS_WRITE: &str = "bmux.tabs.write";
/// Plugin id of the `bmux.tabs` service provider.
const BMUX_TABS: &str = "bmux.tabs";

/// The plugin instance. bmux creates one per host scope; the bmux server's runs the monitor.
#[derive(Default)]
pub struct BcleanPlugin {
    monitor: Mutex<Option<Monitor>>,
}

impl BcleanPlugin {
    /// The running monitor's shared state, if this instance runs one.
    fn shared(&self) -> Option<Arc<Shared>> {
        self.monitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|monitor| Arc::clone(monitor.shared()))
    }

    /// Runs a synchronous command `body` on the host's blocking pool, with the monitor's state,
    /// keeping the status message it records.
    async fn run(
        &self,
        cx: &Call,
        name: &'static str,
        context: NativeCommandContext,
        body: fn(Option<&Shared>, &NativeCommandContext) -> Result<i32, PluginCommandError>,
    ) -> author::Result<i32> {
        let shared = self.shared();
        cx.blocking_captured(name, move || body(shared.as_deref(), &context))
            .await?
    }
}

// One handler per command the manifest declares (BPDL `cli-command`s: raw argv, exit code).
impl declaration::Commands for BcleanPlugin {
    async fn status(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run(cx, "status", context, run_status).await
    }

    async fn segment(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run(cx, "segment", context, run_segment).await
    }

    async fn ack_alerts(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run(cx, "ack-alerts", context, run_ack).await
    }

    async fn open(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run(cx, "open", context, |_, context| run_open(context))
            .await
    }
}

impl Plugin for BcleanPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.commands::<dyn declaration::Commands>();
    }

    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        // A one-shot CLI command gets a fresh instance of its own: it queries the daemon once
        // instead of running a monitor for the length of the command.
        if cx.lifecycle().scope.cli_command.is_some() {
            return Ok(());
        }
        let native = cx.native().clone();
        let monitor =
            author::blocking("bclean-start-monitor", move || start_monitor(&native)).await?;
        *self.monitor.lock().unwrap_or_else(PoisonError::into_inner) = monitor;
        Ok(())
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        let monitor = self
            .monitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut monitor) = monitor {
            author::blocking("bclean-stop-monitor", move || {
                monitor.stop();
                // The tab bar keeps items until their owner clears them.
                monitor.shared().clear_tab_bar();
            })
            .await?;
        }
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(BcleanPlugin);

/// The monitor's live snapshot once it has reported, otherwise a one-shot query (for example
/// when the command runs in a process without the monitor).
fn snapshot(shared: Option<&Shared>, settings: &Settings, endpoint: &Endpoint) -> Snapshot {
    if let Some(shared) = shared {
        let snapshot = shared.snapshot();
        if snapshot.connection != Connection::Connecting {
            return snapshot;
        }
    }
    daemon::one_shot_snapshot(&daemon::client_options(
        endpoint.clone(),
        settings,
        settings.autostart,
    ))
}

fn take_pending(shared: Option<&Shared>) -> Vec<AlertEvent> {
    shared.map(Shared::take_pending).unwrap_or_default()
}

fn run_status(
    shared: Option<&Shared>,
    context: &NativeCommandContext,
) -> Result<i32, PluginCommandError> {
    let (settings, endpoint) = invocation_config(context)?;
    let snapshot = snapshot(shared, &settings, &endpoint);
    let pending = take_pending(shared);
    let mut details = status::render_details(&snapshot, &settings, &endpoint.to_string());
    if !pending.is_empty() {
        details.push_str("new since last check:\n");
        for alert in &pending {
            details.push_str("  ");
            details.push_str(&status::alert_line(alert));
            details.push('\n');
        }
    }
    let summary = match pending.as_slice() {
        [] => status::render_summary(&snapshot, &settings),
        [only] => format!("bclean: {}", status::alert_line(only)),
        [first, rest @ ..] => format!(
            "bclean: {} (+{} more new)",
            status::alert_line(first),
            rest.len()
        ),
    };
    report(context, details.trim_end(), &summary);
    Ok(EXIT_OK)
}

fn run_segment(
    shared: Option<&Shared>,
    context: &NativeCommandContext,
) -> Result<i32, PluginCommandError> {
    let (settings, endpoint) = invocation_config(context)?;
    let mut style = Style::Plain;
    for argument in &context.arguments {
        match argument.as_str() {
            "--ansi" | "--color" | "true" => style = Style::Ansi,
            "false" => {}
            other => {
                return Err(PluginCommandError::new(
                    EXIT_USAGE,
                    format!("segment does not accept argument '{other}'"),
                ));
            }
        }
    }
    let snapshot = snapshot(shared, &settings, &endpoint);
    let segment = status::render_segment(&snapshot, &settings, style);
    let plain = status::render_segment(&snapshot, &settings, Style::Plain);
    report(context, &segment, &plain);
    Ok(EXIT_OK)
}

fn run_ack(
    shared: Option<&Shared>,
    context: &NativeCommandContext,
) -> Result<i32, PluginCommandError> {
    let (settings, endpoint) = invocation_config(context)?;
    // Acknowledging never starts a daemon: with no daemon there is nothing to acknowledge.
    let options = daemon::client_options(endpoint, &settings, false);
    let count = daemon::block_on(async {
        let mut client = daemon::connect(&options).await?;
        daemon::ack_all(&mut client).await
    })?
    .map_err(|e| PluginCommandError::unavailable(format!("bclean: {}", daemon::describe(&e))))?;
    if let Some(shared) = shared {
        shared.clear_alerts();
    }
    let message = match count {
        0 => "bclean: no active alerts".to_owned(),
        1 => "bclean: acknowledged 1 alert".to_owned(),
        n => format!("bclean: acknowledged {n} alerts"),
    };
    report(context, &message, &message);
    Ok(EXIT_OK)
}

/// Starts the background monitor for an activation, or nothing when the settings turn it off
/// or are invalid (activation never fails: that would abort bmux startup).
fn start_monitor(context: &NativeLifecycleContext) -> Option<Monitor> {
    let settings = match Settings::from_value(context.settings.clone()) {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("bclean: invalid plugin settings, monitor disabled: {error}");
            return None;
        }
    };
    if !settings.monitor {
        return None;
    }
    let endpoint = match daemon::resolve_endpoint(&settings) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            eprintln!("bclean: cannot resolve daemon socket, monitor disabled: {error}");
            return None;
        }
    };
    let options = daemon::client_options(endpoint, &settings, settings.autostart);
    let started = if settings.tab_bar {
        // The monitor thread calls the tab bar through the activation's host services, which
        // the host attributes to this plugin and closes when the activation ends.
        let tab_bar: Box<dyn TabBar> = match context.host_service_port.clone() {
            Some(services) => Box::new(ServiceTabBar::new(services)),
            None => Box::new(ServiceTabBar::new(context.clone())),
        };
        Monitor::start_with_tab_bar(Publisher::new(tab_bar, settings.clone()), settings, options)
    } else {
        Monitor::start(settings, options)
    };
    started
        .inspect_err(|error| eprintln!("bclean: failed to start monitor: {error}"))
        .ok()
}

/// Parses this invocation's settings and resolves the daemon endpoint.
fn invocation_config(
    context: &NativeCommandContext,
) -> Result<(Settings, Endpoint), PluginCommandError> {
    let settings = Settings::from_value(context.settings.clone()).map_err(|e| {
        PluginCommandError::new(
            EXIT_USAGE,
            format!("invalid [plugins.settings.\"bclean\"]: {e}"),
        )
    })?;
    let endpoint = daemon::resolve_endpoint(&settings).map_err(PluginCommandError::failed)?;
    Ok((settings, endpoint))
}

/// Prints `cli_text` when invoked from the CLI and records `summary` as the bmux status message
/// (attach keybinding invocations must not write to stdout).
fn report(context: &NativeCommandContext, cli_text: &str, summary: &str) {
    if context.invocation_source.is_cli() {
        println!("{cli_text}");
    }
    record_command_outcome_metadata(
        COMMAND_OUTCOME_STATUS_MESSAGE_KEY,
        serde_json::Value::String(summary.to_owned()),
    );
}

/// Opens a pane running the bclean TUI through the `bmux.tabs` typed service.
fn run_open(context: &NativeCommandContext) -> Result<i32, PluginCommandError> {
    let (settings, _endpoint) = invocation_config(context)?;
    // A dynamically loaded plugin links its own copy of `bmux_plugin`, whose service-location
    // map the host never fills, so typed calls would try to load the bundled `bmux.tabs`
    // provider from disk and fail. Route it through the host like bmux does for CLI processes;
    // this never overrides a provider that is local to this process (static bundling).
    bmux_plugin::global_service_locations().mark_remote(BMUX_TABS);
    let interface_id = tabs_commands::INTERFACE_ID;
    let interface = interface_id.as_str();
    let program = settings.open_program.clone();
    let args = settings.open_args.clone();
    let result = match settings.open_layout {
        OpenLayout::SplitVertical | OpenLayout::SplitHorizontal => {
            let direction = if settings.open_layout == OpenLayout::SplitVertical {
                PaneDirection::Vertical
            } else {
                PaneDirection::Horizontal
            };
            context.call_service::<LaunchPaneRequest, Result<PaneAck, PaneMutationError>>(
                TABS_WRITE,
                ServiceKind::Command,
                interface,
                tabs_commands::OP_LAUNCH_PANE.as_str(),
                &LaunchPaneRequest {
                    session: None,
                    target: None,
                    direction,
                    name: Some("bclean".to_owned()),
                    program,
                    args,
                },
            )
        }
        OpenLayout::Floating => context
            .call_service::<CreateFloatingPaneRequest, Result<PaneAck, PaneMutationError>>(
                TABS_WRITE,
                ServiceKind::Command,
                interface,
                tabs_commands::OP_CREATE_FLOATING_PANE.as_str(),
                &CreateFloatingPaneRequest {
                    session: None,
                    target: None,
                    x: None,
                    y: None,
                    w: None,
                    h: None,
                    z: None,
                    layer: None,
                    scope: None,
                    program: Some(program),
                    args,
                },
            ),
    };
    match result {
        Ok(Ok(_ack)) => {
            let message = format!("bclean: opened {}", settings.open_program);
            report(context, &message, &message);
            Ok(EXIT_OK)
        }
        Ok(Err(error)) => Err(PluginCommandError::failed(format!(
            "bclean: could not open pane: {error:?}"
        ))),
        Err(error) => Err(PluginCommandError::unavailable(format!(
            "bclean: bmux.tabs service unavailable: {error}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parses_and_validates() {
        let manifest = bmux_plugin::PluginManifest::from_toml_str(PLUGIN_MANIFEST).unwrap();
        assert_eq!(manifest.id, "bclean");
        let names: Vec<&str> = manifest.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["status", "segment", "ack-alerts", "open"]);
        let declaration = manifest.to_declaration().unwrap();
        assert_eq!(declaration.id.as_str(), "bclean");
    }
}
