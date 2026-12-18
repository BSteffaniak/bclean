//! The dashboard: disk usage, reclaimable data, and where it lives, from the backend's
//! [`DashboardSummary`].
//!
//! Panels with rows (by kind, biggest wins, projects, growth) take focus and drill down into
//! the browser; the rest are read-only. Wide terminals lay panels out in a grid, narrow ones
//! stack them in priority order and drop the least important when space runs out.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use bclean_model::{DashboardSummary, ItemStatus, VolumeSummary, kind_label};
use bmux_tui::composition::TextBlock;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span, Text};
use bmux_tui::text_width::{display_width, truncate_to_display_width};
use bmux_tui_components::pane::{Pane, PaneComponent, PaneState, PaneStyles};
use bmux_tui_components::sparkline::{SparklineComponent, SparklinePolicy, SparklineStyles};

use crate::app::{App, PanelKey};
use crate::backend::Backend;
use crate::format;
use crate::hits::{Split, Target};
use crate::render::{ACCENT, MUTED, SELECTED, row, styled, write};
use bmux_tui::hit::HitRole;

/// Width at which panels sit side by side.
const WIDE: u16 = 110;
/// Status and composition colors.
const SAFE_COLOR: Color = Color::Green;
const RECENT_COLOR: Color = Color::Blue;
const REVIEW_COLOR: Color = Color::Yellow;
const INDEXED: Color = Color::White;
const OUTSIDE: Color = Color::Magenta;
const OTHER_VOLUMES: Color = Color::Cyan;
const FREE: Color = Color::BrightBlack;
const SAFE: Style = Style::new().fg(SAFE_COLOR);
const IN_USE_STYLE: Style = Style::new().fg(Color::Red);
const RECENT_STYLE: Style = Style::new().fg(RECENT_COLOR);
const REVIEW: Style = Style::new().fg(REVIEW_COLOR);

/// Dashboard panels that take focus, in tab order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashPanel {
    /// Largest reclaimable items.
    #[default]
    Wins,
    /// Projects holding the most reclaimable data.
    Projects,
    /// Reclaimable bytes by kind or category.
    Kinds,
    /// Fastest-growing directories.
    Growth,
}

impl DashPanel {
    /// All focusable panels in tab order.
    pub const ALL: [Self; 4] = [Self::Wins, Self::Projects, Self::Kinds, Self::Growth];

    const fn index(self) -> usize {
        match self {
            Self::Wins => 0,
            Self::Projects => 1,
            Self::Kinds => 2,
            Self::Growth => 3,
        }
    }

    /// Next (or previous) panel.
    #[must_use]
    pub const fn cycle(self, backwards: bool) -> Self {
        let n = Self::ALL.len();
        let i = if backwards {
            (self.index() + n - 1) % n
        } else {
            (self.index() + 1) % n
        };
        Self::ALL[i]
    }
}

/// What the kinds panel groups by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashGroup {
    /// Ephemeral kind (build output, dependencies, caches, ...).
    #[default]
    Kind,
    /// Rule category / ecosystem (rust, node, xcode, ...).
    Category,
}

/// Dashboard navigation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DashState {
    /// Focused panel.
    pub focus: DashPanel,
    /// Selected row per panel.
    pub selected: [usize; 4],
    /// Grouping of the kinds panel.
    pub group: DashGroup,
    /// Growth over the last week instead of the last day.
    pub growth_week: bool,
}

impl DashState {
    /// Selected row of `panel`.
    #[must_use]
    pub const fn selected(&self, panel: DashPanel) -> usize {
        self.selected[panel.index()]
    }

    /// Moves the focused panel's selection by `delta` within `len` rows.
    pub fn move_by(&mut self, delta: isize, len: usize) {
        let slot = &mut self.selected[self.focus.index()];
        *slot = slot.saturating_add_signed(delta).min(len.saturating_sub(1));
    }

    /// Selects the first (`false`) or last (`true`) row of the focused panel.
    pub const fn jump(&mut self, end: bool, len: usize) {
        self.selected[self.focus.index()] = if end { len.saturating_sub(1) } else { 0 };
    }

    /// Clamps every selection to the summary's current row counts.
    pub fn clamp(&mut self, summary: &DashboardSummary) {
        for panel in DashPanel::ALL {
            let len = rows(summary, self, panel);
            let slot = &mut self.selected[panel.index()];
            *slot = (*slot).min(len.saturating_sub(1));
        }
    }
}

/// Rows in `panel`.
#[must_use]
pub fn rows(summary: &DashboardSummary, state: &DashState, panel: DashPanel) -> usize {
    match panel {
        DashPanel::Kinds => match state.group {
            DashGroup::Kind => summary.by_kind.len(),
            DashGroup::Category => summary.by_category.len(),
        },
        DashPanel::Wins => summary.top_items.len(),
        DashPanel::Projects => summary.projects.len(),
        DashPanel::Growth => growth(summary, state).len(),
    }
}

/// The growth list for the selected window.
#[must_use]
pub fn growth<'a>(
    summary: &'a DashboardSummary,
    state: &DashState,
) -> &'a [bclean_model::GrowthItem] {
    if state.growth_week {
        &summary.growth_week
    } else {
        &summary.growth_day
    }
}

/// `path` with the home directory abbreviated to `~`.
#[must_use]
pub fn tilde(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return if rest.as_os_str().is_empty() {
            "~".to_owned()
        } else {
            format!("~/{}", rest.display())
        };
    }
    path.display().to_string()
}

/// Draws the dashboard into `body`.
pub fn render<B: Backend>(app: &App<B>, cx: &mut PaintCx<'_, '_>, body: Rect) {
    let Some(summary) = app.dashboard.as_deref() else {
        let text = if app.tree.is_some() || app.progress.is_some() {
            "  computing the dashboard…"
        } else {
            "  loading the index…"
        };
        write(cx, row(body, 1), &styled(text, MUTED));
        return;
    };
    let state = &app.dash;
    let volumes = summary.volumes.len().clamp(1, 3);
    let disk_height = u16::try_from(volumes * 4).unwrap_or(12) + 2;
    if body.width >= WIDE {
        render_wide(app, summary, state, cx, body, disk_height);
    } else {
        render_narrow(app, summary, state, cx, body, disk_height);
    }
}

fn render_wide<B: Backend>(
    app: &App<B>,
    summary: &DashboardSummary,
    state: &DashState,
    cx: &mut PaintCx<'_, '_>,
    body: Rect,
    disk_height: u16,
) {
    let mut y = body.y;
    let take = |y: &mut u16, height: u16| {
        let height = height.min(body.bottom().saturating_sub(*y));
        let area = Rect::new(body.x, *y, body.width, height);
        *y += height;
        area
    };
    disk_panel(summary, cx, take(&mut y, disk_height));

    let kinds_rows = u16::try_from(rows(summary, state, DashPanel::Kinds)).unwrap_or(0);
    let middle = take(&mut y, kinds_rows.clamp(RECLAIM_ROWS, 10) + 2);
    let (left, right) = split(middle, 50);
    reclaim_panel(app, summary, cx, left);
    kinds_panel(app, summary, state, cx, right);

    let remaining = body.bottom().saturating_sub(y);
    let bottom_height = if remaining >= 20 { 6 } else { 0 };
    // Two resizable columns: largest items over growth, projects over activity.
    let columns = take(&mut y, remaining);
    let arrangement = app.splits.overview.arrange(columns);
    let column = |key| {
        arrangement
            .panel(&key)
            .map(|placed| placed.rect)
            .unwrap_or_default()
    };
    let (left, right) = (
        column(PanelKey::OverviewLeft),
        column(PanelKey::OverviewRight),
    );
    let lists_height = columns.height - bottom_height;
    let top = |area: Rect| Rect::new(area.x, area.y, area.width, lists_height);
    let bottom = |area: Rect| Rect::new(area.x, area.y + lists_height, area.width, bottom_height);
    items_panel(app, summary, state, cx, top(left));
    projects_panel(app, summary, state, cx, top(right));
    if bottom_height > 0 {
        growth_panel(app, summary, state, cx, bottom(left));
        activity_panel(summary, cx, bottom(right));
    }
    app.split_hits(cx, Split::Overview, columns, &arrangement);
}

fn render_narrow<B: Backend>(
    app: &App<B>,
    summary: &DashboardSummary,
    state: &DashState,
    cx: &mut PaintCx<'_, '_>,
    body: Rect,
    disk_height: u16,
) {
    // Priority order; each panel gets its preferred height while space lasts.
    let kinds_rows = u16::try_from(rows(summary, state, DashPanel::Kinds)).unwrap_or(0);
    let plan: [(u16, u8); 7] = [
        (disk_height, 0),
        (RECLAIM_ROWS + 2, 1),
        (10, 2),
        (kinds_rows.clamp(3, 6) + 2, 3),
        (7, 4),
        (6, 5),
        (5, 6),
    ];
    let mut y = body.y;
    for (height, panel) in plan {
        let available = body.bottom().saturating_sub(y);
        if available < 4 {
            break;
        }
        let area = Rect::new(body.x, y, body.width, height.min(available));
        y += area.height;
        match panel {
            0 => disk_panel(summary, cx, area),
            1 => reclaim_panel(app, summary, cx, area),
            2 => items_panel(app, summary, state, cx, area),
            3 => kinds_panel(app, summary, state, cx, area),
            4 => projects_panel(app, summary, state, cx, area),
            5 => growth_panel(app, summary, state, cx, area),
            _ => activity_panel(summary, cx, area),
        }
    }
}

const fn split(area: Rect, left_width: u16) -> (Rect, Rect) {
    let left_width = if left_width > area.width {
        area.width
    } else {
        left_width
    };
    (
        Rect::new(area.x, area.y, left_width, area.height),
        Rect::new(
            area.x + left_width,
            area.y,
            area.width - left_width,
            area.height,
        ),
    )
}

/// Draws a bordered panel and returns its inner area.
pub(crate) fn panel(cx: &mut PaintCx<'_, '_>, area: Rect, title: &str, focused: bool) -> Rect {
    if area.width < 4 || area.height < 3 {
        return Rect::new(area.x, area.y, 0, 0);
    }
    let state = Cell::new(PaneState::new(area));
    if focused {
        let mut s = state.get();
        s.interaction.focused = true;
        state.set(s);
    }
    let styles = PaneStyles {
        border: MUTED,
        focused_border: Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        ..PaneStyles::default()
    };
    let pane = PaneComponent::new(
        title.to_owned(),
        Pane::new().title(format!(" {title} ")).styles(styles),
        &state,
        TextBlock::new(Text::from_lines(Vec::new())),
    );
    cx.paint_component(&pane, area);
    Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2)
}

/// Writes `line` on row `y` of `area` if it fits.
fn line_at(cx: &mut PaintCx<'_, '_>, area: Rect, y: u16, line: &Line) {
    if y < area.height {
        write(cx, row(area, y), line);
    }
}

fn pad(text: &str, width: usize) -> String {
    let text = truncate_to_display_width(text, width);
    let fill = width.saturating_sub(display_width(&text));
    format!("{text}{}", " ".repeat(fill))
}

fn ago(at: i64, now: i64) -> String {
    format::age(u64::try_from(now - at).unwrap_or(0))
}

/// How an item status reads and looks.
const fn status_style(status: ItemStatus) -> Style {
    match status {
        ItemStatus::Safe => SAFE,
        ItemStatus::InUse => IN_USE_STYLE,
        ItemStatus::Recent => RECENT_STYLE,
        ItemStatus::Review => REVIEW,
    }
}

// ----- panels -------------------------------------------------------------------------------

/// How current the index is: the least recently updated root's last scan or refresh.
fn index_freshness(summary: &DashboardSummary) -> String {
    let updated = summary
        .roots
        .iter()
        .filter_map(|r| r.refreshed_at.max(r.scanned_at))
        .min();
    let scanning = summary.roots.iter().any(|r| r.scanning);
    match (scanning, updated) {
        (true, _) => " · scanning…".to_owned(),
        (false, Some(at)) => format!(" · updated {} ago", ago(at, summary.generated_at)),
        (false, None) => String::new(),
    }
}

fn disk_panel(summary: &DashboardSummary, cx: &mut PaintCx<'_, '_>, area: Rect) {
    let inner = panel(
        cx,
        area,
        &format!("Disk{}", index_freshness(summary)),
        false,
    );
    if summary.volumes.is_empty() {
        line_at(cx, inner, 0, &styled("no volume data", MUTED));
        return;
    }
    for (i, volume) in summary.volumes.iter().take(3).enumerate() {
        let y = u16::try_from(i * 4).unwrap_or(u16::MAX);
        volume_rows(volume, cx, inner, y);
    }
}

fn volume_rows(volume: &VolumeSummary, cx: &mut PaintCx<'_, '_>, inner: Rect, y: u16) {
    if y >= inner.height {
        return;
    }
    let stats = &volume.stats;
    let used = stats.used();
    #[allow(clippy::cast_precision_loss)] // a percentage
    let percent = used as f64 * 100.0 / stats.total.max(1) as f64;
    let mut label = vec![
        Span::styled(
            stats.mount_point.clone(),
            Style::new().add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  {} of {} used ({percent:.0}%)",
            format::size(used),
            format::size(stats.total)
        )),
        Span::styled(
            format!("  ·  {} free", format::size(stats.available)),
            if percent >= 90.0 {
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            },
        ),
    ];
    if let Some(purgeable) = stats.purgeable.filter(|p| *p > 0) {
        label.push(Span::styled(
            format!(" (+{} purgeable)", format::size(purgeable)),
            MUTED,
        ));
    }
    line_at(cx, inner, y, &Line::from_spans(label));

    // Composition of the whole capacity, in the terms of the Reclaimable panel.
    let segments: Vec<(u64, Color, &str)> = [
        (volume.safe_on_volume(), SAFE_COLOR, "safe"),
        (volume.active_on_volume(), RECENT_COLOR, "in use/recent"),
        (volume.review_on_volume(), REVIEW_COLOR, "review"),
        (volume.indexed_kept(), INDEXED, "other files"),
        (volume.outside_index(), OUTSIDE, "unindexed"),
        (volume.other_volumes(), OTHER_VOLUMES, "other APFS volumes"),
        (stats.available, FREE, "free"),
    ]
    .into_iter()
    .filter(|&(bytes, _, _)| bytes > 0)
    .collect();
    if y + 1 < inner.height {
        stacked_bar(&segments, cx, row(inner, y + 1));
    }
    let mut legend = Vec::new();
    for (bytes, color, name) in segments {
        legend.push(Span::styled("■ ", Style::new().fg(color)));
        legend.push(Span::raw(format!("{name} {}  ", format::size(bytes))));
    }
    line_at(cx, inner, y + 2, &Line::from_spans(legend));

    if y + 3 < inner.height {
        trend_row(volume, cx, row(inner, y + 3));
    }
}

/// The growth forecast after a volume's label.
fn forecast(volume: &VolumeSummary) -> Vec<Span> {
    match (volume.growth_per_day, volume.full_in_secs) {
        (Some(rate), Some(full)) if rate > 0 => vec![
            Span::styled(
                format!("  +{}/day", format::size(rate.unsigned_abs())),
                MUTED,
            ),
            Span::styled(
                format!(", full in ~{}", format::age(full)),
                if full < 7 * 86_400 {
                    Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
                } else if full < 30 * 86_400 {
                    REVIEW
                } else {
                    MUTED
                },
            ),
        ],
        (Some(rate), _) if rate < 0 => vec![Span::styled(
            format!("  −{}/day (shrinking)", format::size(rate.unsigned_abs())),
            SAFE,
        )],
        (Some(_), _) => vec![Span::styled("  steady", MUTED)],
        (None, _) => vec![Span::styled("  collecting history for a forecast", MUTED)],
    }
}

/// A one-row bar split proportionally into colored segments.
fn stacked_bar(segments: &[(u64, Color, &str)], cx: &mut PaintCx<'_, '_>, area: Rect) {
    let total: u64 = segments.iter().map(|s| s.0).sum::<u64>().max(1);
    let width = u64::from(area.width);
    let mut spans = Vec::new();
    let mut used = 0u64;
    let mut acc = 0u64;
    for (i, (bytes, color, _)) in segments.iter().enumerate() {
        acc += bytes;
        // Cumulative rounding keeps the bar exactly `width` cells wide.
        let end = if i + 1 == segments.len() {
            width
        } else {
            (acc * width + total / 2) / total
        };
        let cells = usize::try_from(end.saturating_sub(used)).unwrap_or(0);
        used = end.max(used);
        if cells > 0 {
            spans.push(Span::styled("█".repeat(cells), Style::new().fg(*color)));
        }
    }
    write(cx, area, &Line::from_spans(spans));
}

fn trend_row(volume: &VolumeSummary, cx: &mut PaintCx<'_, '_>, area: Rect) {
    let label = if volume.trend_span_secs == 0 {
        "used, history starts now ".to_owned()
    } else {
        format!("used, last {} ", format::age(volume.trend_span_secs))
    };
    let label_width = u16::try_from(display_width(&label)).unwrap_or(5);
    write(
        cx,
        Rect::new(area.x, area.y, label_width, 1),
        &styled(label, MUTED),
    );
    let spark_width = u16::try_from(volume.trend.len())
        .unwrap_or(60)
        .min(area.width.saturating_sub(label_width + 32))
        .max(8);
    // Relative to the window's minimum, so changes are visible on a mostly full disk.
    let min = volume.trend.iter().copied().min().unwrap_or(0);
    let samples: Vec<u64> = volume.trend.iter().map(|v| v - min + 1).collect();
    let styles = SparklineStyles {
        normal: Style::new().fg(ACCENT),
        latest: Style::new().fg(Color::BrightWhite),
        ..SparklineStyles::default()
    };
    cx.paint_component(
        &SparklineComponent::new("trend", &samples)
            .policy(SparklinePolicy::bare())
            .styles(styles),
        Rect::new(area.x + label_width, area.y, spark_width, 1),
    );
    let x = area.x + label_width + spark_width;
    write(
        cx,
        Rect::new(x, area.y, area.right().saturating_sub(x), 1),
        &Line::from_spans(forecast(volume)),
    );
}

/// Rows the reclaimable panel needs.
const RECLAIM_ROWS: u16 = 8;

/// What "clean safe" takes, at which idle window, and why the rest is not safe.
fn reclaim_panel<B: Backend>(
    app: &App<B>,
    summary: &DashboardSummary,
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
) {
    let r = &summary.reclaimable;
    let inner = panel(cx, area, "Safe to clean", false);
    // The window just chosen may not be the one this summary was computed for yet; its safe
    // total is known either way.
    let current = summary.safe_after_secs == app.safe_after;
    let (safe, safe_items) = if current {
        (Some(r.safe), r.safe_items)
    } else {
        r.windows
            .iter()
            .find(|w| w.safe_after_secs == app.safe_after)
            .map_or((None, 0), |w| (Some(w.bytes), w.items))
    };
    let headline = safe.map_or_else(
        || Line::from_spans(vec![Span::styled("…", SAFE)]),
        |bytes| {
            Line::from_spans(vec![
                Span::styled(format::size(bytes), SAFE.add_modifier(Modifier::BOLD)),
                Span::styled(
                    format!(
                        " in {} item{}",
                        format::count(safe_items),
                        if safe_items == 1 { "" } else { "s" }
                    ),
                    SAFE,
                ),
                Span::styled(if bytes > 0 { "   c review" } else { "" }, MUTED),
            ])
        },
    );
    line_at(cx, inner, 0, &headline);
    if inner.height > 1 {
        app.hit(cx, row(inner, 0), Target::char('c'), HitRole::Action);
        app.hit(cx, row(inner, 1), Target::IdleWindow, HitRole::Action);
    }
    line_at(
        cx,
        inner,
        1,
        &Line::from_spans(vec![
            Span::styled("idle ", MUTED),
            Span::styled(
                crate::app::safe_after_label(app.safe_after),
                Style::new()
                    .fg(Color::BrightYellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                if current {
                    "   i change"
                } else {
                    "   recomputing…"
                },
                MUTED,
            ),
        ]),
    );
    let dim = |style: Style| if current { style } else { MUTED };
    let breakdown = [
        (r.in_use, "in use", "a process uses it", IN_USE_STYLE),
        (r.recent, "used recently", "within the window", RECENT_STYLE),
        (r.review(), "needs review", "not automatic", REVIEW),
    ];
    for (offset, (bytes, name, why, style)) in breakdown.into_iter().enumerate() {
        let y = 3 + u16::try_from(offset).unwrap_or(0);
        line_at(
            cx,
            inner,
            y,
            &Line::from_spans(vec![
                Span::styled(format!("{name:<14}"), dim(style)),
                Span::styled(format!("{:>10}", format::size(bytes)), dim(style)),
                Span::styled(format!("  {why}"), MUTED),
            ]),
        );
    }
    line_at(
        cx,
        inner,
        7,
        &styled(
            format!(
                "{:<14}{:>10}  in {} items",
                "reclaimable",
                format::size(r.total),
                format::count(r.items)
            ),
            MUTED,
        ),
    );
}

/// Highlights the selected row of a focused panel (and the row under the pointer).
fn row_style<B: Backend>(
    app: &App<B>,
    panel: DashPanel,
    index: usize,
    focused: bool,
    selected: bool,
) -> Style {
    if focused && selected {
        SELECTED
    } else if app.hovered(&Target::DashRow(panel, index)) {
        Style::new().bg(Color::Indexed(237))
    } else {
        Style::new()
    }
}

/// First visible row so `selected` stays in view.
const fn scroll(selected: usize, visible: usize) -> usize {
    if visible == 0 || selected < visible {
        0
    } else {
        selected + 1 - visible
    }
}

/// A bar of `bytes` out of `max` with its `safe` part first, in green.
fn split_bar(bytes: u64, safe: u64, max: u64, cx: &mut PaintCx<'_, '_>, area: Rect, style: Style) {
    let width = u64::from(area.width);
    let max = max.max(1);
    let cells = |b: u64| usize::try_from((b * width).div_ceil(max)).unwrap_or(0);
    let total = cells(bytes).max(usize::from(bytes > 0));
    let safe_cells = cells(safe.min(bytes)).min(total);
    let spans = vec![
        Span::styled("█".repeat(safe_cells), style.fg(SAFE_COLOR)),
        Span::styled("█".repeat(total - safe_cells), style.fg(REVIEW_COLOR)),
    ];
    cx.fill(crate::render::rect_local(area), " ", style);
    write(cx, area, &Line::from_spans(spans));
}

fn kinds_panel<B: Backend>(
    app: &App<B>,
    summary: &DashboardSummary,
    state: &DashState,
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
) {
    let focused = state.focus == DashPanel::Kinds;
    let title = match state.group {
        DashGroup::Kind => "By kind · green is safe (v: by ecosystem)",
        DashGroup::Category => "By ecosystem · green is safe (v: by kind)",
    };
    let inner = panel(cx, area, title, focused);
    let rows: Vec<(String, u64, u64)> = match state.group {
        DashGroup::Kind => summary
            .by_kind
            .iter()
            .map(|b| (kind_label(b.kind).to_owned(), b.bytes, b.safe))
            .collect(),
        DashGroup::Category => summary
            .by_category
            .iter()
            .map(|b| {
                (
                    b.category
                        .clone()
                        .unwrap_or_else(|| "uncategorized".to_owned()),
                    b.bytes,
                    b.safe,
                )
            })
            .collect(),
    };
    if rows.is_empty() {
        line_at(cx, inner, 0, &styled("nothing reclaimable found", MUTED));
        return;
    }
    let max = rows.iter().map(|r| r.1).max().unwrap_or(1);
    let visible = usize::from(inner.height);
    let selected = state.selected(DashPanel::Kinds);
    let first = scroll(selected, visible);
    let label_width = 17u16.min(inner.width / 3);
    let numbers = 27u16;
    let bar_width = inner.width.saturating_sub(label_width + numbers + 1);
    for (offset, (index, (label, bytes, safe))) in rows
        .iter()
        .enumerate()
        .skip(first)
        .take(visible)
        .enumerate()
    {
        let y = u16::try_from(offset).unwrap_or(u16::MAX);
        let line_area = row(inner, y);
        let style = row_style(app, DashPanel::Kinds, index, focused, index == selected);
        cx.fill(crate::render::rect_local(line_area), " ", style);
        app.hit(
            cx,
            line_area,
            Target::DashRow(DashPanel::Kinds, index),
            HitRole::ListItem,
        );
        write(
            cx,
            Rect::new(line_area.x, line_area.y, label_width, 1),
            &styled(pad(label, usize::from(label_width) - 1), style),
        );
        if bar_width >= 4 {
            split_bar(
                *bytes,
                *safe,
                max,
                cx,
                Rect::new(line_area.x + label_width, line_area.y, bar_width, 1),
                style,
            );
        }
        let x = line_area.x + label_width + bar_width + 1;
        write(
            cx,
            Rect::new(x, line_area.y, line_area.right().saturating_sub(x), 1),
            &Line::from_spans(vec![
                Span::styled(format!("{:>10}", format::size(*bytes)), style),
                if *safe > 0 {
                    Span::styled(
                        format!("  safe {:>9}", format::size(*safe)),
                        if focused && index == selected {
                            style
                        } else {
                            SAFE
                        },
                    )
                } else {
                    Span::styled(format!("  {:>14}", "—"), style.patch(MUTED))
                },
            ]),
        );
    }
}

/// The largest reclaimable items and where each stands; the selected one's note (what uses
/// it, why it needs review) on the last row.
fn items_panel<B: Backend>(
    app: &App<B>,
    summary: &DashboardSummary,
    state: &DashState,
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
) {
    let focused = state.focus == DashPanel::Wins;
    let inner = panel(cx, area, "Largest items", focused);
    if summary.top_items.is_empty() {
        line_at(cx, inner, 0, &styled("nothing reclaimable found", MUTED));
        return;
    }
    let selected = state.selected(DashPanel::Wins);
    let note = summary
        .top_items
        .get(selected)
        .and_then(|i| i.note.as_ref())
        .filter(|_| focused && inner.height > 3);
    let visible = usize::from(inner.height) - usize::from(note.is_some());
    let first = scroll(selected, visible);
    let width = usize::from(inner.width);
    for (offset, (index, item)) in summary
        .top_items
        .iter()
        .enumerate()
        .skip(first)
        .take(visible)
        .enumerate()
    {
        let y = u16::try_from(offset).unwrap_or(u16::MAX);
        let is_selected = focused && index == selected;
        let style = row_style(app, DashPanel::Wins, index, focused, index == selected);
        app.hit(
            cx,
            row(inner, y),
            Target::DashRow(DashPanel::Wins, index),
            HitRole::ListItem,
        );
        let mark = if app.marked.contains(&item.path) {
            Span::styled("● ", style.fg(Color::Yellow))
        } else {
            Span::styled("  ", style)
        };
        let tag = item
            .category
            .clone()
            .unwrap_or_else(|| kind_label(item.kind).to_owned());
        let idle = match item.status {
            ItemStatus::InUse => String::new(),
            _ => item
                .idle_secs
                .map_or_else(String::new, |s| format!("idle {}", format::age(s))),
        };
        let size = format!("{:>9}  ", format::size(item.size));
        let status = format!("{:<8}", item.status.label());
        let right = format!(" {tag:>9} {idle:>9}");
        let path_width = width.saturating_sub(
            2 + display_width(&size) + display_width(&status) + display_width(&right),
        );
        let path = format::truncate_left(&tilde(&item.path), path_width);
        cx.fill(crate::render::rect_local(row(inner, y)), " ", style);
        line_at(
            cx,
            inner,
            y,
            &Line::from_spans(vec![
                mark,
                Span::styled(size, style.add_modifier(Modifier::BOLD)),
                Span::styled(
                    status,
                    if is_selected {
                        style
                    } else {
                        status_style(item.status)
                    },
                ),
                Span::styled(pad(&path, path_width), style),
                Span::styled(right, if is_selected { style } else { MUTED }),
            ]),
        );
    }
    if let Some(note) = note {
        let y = inner.height - 1;
        let text = format!("↳ {}: {note}", summary.top_items[selected].status.label());
        line_at(
            cx,
            inner,
            y,
            &styled(
                truncate_to_display_width(&text, width),
                status_style(summary.top_items[selected].status),
            ),
        );
    }
}

/// Short names for project directories: the directory name, and for names shared by
/// several (worktrees of one repository), the nearest ancestor that tells it apart
/// (`api · lob-fix`).
#[must_use]
pub fn project_labels(paths: &[&Path]) -> Vec<String> {
    let parts: Vec<Vec<String>> = paths
        .iter()
        .map(|p| {
            p.components()
                .rev()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect()
        })
        .collect();
    let name = |i: usize| parts[i].first().cloned().unwrap_or_default();
    (0..paths.len())
        .map(|i| {
            let same: Vec<usize> = (0..paths.len())
                .filter(|&j| j != i && name(j) == name(i))
                .collect();
            if same.is_empty() {
                return name(i);
            }
            let unique_at = (1..parts[i].len()).find(|&depth| {
                same.iter()
                    .all(|&j| parts[j].get(depth) != parts[i].get(depth))
            });
            unique_at.map_or_else(
                || paths[i].display().to_string(),
                |depth| format!("{} · {}", name(i), parts[i][depth]),
            )
        })
        .collect()
}

fn projects_panel<B: Backend>(
    app: &App<B>,
    summary: &DashboardSummary,
    state: &DashState,
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
) {
    let focused = state.focus == DashPanel::Projects;
    let inner = panel(cx, area, "Projects", focused);
    if summary.projects.is_empty() {
        line_at(
            cx,
            inner,
            0,
            &styled("no projects with reclaimable data", MUTED),
        );
        return;
    }
    let paths: Vec<&Path> = summary.projects.iter().map(|p| p.path.as_path()).collect();
    let labels = project_labels(&paths);
    let visible = usize::from(inner.height);
    let selected = state.selected(DashPanel::Projects);
    let first = scroll(selected, visible);
    let width = usize::from(inner.width);
    for (offset, (index, project)) in summary
        .projects
        .iter()
        .enumerate()
        .skip(first)
        .take(visible)
        .enumerate()
    {
        let y = u16::try_from(offset).unwrap_or(u16::MAX);
        let is_selected = focused && index == selected;
        let style = row_style(app, DashPanel::Projects, index, focused, index == selected);
        app.hit(
            cx,
            row(inner, y),
            Target::DashRow(DashPanel::Projects, index),
            HitRole::ListItem,
        );
        let all_marked = project.paths.iter().all(|p| app.marked.contains(p));
        let mark = if all_marked && !project.paths.is_empty() {
            Span::styled("● ", style.fg(Color::Yellow))
        } else {
            Span::styled("  ", style)
        };
        let size = format!(" {:>9}", format::size(project.bytes));
        let safe = if project.safe > 0 {
            format!("  safe {:>9}  ", format::size(project.safe))
        } else {
            "  ".to_owned()
        };
        let name_width = 24.min(width / 3);
        let rest =
            width.saturating_sub(2 + name_width + display_width(&size) + display_width(&safe));
        let label = &labels[index];
        cx.fill(crate::render::rect_local(row(inner, y)), " ", style);
        line_at(
            cx,
            inner,
            y,
            &Line::from_spans(vec![
                mark,
                Span::styled(pad(label, name_width), style.add_modifier(Modifier::BOLD)),
                Span::styled(size, style),
                Span::styled(safe, if is_selected { style } else { SAFE }),
                Span::styled(
                    truncate_to_display_width(&project.entries.join(", "), rest),
                    if is_selected { style } else { MUTED },
                ),
            ]),
        );
    }
}

fn growth_panel<B: Backend>(
    app: &App<B>,
    summary: &DashboardSummary,
    state: &DashState,
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
) {
    let focused = state.focus == DashPanel::Growth;
    let title = if state.growth_week {
        "Grew · 7 days (w: 24h)"
    } else {
        "Grew · 24 hours (w: 7d)"
    };
    let inner = panel(cx, area, title, focused);
    let items = growth(summary, state);
    if items.is_empty() {
        line_at(cx, inner, 0, &styled("no growth recorded yet", MUTED));
        return;
    }
    let visible = usize::from(inner.height);
    let selected = state.selected(DashPanel::Growth);
    let first = scroll(selected, visible);
    let width = usize::from(inner.width);
    for (offset, (index, item)) in items
        .iter()
        .enumerate()
        .skip(first)
        .take(visible)
        .enumerate()
    {
        let y = u16::try_from(offset).unwrap_or(u16::MAX);
        let style = row_style(app, DashPanel::Growth, index, focused, index == selected);
        app.hit(
            cx,
            row(inner, y),
            Target::DashRow(DashPanel::Growth, index),
            HitRole::ListItem,
        );
        let delta = format!("+{:>9}  ", format::size(item.delta().unsigned_abs()));
        let path_width = width.saturating_sub(display_width(&delta));
        cx.fill(crate::render::rect_local(row(inner, y)), " ", style);
        line_at(
            cx,
            inner,
            y,
            &Line::from_spans(vec![
                Span::styled(
                    delta,
                    style.fg(if focused && index == selected {
                        Color::BrightWhite
                    } else {
                        Color::Yellow
                    }),
                ),
                Span::styled(format::truncate_left(&tilde(&item.path), path_width), style),
            ]),
        );
    }
}

fn activity_panel(summary: &DashboardSummary, cx: &mut PaintCx<'_, '_>, area: Rect) {
    let a = &summary.activity;
    let inner = panel(cx, area, "Activity", false);
    let now = summary.generated_at;
    let freed = if a.actions_week == 0 {
        styled("nothing cleaned this week", MUTED)
    } else {
        Line::from_spans(vec![
            Span::raw("freed "),
            Span::styled(
                format::size(a.freed_week),
                SAFE.add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    " this week in {} action{}",
                    a.actions_week,
                    if a.actions_week == 1 { "" } else { "s" }
                ),
                MUTED,
            ),
        ])
    };
    line_at(cx, inner, 0, &freed);
    if let Some(last) = &a.last_action {
        line_at(
            cx,
            inner,
            1,
            &styled(
                format!(
                    "last: {} {} ago{}",
                    tilde(&last.path),
                    ago(last.at, now),
                    if last.reversible {
                        " · bclean undo"
                    } else {
                        ""
                    }
                ),
                MUTED,
            ),
        );
    }
    let alerts = match (&a.top_alert, a.alerts) {
        (_, 0) => styled("no active alerts", MUTED),
        (Some(top), n) => Line::from_spans(vec![
            Span::styled(
                format!("{n} alert{}: ", if n == 1 { "" } else { "s" }),
                REVIEW.add_modifier(Modifier::BOLD),
            ),
            Span::raw(top.clone()),
        ]),
        (None, n) => styled(format!("{n} alerts"), REVIEW),
    };
    line_at(cx, inner, 2, &alerts);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panels_cycle_and_selection_clamps() {
        assert_eq!(DashPanel::Wins.cycle(false), DashPanel::Projects);
        assert_eq!(DashPanel::Wins.cycle(true), DashPanel::Growth);
        let mut state = DashState::default();
        state.move_by(5, 3);
        assert_eq!(state.selected(DashPanel::Wins), 2);
        state.move_by(-10, 3);
        assert_eq!(state.selected(DashPanel::Wins), 0);
        state.jump(true, 4);
        assert_eq!(state.selected(DashPanel::Wins), 3);
        state.clamp(&DashboardSummary::default());
        assert_eq!(state.selected(DashPanel::Wins), 0);
    }

    #[test]
    fn project_labels_tell_worktrees_apart() {
        let paths = [
            Path::new("/w/repo/.claude/worktrees/lob-fix/api"),
            Path::new("/w/repo/.claude/worktrees/st-ri/api"),
            Path::new("/w/repo/api"),
            Path::new("/w/bcode"),
        ];
        assert_eq!(
            project_labels(&paths),
            ["api · lob-fix", "api · st-ri", "api · repo", "bcode"]
        );
    }

    #[test]
    fn scroll_keeps_selection_visible() {
        assert_eq!(scroll(0, 5), 0);
        assert_eq!(scroll(4, 5), 0);
        assert_eq!(scroll(7, 5), 3);
    }
}
