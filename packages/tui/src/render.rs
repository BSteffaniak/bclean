//! Drawing. Pure functions of [`App`] state onto a bmux [`PaintCx`].
//!
//! Only the visible rows of the current listing are ever touched; listings themselves come from
//! the [`crate::listing::ListingCache`].

use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::PathBuf;

use bclean_model::ActionSpec;
use bclean_tree::{EntryKind, NodeFlags, NodeId, Tree};
use bmux_tui::composition::TextBlock;
use bmux_tui::geometry::{Insets, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span, Text, TextWrap};
use bmux_tui::text_width::{display_width, truncate_to_display_width};
use bmux_tui_components::labeled_details::{DetailItem, LabelPlacement, LabeledDetailsComponent};
use bmux_tui_components::modal_frame::{ModalFrame, ModalFrameComponent, ModalSizing, ModalTheme};
use bmux_tui_components::pane::{Pane, PaneComponent, PaneState};
use bmux_tui_components::progress_bar::{
    ProgressBarComponent, ProgressBarPolicy, ProgressBarStyles, ProgressBarValue,
};
use bmux_tui_components::status_bar::{StatusBarComponent, StatusSegment, StatusSeverity};
use bmux_tui_components::uniform_list::UniformList;

use bmux_keyboard::KeyCode;
use bmux_tui::hit::HitRole;

use crate::app::{App, ExecState, Menu, MessageLevel, Modal, View};
use crate::backend::{ActionOverride, Backend, BackendMode, CleanPlan, ItemOutcome, PlanItem};
use crate::format;
use crate::hits::{Hits, Split, Target};
use crate::listing::{Lens, SortBy};

pub const ACCENT: Color = Color::Cyan;
pub const MUTED: Style = Style::new().fg(Color::BrightBlack);
pub const SELECTED: Style = Style::new().bg(Color::Blue).fg(Color::BrightWhite);
/// Minimum terminal width at which the explain panel docks to the right instead of a modal.
const DOCK_EXPLAIN_WIDTH: u16 = 120;

/// `percent` of `width`.
#[must_use]
pub fn percent_of(width: u16, percent: u16) -> u16 {
    u16::try_from(u32::from(width) * u32::from(percent) / 100).unwrap_or(width)
}

pub const fn rect_local(rect: Rect) -> LocalRect {
    LocalRect::terminal(rect)
}

pub fn write(cx: &mut PaintCx<'_, '_>, rect: Rect, line: &Line) {
    cx.write_line(rect_local(rect), line);
}

pub fn styled(text: impl Into<String>, style: Style) -> Line {
    Line::from_spans(vec![Span::styled(text.into(), style)])
}

pub const fn row(area: Rect, y: u16) -> Rect {
    Rect::new(area.x, area.y.saturating_add(y), area.width, 1)
}

/// Renders the whole UI.
pub fn render<B: Backend>(app: &mut App<B>, cx: &mut PaintCx<'_, '_>) {
    *app.hits.borrow_mut() = Hits::default();
    app.hit_layer.set(0);
    let full = cx.clip();
    cx.fill(rect_local(full), " ", Style::new());
    if full.width < 20 || full.height < 8 {
        write(cx, row(full, 0), &Line::raw("terminal too small"));
        app.frame_hits = app.hits.take();
        return;
    }
    let header_rows = if app.view == View::Files { 3 } else { 2 };
    let body = Rect::new(
        full.x,
        full.y + header_rows,
        full.width,
        full.height - header_rows - 2,
    );
    render_header(app, cx, full);
    match app.view {
        View::Overview => crate::dashboard::render(app, cx, body),
        _ if app.tree.is_none() => render_progress(app, cx, body),
        View::Files => render_browser(app, cx, body),
        View::Map => app.render_map(cx, body),
        View::Flame => app.render_flame(cx, body),
        View::Types => app.render_types(cx, body),
        View::Age => app.render_age(cx, body),
        View::Timeline => app.render_timeline(cx, body),
        View::Review => app.render_review(cx, body),
    }
    render_status(app, cx, row(full, full.height - 2));
    render_hints(app, cx, row(full, full.height - 1));
    let explain_modal =
        app.explain_open && app.view == View::Files && full.width < DOCK_EXPLAIN_WIDTH;
    if explain_modal {
        render_explain_modal(app, cx, full);
    }
    if let Some(modal) = app.modal.clone() {
        app.hit_layer.set(10);
        app.hit(cx, full, Target::Backdrop, HitRole::Background);
        render_modal(app, &modal, cx, full);
        app.hit_layer.set(0);
    }
    app.frame_hits = app.hits.take();
}

/// Draws clickable tabs (`label`, `target`, active) from `area.x`; returns where they end.
fn tabs<B: Backend>(
    app: &App<B>,
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
    items: &[(String, Target, bool)],
) -> u16 {
    let mut x = area.x;
    for (label, target, active) in items {
        let text = format!(" {label} ");
        let width = u16::try_from(display_width(&text)).unwrap_or(0);
        if x + width > area.right() {
            break;
        }
        let style = if *active {
            Style::new()
                .bg(ACCENT)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else if app.hovered(target) {
            Style::new().bg(Color::Indexed(238)).fg(Color::BrightWhite)
        } else {
            Style::new().fg(Color::White)
        };
        let rect = Rect::new(x, area.y, width, 1);
        write(cx, rect, &styled(text, style));
        app.hit(cx, rect, target.clone(), HitRole::Action);
        x += width;
    }
    x
}

/// Draws clickable key chips (`key`, what it does, the target clicking it acts on).
fn chips<B: Backend>(
    app: &App<B>,
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
    items: &[(&str, &str, Option<Target>)],
) {
    let mut x = area.x;
    for (key, desc, target) in items {
        let width = u16::try_from(display_width(key) + display_width(desc) + 3).unwrap_or(0);
        if x + width > area.right() {
            break;
        }
        let hovered = target.as_ref().is_some_and(|t| app.hovered(t));
        let base = if hovered {
            Style::new().bg(Color::Indexed(238))
        } else {
            Style::new()
        };
        let rect = Rect::new(x, area.y, width, 1);
        write(
            cx,
            rect,
            &Line::from_spans(vec![
                Span::styled(
                    format!(" {key}"),
                    base.fg(Color::BrightWhite).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {desc} "), base.fg(Color::BrightBlack)),
            ]),
        );
        if let Some(target) = target {
            app.hit(cx, rect, target.clone(), HitRole::Action);
        }
        x += width;
    }
}

/// The header: the title and view bar, the scope's breadcrumbs (and the file list's lens
/// tabs), and the idle window with what it makes safe.
#[allow(clippy::too_many_lines)] // three rows, each a few widgets
fn render_header<B: Backend>(app: &App<B>, cx: &mut PaintCx<'_, '_>, full: Rect) {
    let top = row(full, 0);
    let title = format!(" {} ", app.options.title);
    let title_width = u16::try_from(display_width(&title)).unwrap_or(0);
    write(
        cx,
        top,
        &Line::from_spans(vec![Span::styled(
            title,
            Style::new()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        )]),
    );
    // The idle window chip, right-aligned.
    let safe = app.dashboard.as_deref().and_then(|d| {
        d.reclaimable
            .windows
            .iter()
            .find(|w| w.safe_after_secs == app.safe_after)
            .map(|w| w.bytes)
    });
    let chip = format!(
        " idle {} · {} safe ",
        crate::app::safe_after_label(app.safe_after),
        safe.map_or_else(|| "…".to_owned(), format::size)
    );
    let chip_width = u16::try_from(display_width(&chip)).unwrap_or(0);
    let tabs_area = Rect::new(
        top.x + title_width + 1,
        top.y,
        top.width.saturating_sub(title_width + 1),
        1,
    );
    let items: Vec<(String, Target, bool)> = View::ALL
        .iter()
        .enumerate()
        .map(|(i, v)| {
            (
                format!("{} {}", i + 1, v.label()),
                Target::View(*v),
                *v == app.view,
            )
        })
        .collect();
    let end = tabs(app, cx, tabs_area, &items);
    if end + chip_width < top.right() {
        let rect = Rect::new(top.right() - chip_width, top.y, chip_width, 1);
        let style = if app.hovered(&Target::IdleWindow) {
            Style::new().bg(Color::Indexed(238)).fg(Color::BrightGreen)
        } else {
            Style::new().fg(Color::Green)
        };
        write(cx, rect, &styled(chip, style));
        app.hit(cx, rect, Target::IdleWindow, HitRole::Action);
    }

    // Second row: where we are.
    let second = row(full, 1);
    let info = view_info(app);
    let info_width = u16::try_from(display_width(&info))
        .unwrap_or(0)
        .min(second.width / 2);
    let crumbs_area = Rect::new(
        second.x + 1,
        second.y,
        second.width.saturating_sub(info_width + 2),
        1,
    );
    match (app.view, app.tree.clone()) {
        (View::Overview, _) => write(cx, crumbs_area, &overview_note(app)),
        (View::Files, Some(tree)) if app.lens.is_flat() => write(
            cx,
            crumbs_area,
            &Line::from_spans(vec![
                Span::styled(format!("{} ", app.lens.label()), Style::new().fg(ACCENT)),
                Span::styled(
                    app.lens_filter
                        .as_ref()
                        .map(|f| format!("· {} ", f.label()))
                        .unwrap_or_default(),
                    Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("across {}", tree.root_path().display()), MUTED),
            ]),
        ),
        (_, Some(tree)) => render_breadcrumbs(app, &tree, cx, crumbs_area),
        (_, None) => write(cx, crumbs_area, &styled("waiting for scan data…", MUTED)),
    }
    write(
        cx,
        Rect::new(second.right() - info_width, second.y, info_width, 1),
        &styled(
            truncate_to_display_width(&info, usize::from(info_width)),
            MUTED,
        ),
    );

    if app.view != View::Files {
        return;
    }
    let lenses: Vec<(String, Target, bool)> = Lens::ALL
        .iter()
        .filter(|l| l.available())
        .map(|l| (l.label().to_owned(), Target::Lens(*l), *l == app.lens))
        .collect();
    tabs(app, cx, row(full, 2), &lenses);
}

/// What the overview covers, and whether its numbers are current: from an earlier session,
/// or kept while the backend loads folders.
fn overview_note<B: Backend>(app: &App<B>) -> Line {
    let loading = app.dash_loading.len();
    let plural = if loading == 1 { "" } else { "s" };
    let age = app.dashboard.as_deref().map(|d| {
        format::age(u64::try_from(crate::analysis::unix_now() - d.generated_at).unwrap_or(0))
    });
    let shown_complete = app
        .dashboard
        .as_deref()
        .is_some_and(|d| d.loading.is_empty());
    let note = match (app.dash_cached, age) {
        (true, Some(age)) => Some(format!("numbers from {age} ago, updating…")),
        (false, Some(age)) if loading > 0 && shown_complete => Some(format!(
            "the daemon is loading {loading} folder{plural}; showing numbers from {age} ago"
        )),
        _ if loading > 0 => Some(format!(
            "the daemon is loading {loading} folder{plural}; numbers are partial"
        )),
        _ => None,
    };
    let mut spans = vec![Span::styled("every indexed folder", MUTED)];
    if let Some(note) = note {
        spans.push(Span::styled(" · ", MUTED));
        spans.push(Span::styled(note, Style::new().fg(Color::Yellow)));
    }
    Line::from_spans(spans)
}

/// What the second header row says on the right, per view.
fn view_info<B: Backend>(app: &App<B>) -> String {
    match app.view {
        View::Files => format!(
            "sort:{}{}  {}  {}{}",
            app.sort.by.label(),
            if app.sort.reverse { "↑" } else { "↓" },
            if app.apparent { "apparent" } else { "disk" },
            if app.show_hidden { "" } else { "no-hidden  " },
            if app.filter.is_empty() {
                String::new()
            } else {
                format!("filter:{}", app.filter)
            },
        ),
        View::Map => format!(
            "colors: {} (m) · {} (z) · depth {} (d)",
            app.map.color.label(),
            if app.map.dense { "dense" } else { "labeled" },
            app.map.depth
        ),
        View::Flame => format!("colors: {} (m)", app.map.color.label()),
        View::Types | View::Age => app.analysis.as_deref().map_or_else(String::new, |a| {
            format!(
                "{} in {} files",
                format::size(a.total),
                format::count(a.files)
            )
        }),
        View::Timeline => format!("last {} days (s)", app.timeline.days()),
        View::Review => {
            let remembered = app.memory.kept.len() + app.memory.ignored.len();
            if remembered == 0 {
                String::new()
            } else {
                format!("{remembered} decision(s) remembered")
            }
        }
        View::Overview => String::new(),
    }
}

fn render_breadcrumbs<B: Backend>(app: &App<B>, tree: &Tree, cx: &mut PaintCx<'_, '_>, area: Rect) {
    let mut chain = tree.ancestors(app.cwd);
    chain.reverse();
    chain.push(app.cwd);
    let labels: Vec<(NodeId, String)> = chain
        .iter()
        .map(|id| {
            let label = if *id == NodeId::ROOT {
                crate::dashboard::tilde(tree.root_path())
            } else {
                tree.name(*id).to_string_lossy().into_owned()
            };
            (*id, label)
        })
        .collect();
    // Keep the deepest crumbs when the path is too long.
    let mut start = 0;
    let total = |s: usize| -> usize {
        labels[s..]
            .iter()
            .map(|(_, l)| display_width(l) + 3)
            .sum::<usize>()
            + if s > 0 { 2 } else { 0 }
    };
    while start + 1 < labels.len() && total(start) > usize::from(area.width) {
        start += 1;
    }
    let mut x = area.x;
    if start > 0 {
        write(cx, Rect::new(x, area.y, 2, 1), &styled("… ", MUTED));
        x += 2;
    }
    let last = labels.len() - 1;
    for (index, (id, label)) in labels.iter().enumerate().skip(start) {
        let width = u16::try_from(display_width(label)).unwrap_or(0);
        if x >= area.right() {
            break;
        }
        let target = Target::Dir(tree.path(*id));
        let style = if index == last {
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else if app.hovered(&target) {
            Style::new()
                .fg(Color::BrightWhite)
                .add_modifier(Modifier::UNDERLINE)
        } else {
            Style::new().fg(Color::White)
        };
        let rect = Rect::new(x, area.y, width.min(area.right() - x), 1);
        write(cx, rect, &styled(label.clone(), style));
        if index != last {
            app.hit(cx, rect, target, HitRole::Action);
            write(
                cx,
                Rect::new(rect.right(), area.y, 3, 1),
                &styled(" › ", MUTED),
            );
        }
        x = rect.right() + 3;
    }
}

/// Which optional columns fit.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // one flag per optional column
struct Columns {
    bar: bool,
    pct: bool,
    items: bool,
    mtime: bool,
    class: bool,
}

impl Columns {
    const MARK: u16 = 2;
    const SIZE: u16 = 11;
    const BAR: u16 = 12;
    const PCT: u16 = 7;
    const ITEMS: u16 = 11;
    const MTIME: u16 = 11;
    const CLASS: u16 = 23;

    const fn for_width(width: u16) -> Self {
        let mut cols = Self {
            bar: true,
            pct: true,
            items: true,
            mtime: true,
            class: true,
        };
        let name_min = 16;
        if cols.width() + name_min > width {
            cols.mtime = false;
        }
        if cols.width() + name_min > width {
            cols.items = false;
        }
        if cols.width() + name_min > width {
            cols.pct = false;
        }
        if cols.width() + name_min > width {
            cols.class = false;
        }
        if cols.width() + name_min > width {
            cols.bar = false;
        }
        cols
    }

    const fn width(self) -> u16 {
        let mut w = Self::MARK + Self::SIZE;
        if self.bar {
            w += Self::BAR;
        }
        if self.pct {
            w += Self::PCT;
        }
        if self.items {
            w += Self::ITEMS;
        }
        if self.mtime {
            w += Self::MTIME;
        }
        if self.class {
            w += Self::CLASS;
        }
        w
    }
}

fn render_browser<B: Backend>(app: &mut App<B>, cx: &mut PaintCx<'_, '_>, body: Rect) {
    let docked = app.explain_open && body.width >= DOCK_EXPLAIN_WIDTH;
    let (list_area, explain_area) = if docked {
        let panel = body.width - percent_of(body.width, app.splits.explain);
        let panel = panel.clamp(30, body.width - 40);
        (
            Rect::new(body.x, body.y, body.width - panel, body.height),
            Some(Rect::new(body.right() - panel, body.y, panel, body.height)),
        )
    } else {
        (body, None)
    };
    let header = row(list_area, 0);
    let rows_area = Rect::new(
        list_area.x,
        list_area.y + 1,
        list_area.width,
        list_area.height.saturating_sub(1),
    );
    app.viewport_rows = usize::from(rows_area.height.max(1));
    app.list_area = rows_area;
    let listing = app.listing();
    app.rows.clamp(listing.len(), app.viewport_rows);
    let Some(tree) = app.tree.clone() else {
        return;
    };
    let cols = Columns::for_width(rows_area.width.saturating_sub(1));
    render_column_header(app, cx, header, cols);

    if listing.is_empty() {
        let text = if app.lens.is_flat() {
            if app.classes.is_empty() {
                "no classifications yet"
            } else {
                "nothing matches this lens"
            }
        } else if app.filter.is_empty() {
            "empty directory"
        } else {
            "no entries match the filter"
        };
        write(cx, row(rows_area, 1), &styled(format!("  {text}"), MUTED));
    } else {
        let mode = app.size_mode();
        let parent_total = if app.lens.is_flat() {
            tree.size(NodeId::ROOT, mode)
        } else {
            tree.size(app.cwd, mode)
        };
        // Bars are scaled to the largest entry in the whole listing, not just the rows on
        // screen, so their lengths stay comparable while scrolling.
        let max = listing
            .iter()
            .map(|id| tree.size(*id, mode))
            .max()
            .unwrap_or(0)
            .max(1);
        let ctx = RowCtx {
            tree: &tree,
            app,
            cols,
            parent_total,
            max,
        };
        // The row painter borrows `app`, so paint with a copy of the (already clamped) state.
        let mut rows = app.rows;
        UniformList::new("rows", listing.len()).paint(
            rows_area,
            &mut rows,
            cx,
            |index, area, selected, cx| {
                let target = Target::Row(index);
                let hovered = !selected && ctx.app.hovered(&target);
                ctx.paint(listing[index], area, selected, hovered, cx);
                ctx.app.hit(cx, area, target, HitRole::ListItem);
            },
        );
    }

    if let Some(area) = explain_area {
        let lines = explain_lines(app, area.width.saturating_sub(4));
        let state = Cell::new(PaneState::new(area));
        let pane = PaneComponent::new(
            "explain",
            Pane::new().title("Explain (i)"),
            &state,
            TextBlock::new(Text::from_lines(lines)).wrap(TextWrap::None),
        );
        cx.paint_component(&pane, area);
        app.hit(
            cx,
            Rect::new(area.x, area.y, 1, area.height),
            Target::Split(Split::Explain, body),
            HitRole::ResizeHandle,
        );
    }
}

fn render_column_header<B: Backend>(
    app: &App<B>,
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
    cols: Columns,
) {
    let arrow = |by: SortBy| {
        if app.sort.by == by {
            if app.sort.reverse { "↑" } else { "↓" }
        } else {
            ""
        }
    };
    let style = Style::new().fg(ACCENT).add_modifier(Modifier::BOLD);
    let mut parts = vec![format!("  {:>10} ", format!("{}Size", arrow(SortBy::Size)))];
    if cols.bar {
        parts.push(" ".repeat(12));
    }
    if cols.pct {
        parts.push(format!("{:>6} ", "%"));
    }
    if cols.items {
        parts.push(format!("{:>10} ", format!("{}Items", arrow(SortBy::Items))));
    }
    if cols.mtime {
        parts.push(format!(
            "{:<10} ",
            format!("{}Modified", arrow(SortBy::Mtime))
        ));
    }
    if cols.class {
        parts.push(format!(
            "{:<16}{:>6} ",
            "Class",
            format!("{}Score", arrow(SortBy::Score))
        ));
    }
    parts.push(format!("{}Name", arrow(SortBy::Name)));
    let text = parts.concat();
    write(cx, area, &styled(text, style));
    // Each column title sorts by it.
    let mut x = area.x;
    let mut column = |width: u16, by: Option<SortBy>| {
        if let Some(by) = by {
            app.hit(
                cx,
                Rect::new(x, area.y, width.min(area.right().saturating_sub(x)), 1),
                Target::Sort(by),
                HitRole::Action,
            );
        }
        x = x.saturating_add(width);
    };
    column(Columns::MARK + Columns::SIZE, Some(SortBy::Size));
    if cols.bar {
        column(Columns::BAR, None);
    }
    if cols.pct {
        column(Columns::PCT, None);
    }
    if cols.items {
        column(Columns::ITEMS, Some(SortBy::Items));
    }
    if cols.mtime {
        column(Columns::MTIME, Some(SortBy::Mtime));
    }
    if cols.class {
        column(Columns::CLASS, Some(SortBy::Score));
    }
    column(u16::MAX, Some(SortBy::Name));
}

struct RowCtx<'a, B: Backend> {
    tree: &'a Tree,
    app: &'a App<B>,
    cols: Columns,
    parent_total: u64,
    max: u64,
}

impl<B: Backend> RowCtx<'_, B> {
    #[allow(clippy::too_many_lines)] // one row, column by column
    fn paint(
        &self,
        id: NodeId,
        area: Rect,
        selected: bool,
        hovered: bool,
        cx: &mut PaintCx<'_, '_>,
    ) {
        let tree = self.tree;
        let app = self.app;
        let mode = app.size_mode();
        let info = tree.info(id);
        let size = tree.size(id, mode);
        let base = if selected {
            SELECTED
        } else if hovered {
            Style::new().bg(Color::Indexed(236))
        } else {
            Style::new()
        };
        cx.fill(rect_local(area), " ", base);

        let path = tree.path(id);
        let marked = app.marked.contains(&path);
        let inherited = !marked && app.marked.iter().any(|m| path.starts_with(m));
        let mut x = area.x;
        let put = |cx: &mut PaintCx<'_, '_>, x: &mut u16, width: u16, spans: Vec<Span>| {
            let w = width.min(area.right().saturating_sub(*x));
            write(cx, Rect::new(*x, area.y, w, 1), &Line::from_spans(spans));
            *x = x.saturating_add(width);
        };
        let mark = if marked {
            Span::styled(
                "● ",
                Style::new()
                    .fg(Color::BrightYellow)
                    .add_modifier(Modifier::BOLD),
            )
        } else if inherited {
            Span::styled("◦ ", Style::new().fg(Color::Yellow))
        } else {
            Span::raw("  ")
        };
        put(cx, &mut x, Columns::MARK, vec![mark]);
        put(
            cx,
            &mut x,
            Columns::SIZE,
            vec![Span::styled(
                format!("{:>10} ", format::size(size)),
                Style::new().add_modifier(Modifier::BOLD),
            )],
        );
        if self.cols.bar {
            let bar_area = Rect::new(x + 1, area.y, Columns::BAR - 2, 1);
            let styles = ProgressBarStyles {
                filled: Style::new().fg(if selected {
                    Color::BrightWhite
                } else {
                    Color::Green
                }),
                empty: Style::new().fg(Color::BrightBlack),
                complete: Style::new().fg(if selected {
                    Color::BrightWhite
                } else {
                    Color::Green
                }),
                ..ProgressBarStyles::default()
            };
            cx.paint_component(
                &ProgressBarComponent::new("size-bar", ProgressBarValue::ratio(size, self.max))
                    .policy(ProgressBarPolicy::bare().symbols("█", " ", "▌"))
                    .styles(styles),
                bar_area,
            );
            x = x.saturating_add(Columns::BAR);
        }
        if self.cols.pct {
            put(
                cx,
                &mut x,
                Columns::PCT,
                vec![Span::styled(
                    format!("{} ", format::percent(size, self.parent_total)),
                    MUTED,
                )],
            );
        }
        if self.cols.items {
            put(
                cx,
                &mut x,
                Columns::ITEMS,
                vec![Span::raw(format!("{:>10} ", format::count(info.items)))],
            );
        }
        if self.cols.mtime {
            put(
                cx,
                &mut x,
                Columns::MTIME,
                vec![Span::styled(
                    format!("{:<10} ", format::date(info.max_mtime)),
                    MUTED,
                )],
            );
        }
        if self.cols.class {
            put(cx, &mut x, Columns::CLASS, self.class_spans(id));
        }
        let name_width = area.right().saturating_sub(x);
        put(
            cx,
            &mut x,
            name_width,
            self.name_spans(id, usize::from(name_width)),
        );
    }

    fn class_spans(&self, id: NodeId) -> Vec<Span> {
        if let Some(class) = self.app.classes.get(id) {
            let badge = truncate_to_display_width(&format::badge(class), 15);
            return vec![
                Span::styled(
                    format!("{badge:<16}"),
                    format::quadrant_style(class.quadrant()),
                ),
                Span::styled(
                    format!("{:>6} ", format::score(class.score)),
                    Style::new().fg(Color::BrightCyan),
                ),
            ];
        }
        let inside = self.app.classes.reclaimable_inside(id);
        if inside > 0 {
            vec![Span::styled(
                format!("{:<22} ", format!("◦ {} inside", format::size(inside))),
                Style::new().fg(Color::Green).add_modifier(Modifier::DIM),
            )]
        } else {
            vec![Span::raw(" ".repeat(23))]
        }
    }

    fn name_spans(&self, id: NodeId, width: usize) -> Vec<Span> {
        let tree = self.tree;
        let flags = tree.flags(id);
        let mut spans = Vec::new();
        if flags.contains(NodeFlags::ERROR) {
            spans.push(Span::styled(
                "! ",
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        }
        let is_dir = tree.kind(id) == EntryKind::Dir;
        let mut name = if self.app.lens.is_flat() {
            tree.relative_path(id).display().to_string()
        } else {
            tree.name(id).to_string_lossy().into_owned()
        };
        if is_dir {
            name.push('/');
        }
        let mut suffix = String::new();
        if flags.contains(NodeFlags::SUMMARIZED) && !tree.has_children(id) {
            suffix.push_str(if self.app.expanding.contains(&tree.path(id)) {
                " (expanding…)"
            } else {
                " (summarized)"
            });
        }
        if flags.contains(NodeFlags::OTHER_FS) {
            suffix.push_str(if self.app.options.one_filesystem {
                " (other fs)"
            } else {
                " (drive ↵)"
            });
        }
        if tree.kind(id) == EntryKind::Symlink {
            suffix.push_str(" →");
        }
        let avail = width.saturating_sub(display_width(&suffix) + spans.len() * 2);
        let name = if self.app.lens.is_flat() {
            format::truncate_left(&name, avail)
        } else {
            truncate_to_display_width(&name, avail)
        };
        let style = if is_dir {
            Style::new()
                .fg(Color::BrightBlue)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        spans.push(Span::styled(name, style));
        if !suffix.is_empty() {
            spans.push(Span::styled(suffix, MUTED));
        }
        spans
    }
}

#[allow(clippy::too_many_lines)] // a flat list of detail rows
fn explain_lines<B: Backend>(app: &mut App<B>, width: u16) -> Vec<Line> {
    let Some(id) = app.selected() else {
        return vec![styled("nothing selected", MUTED)];
    };
    let Some(tree) = app.tree.clone() else {
        return Vec::new();
    };
    let info = tree.info(id);
    let mut items = vec![
        DetailItem::new("Path", tree.path(id).display().to_string()),
        DetailItem::new(
            "Size",
            format!(
                "{} on disk · {} apparent · {} items",
                format::size(info.total_allocated),
                format::size(info.total_apparent),
                format::count(info.items)
            ),
        ),
        DetailItem::new("Modified", format::datetime(info.max_mtime)),
    ];
    let class = app.classes.get(id).cloned();
    let mut extra = Vec::new();
    match &class {
        None => {
            let inside = app.classes.reclaimable_inside(id);
            items.push(DetailItem::new(
                "Classification",
                if inside > 0 {
                    format!("none (contains {} reclaimable)", format::size(inside))
                } else {
                    "none".to_owned()
                },
            ));
        }
        Some(class) => {
            items.push(DetailItem::new(
                "Rule",
                format!(
                    "{}{}",
                    class.rule_id.as_deref().unwrap_or("-"),
                    class
                        .category
                        .as_ref()
                        .map(|c| format!(" ({c})"))
                        .unwrap_or_default()
                ),
            ));
            items.push(DetailItem::new(
                "Quadrant",
                format::quadrant_label(class.quadrant()),
            ));
            if let Some(eph) = &class.ephemeral {
                items.push(DetailItem::new(
                    "Ephemeral",
                    format!(
                        "{} · regen cost {:?}",
                        format::kind_label(eph.kind),
                        eph.regen_cost
                    ),
                ));
            }
            let st = &class.staleness;
            items.push(DetailItem::new(
                "Staleness",
                format!(
                    "{} · idle {} · threshold {}",
                    if st.stale { "stale" } else { "fresh" },
                    st.idle_secs.map_or_else(|| "?".to_owned(), format::age),
                    format::age(st.threshold_secs)
                ),
            ));
            items.push(DetailItem::new(
                "Score",
                format!(
                    "{} · confidence {:?} · reclaim {}",
                    format::score(class.score),
                    class.confidence,
                    format::size(class.size)
                ),
            ));
            items.push(DetailItem::new(
                "Action",
                format!(
                    "{}{}",
                    format::action(&class.action),
                    if class.auto { " (auto)" } else { "" }
                ),
            ));
            if !st.signals.is_empty() {
                extra.push(styled(
                    "Signals",
                    Style::new()
                        .fg(Color::BrightBlack)
                        .add_modifier(Modifier::BOLD),
                ));
                for s in &st.signals {
                    extra.push(Line::from_spans(vec![
                        Span::styled(format!("  {:?}", s.kind), Style::new().fg(ACCENT)),
                        Span::raw(format!(
                            " {}{} {}",
                            s.last_activity.map_or_else(|| "-".to_owned(), format::date),
                            if s.forces_stale {
                                " (forces stale)"
                            } else {
                                ""
                            },
                            s.detail
                        )),
                    ]));
                }
            }
            if !class.reasons.is_empty() {
                extra.push(styled(
                    "Reasons",
                    Style::new()
                        .fg(Color::BrightBlack)
                        .add_modifier(Modifier::BOLD),
                ));
                for r in &class.reasons {
                    extra.push(Line::from_spans(vec![
                        Span::styled(format!("  {} ", r.code), Style::new().fg(ACCENT)),
                        Span::raw(r.message.clone()),
                    ]));
                }
            }
        }
    }
    let mut lines = LabeledDetailsComponent::new("explain.details", &items)
        .item_spacing(false)
        .lines(width.max(10));
    lines.extend(extra);
    lines
}

fn modal_frame(title: &str, max: Size) -> ModalFrame {
    ModalFrame::new(
        ModalSizing::new(Size::new(30, 6), max, Insets::all(1)),
        ModalTheme::dark(ACCENT),
    )
    .title(format!(" {title} "))
}

fn paint_text_modal(
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
    frame: ModalFrame,
    lines: Vec<Line>,
    scroll: usize,
) {
    let block = TextBlock::new(Text::from_lines(lines))
        .wrap(TextWrap::None)
        .vertical_scroll(scroll);
    cx.paint_component(&ModalFrameComponent::new("modal", frame, block), area);
}

fn render_explain_modal<B: Backend>(app: &mut App<B>, cx: &mut PaintCx<'_, '_>, full: Rect) {
    let width = full.width.saturating_sub(4).min(90);
    let lines = explain_lines(app, width.saturating_sub(6));
    let frame = modal_frame(
        "Explain — i/esc to close",
        Size::new(width, full.height.saturating_sub(2)),
    );
    paint_text_modal(cx, full, frame, lines, 0);
}

fn render_modal<B: Backend>(app: &App<B>, modal: &Modal, cx: &mut PaintCx<'_, '_>, full: Rect) {
    match modal {
        Modal::Help { scroll } => {
            let frame = modal_frame(
                "Keys — j/k scroll, esc to close",
                Size::new(76, full.height.saturating_sub(2)),
            );
            let lines = help_lines();
            let scroll = (*scroll).min(lines.len().saturating_sub(1));
            paint_text_modal(cx, full, frame, lines, scroll);
        }
        Modal::WindowPicker { cursor } => render_window_picker(app, *cursor, cx, full),
        Modal::PlanPending { paths, .. } => {
            let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            #[allow(clippy::cast_possible_truncation)] // modulo keeps it tiny
            let frame_char = spinner[(app.tick % spinner.len() as u64) as usize];
            let what = if app.safe_plan {
                format!(
                    "finding what is safe to clean when idle {}…",
                    crate::app::safe_after_label(app.safe_after)
                )
            } else {
                format!("building clean plan for {} item(s)…", paths.len())
            };
            let lines = vec![
                Line::raw(format!("{frame_char} {what}")),
                Line::default(),
                styled("esc to cancel", MUTED),
            ];
            paint_text_modal(cx, full, modal_frame("Plan", Size::new(60, 7)), lines, 0);
        }
        Modal::PlanPreview {
            plan,
            action,
            cursor,
            excluded,
            ..
        } => {
            let window = app.safe_plan.then(|| safe_window_header(app));
            render_plan_review(
                app,
                plan,
                action,
                *cursor,
                excluded,
                window.as_ref(),
                cx,
                full,
            );
        }
        Modal::Execution(exec) => render_execution(exec, cx, full),
        Modal::Menu(menu) => render_menu(app, menu, cx, full),
    }
}

/// The context menu, next to where it was opened.
fn render_menu<B: Backend>(app: &App<B>, menu: &Menu, cx: &mut PaintCx<'_, '_>, full: Rect) {
    let label_width = menu
        .items
        .iter()
        .map(|i| display_width(i.label()))
        .max()
        .unwrap_or(10)
        .max(display_width(&crate::dashboard::tilde(&menu.path)).min(40));
    let width = u16::try_from(label_width + 4).unwrap_or(40).min(full.width);
    let height = u16::try_from(menu.items.len() + 3)
        .unwrap_or(10)
        .min(full.height);
    let x = menu.at.0.min(full.right().saturating_sub(width));
    let y = (menu.at.1 + 1).min(full.bottom().saturating_sub(height));
    let area = Rect::new(x, y, width, height);
    let frame = Style::new().bg(Color::Indexed(236)).fg(Color::BrightBlack);
    cx.fill(rect_local(area), " ", frame);
    // Border.
    for dx in 0..width {
        let ch = |first: &'static str, last: &'static str| {
            if dx == 0 {
                first
            } else if dx == width - 1 {
                last
            } else {
                "─"
            }
        };
        cx.set_cell(i32::from(x + dx), i64::from(y), ch("╭", "╮"), frame);
        cx.set_cell(
            i32::from(x + dx),
            i64::from(y + height - 1),
            ch("╰", "╯"),
            frame,
        );
    }
    for dy in 1..height - 1 {
        cx.set_cell(i32::from(x), i64::from(y + dy), "│", frame);
        cx.set_cell(i32::from(x + width - 1), i64::from(y + dy), "│", frame);
    }
    let inner = Rect::new(x + 1, y + 1, width - 2, height - 2);
    write(
        cx,
        row(inner, 0),
        &styled(
            format!(
                " {}",
                format::truncate_left(
                    &crate::dashboard::tilde(&menu.path),
                    usize::from(inner.width) - 1
                )
            ),
            frame.fg(Color::BrightBlack).add_modifier(Modifier::BOLD),
        ),
    );
    for (index, item) in menu.items.iter().enumerate() {
        let rect = row(inner, 1 + u16::try_from(index).unwrap_or(0));
        let target = Target::MenuItem(index);
        let style = if index == menu.cursor || app.hovered(&target) {
            Style::new().bg(ACCENT).fg(Color::Black)
        } else {
            Style::new().bg(Color::Indexed(236)).fg(Color::BrightWhite)
        };
        cx.fill(rect_local(rect), " ", style);
        write(cx, rect, &styled(format!(" {}", item.label()), style));
        app.hit(cx, rect, target, HitRole::Action);
    }
}

/// The idle window of a clean-safe review, with what the next shorter and longer windows
/// would clean (from the dashboard's [`bclean_model::ReclaimSummary::windows`]).
struct SafeWindowHeader {
    label: String,
    shorter: Option<(String, u64)>,
    longer: Option<(String, u64)>,
}

fn safe_window_header<B: Backend>(app: &App<B>) -> SafeWindowHeader {
    let steps = bclean_model::SAFE_AFTER_STEPS;
    let index = steps.iter().position(|s| *s == app.safe_after);
    let total = |step: Option<u64>| {
        let windows = &app.dashboard.as_deref()?.reclaimable.windows;
        let total = windows.iter().find(|w| w.safe_after_secs == step)?;
        Some((crate::app::safe_after_label(step), total.bytes))
    };
    SafeWindowHeader {
        label: crate::app::safe_after_label(app.safe_after),
        shorter: index.and_then(|i| steps.get(i + 1)).and_then(|s| total(*s)),
        longer: index
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| total(steps[i])),
    }
}

/// The idle-window picker: every window with what "clean safe" would take at it.
fn render_window_picker<B: Backend>(
    app: &App<B>,
    cursor: usize,
    cx: &mut PaintCx<'_, '_>,
    full: Rect,
) {
    let steps = bclean_model::SAFE_AFTER_STEPS;
    let windows = app
        .dashboard
        .as_deref()
        .map(|d| d.reclaimable.windows.as_slice())
        .unwrap_or_default();
    let mut lines = vec![
        styled(
            "Count as safe what has been idle at least…",
            Style::new().add_modifier(Modifier::BOLD),
        ),
        Line::default(),
    ];
    for (index, step) in steps.iter().enumerate() {
        let total = windows.iter().find(|w| w.safe_after_secs == *step);
        let current = *step == app.safe_after;
        let label = match step {
            None => "per rule (30d for projects)".to_owned(),
            Some(_) => crate::app::safe_after_label(*step),
        };
        let amount = total.map_or_else(
            || "…".to_owned(),
            |t| {
                format!(
                    "{:>10}  {:>5} item{}",
                    format::size(t.bytes),
                    format::count(t.items),
                    if t.items == 1 { "" } else { "s" }
                )
            },
        );
        let text = format!(
            "{} {:<28}{amount}{}",
            if index == cursor { "›" } else { " " },
            label,
            if current { "   (current)" } else { "" }
        );
        let style = if index == cursor {
            SELECTED
        } else if app.hovered(&Target::PickerRow(index)) {
            Style::new().bg(Color::Indexed(238))
        } else if total.is_some_and(|t| t.bytes > 0) {
            Style::new().fg(Color::Green)
        } else {
            Style::new()
        };
        lines.push(styled(text, style));
    }
    lines.push(Line::default());
    lines.push(styled(
        "↑↓ choose · enter set · c set and review what it cleans · esc cancel",
        MUTED,
    ));
    let height = u16::try_from(lines.len() + 2).unwrap_or(16);
    let frame = modal_frame("Safe when idle", Size::new(72, height));
    let content = frame.content_area(full);
    paint_text_modal(cx, full, frame, lines, 0);
    for index in 0..steps.len() {
        let y = content.y + 2 + u16::try_from(index).unwrap_or(0);
        if y < content.bottom() {
            app.hit(
                cx,
                Rect::new(content.x, y, content.width, 1),
                Target::PickerRow(index),
                HitRole::ListItem,
            );
        }
    }
}

/// The review's first row: the action, and for a clean-safe review its idle window with
/// what the neighboring windows would clean.
fn review_header(action: &ActionOverride, safe_window: Option<&SafeWindowHeader>) -> Line {
    let mut header = vec![
        Span::styled("action: ", MUTED),
        Span::styled(
            match action {
                ActionOverride::RuleDefault => "per-rule default".to_owned(),
                ActionOverride::Force(spec) => format!("force {}", format::action(spec)),
            },
            Style::new()
                .fg(Color::BrightYellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  (a to change)", MUTED),
    ];
    if let Some(window) = safe_window {
        header.extend([
            Span::styled("    safe when idle ", MUTED),
            Span::styled(
                window.label.clone(),
                Style::new()
                    .fg(Color::BrightYellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]);
        let mut hints = Vec::new();
        if let Some((label, bytes)) = &window.shorter {
            hints.push(format!("i {label} → {}", format::size(*bytes)));
        }
        if let Some((label, bytes)) = &window.longer {
            hints.push(format!("I {label} → {}", format::size(*bytes)));
        }
        if !hints.is_empty() {
            header.push(Span::styled(format!("  ({})", hints.join(" · ")), MUTED));
        }
    }
    Line::from_spans(header)
}

/// The plan review: a summary, the item list (cursor, checkbox, size, action, path), the
/// highlighted item's details in full, and the keys.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)] // the review's state and rows
fn render_plan_review<B: Backend>(
    app: &App<B>,
    plan: &CleanPlan,
    action: &ActionOverride,
    cursor: usize,
    excluded: &BTreeSet<PathBuf>,
    safe_window: Option<&SafeWindowHeader>,
    cx: &mut PaintCx<'_, '_>,
    full: Rect,
) {
    let chosen: Vec<&PlanItem> = plan
        .items
        .iter()
        .filter(|i| i.blocked.is_none() && !excluded.contains(&i.path))
        .collect();
    let bytes = chosen
        .iter()
        .map(|i| i.estimated_bytes)
        .fold(0, u64::saturating_add);
    let frame = modal_frame(
        &format!(
            "Clean plan — {} of {} item(s), est. {}",
            chosen.len(),
            plan.items.len(),
            format::size(bytes)
        ),
        Size::new(
            full.width.saturating_sub(4).min(140),
            full.height.saturating_sub(2),
        ),
    );
    let area = frame.content_area(full);
    cx.paint_component(
        &ModalFrameComponent::new("modal", frame, TextBlock::new(Text::default())),
        full,
    );
    if area.height < 8 {
        return;
    }
    let width = usize::from(area.width);
    write(cx, row(area, 0), &review_header(action, safe_window));
    if plan.items.is_empty() {
        let text = safe_window.map_or_else(
            || "nothing to clean".to_owned(),
            |w| {
                format!(
                    "nothing is safe to clean when idle {} — i/I for another window, esc to close",
                    w.label
                )
            },
        );
        write(cx, row(area, 2), &styled(format!("  {text}"), MUTED));
        return;
    }

    // Rows: summary, blank, list, separator, details, keys.
    let details_height = (area.height / 3).clamp(5, 10);
    let list_height = area.height.saturating_sub(details_height + 4);
    let list_top = 2;
    let len = plan.items.len();
    let visible = usize::from(list_height);
    let cursor = cursor.min(len.saturating_sub(1));
    // Keep the cursor in view, centered once the list is longer than the window.
    let first = cursor
        .saturating_sub(visible / 2)
        .min(len.saturating_sub(visible));
    for (offset, (index, item)) in plan
        .items
        .iter()
        .enumerate()
        .skip(first)
        .take(visible)
        .enumerate()
    {
        let y = list_top + u16::try_from(offset).unwrap_or(u16::MAX);
        let selected = index == cursor;
        let target = Target::PlanRow(index);
        let base = if selected {
            SELECTED
        } else if app.hovered(&target) {
            Style::new().bg(Color::Indexed(237))
        } else {
            Style::new()
        };
        cx.fill(rect_local(row(area, y)), " ", base);
        write(
            cx,
            row(area, y),
            &plan_row(item, selected, excluded.contains(&item.path), width),
        );
        app.hit(cx, row(area, y), target, HitRole::ListItem);
    }
    if len == 0 {
        write(cx, row(area, list_top), &styled("(empty plan)", MUTED));
    }

    let separator_y = list_top + list_height;
    write(
        cx,
        row(area, separator_y),
        &details_separator(cursor, len, visible, width),
    );
    if let Some(item) = plan.items.get(cursor) {
        let lines = plan_details(item, excluded.contains(&item.path), area.width);
        for (offset, line) in lines.iter().take(usize::from(details_height)).enumerate() {
            let y = separator_y + 1 + u16::try_from(offset).unwrap_or(u16::MAX);
            write(cx, row(area, y), line);
        }
    }
    chips(
        app,
        cx,
        row(area, area.height - 1),
        &[
            ("enter", "clean", Some(Target::code(KeyCode::Enter))),
            ("t", "dry run", Some(Target::char('t'))),
            (
                "space",
                "include/leave out",
                Some(Target::code(KeyCode::Space)),
            ),
            ("A", "all/none", Some(Target::char('A'))),
            ("a", "action", Some(Target::char('a'))),
            ("esc", "cancel", Some(Target::code(KeyCode::Escape))),
        ],
    );
}

/// The rule above the details, with the cursor's position when the list scrolls.
fn details_separator(cursor: usize, len: usize, visible: usize, width: usize) -> Line {
    let position = if len > visible {
        format!(" {} of {len} ", cursor + 1)
    } else {
        String::new()
    };
    styled(
        format!(
            "─ details {}{position}",
            "─".repeat(width.saturating_sub(10 + position.chars().count()))
        ),
        MUTED,
    )
}

/// One row of the plan list.
fn plan_row(item: &PlanItem, selected: bool, left_out: bool, width: usize) -> Line {
    let base = if selected { SELECTED } else { Style::new() };
    let (check, check_style) = match (&item.blocked, left_out) {
        (Some(_), _) => ("  – ", Style::new().fg(Color::Yellow)),
        (None, true) => ("[ ] ", MUTED),
        (None, false) => ("[x] ", Style::new().fg(Color::Green)),
    };
    let size = format!("{:>10}  ", format::size(item.estimated_bytes));
    let label = format!(
        "{:<14}  ",
        truncate_to_display_width(&format::action_label(&item.action), 14)
    );
    let tail = if item.blocked.is_some() {
        "  skipped"
    } else {
        ""
    };
    let path_width = width
        .saturating_sub(6 + display_width(&size) + display_width(&label) + display_width(tail));
    let path_style = if item.blocked.is_some() || left_out {
        MUTED
    } else {
        Style::new()
    };
    Line::from_spans(vec![
        Span::styled(if selected { "› " } else { "  " }, base.fg(ACCENT)),
        Span::styled(check, base.patch(check_style)),
        Span::styled(size, base.add_modifier(Modifier::BOLD)),
        Span::styled(
            label,
            base.fg(if matches!(item.action, ActionSpec::Delete) {
                Color::Red
            } else {
                Color::Yellow
            }),
        ),
        Span::styled(
            format!(
                "{:<path_width$}",
                format::truncate_left(&item.path.display().to_string(), path_width)
            ),
            base.patch(path_style),
        ),
        Span::styled(tail, base.fg(Color::Yellow)),
    ])
}

/// The highlighted plan item in full.
fn plan_details(item: &PlanItem, left_out: bool, width: u16) -> Vec<Line> {
    let status = match (&item.blocked, left_out) {
        (Some(reason), _) => format!("skipped: {reason}"),
        (None, true) => "left out (space to include)".to_owned(),
        (None, false) => "included (space to leave out)".to_owned(),
    };
    let mut items = vec![
        DetailItem::new("Path", item.path.display().to_string()),
        DetailItem::new("Action", format::action_detail(&item.action, &item.path)),
        DetailItem::new("Frees", format!("~{}", format::size(item.estimated_bytes))),
        DetailItem::new("Status", status),
    ];
    if let Some(note) = &item.note {
        items.push(DetailItem::new("Note", note.clone()));
    }
    LabeledDetailsComponent::new("plan.details", &items)
        .item_spacing(false)
        .label_placement(LabelPlacement::Beside)
        .lines(width.max(10))
}

#[allow(clippy::too_many_lines)] // progress, report, and item log in one modal
fn render_execution(exec: &ExecState, cx: &mut PaintCx<'_, '_>, full: Rect) {
    let title = match (&exec.report, exec.dry_run) {
        (Some(_), true) => "Dry run complete — enter to close",
        (Some(_), false) => "Clean complete — enter to close",
        (None, true) => "Dry run…",
        (None, false) => "Cleaning… (esc to cancel)",
    };
    let frame = modal_frame(
        title,
        Size::new(
            full.width.saturating_sub(4).min(100),
            full.height.saturating_sub(2),
        ),
    );
    let content = frame.content_area(full);
    let width = usize::from(content.width);
    let total = exec.plan.items.len();
    let finished = exec.finished();
    let mut lines = vec![Line::default(), Line::default()];
    if let Some(report) = &exec.report {
        lines.push(Line::from_spans(vec![
            Span::styled("estimated ", MUTED),
            Span::styled(
                format::size(report.estimated_bytes),
                Style::new().add_modifier(Modifier::BOLD),
            ),
            Span::styled("   measured freed ", MUTED),
            Span::styled(
                report
                    .measured_freed_bytes
                    .map_or_else(|| "unknown".to_owned(), format::size),
                Style::new()
                    .fg(Color::BrightGreen)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::raw(format!(
            "{} done · {} skipped · {} failed{} · {:.1}s",
            report.done,
            report.skipped,
            report.failed,
            if report.cancelled {
                " · cancelled"
            } else {
                ""
            },
            report.elapsed.as_secs_f64()
        )));
        if let Some(journal) = &report.journal {
            lines.push(styled(format!("journal: {journal}"), MUTED));
        }
    } else {
        let counts = match exec.current_progress {
            Some((removed, Some(entries))) => format!(
                " · {} of {} entries",
                format::count(removed.min(entries)),
                format::count(entries)
            ),
            Some((removed, None)) => format!(" · {} entries removed", format::count(removed)),
            None => String::new(),
        };
        let current = exec
            .current
            .and_then(|i| exec.plan.items.get(i))
            .map(|item| {
                let path = item.path.display().to_string();
                format!(
                    "{}{counts}",
                    format::truncate_left(&path, width.saturating_sub(4 + counts.chars().count()))
                )
            })
            .unwrap_or_default();
        lines.push(Line::raw(format!(
            "{} of est. {} freed{}",
            format::size(exec.done_estimated_bytes()),
            format::size(exec.plan.estimated_bytes()),
            if exec.cancel_requested {
                " · cancelling…"
            } else {
                ""
            }
        )));
        lines.push(styled(format!("→ {current}"), MUTED));
    }
    lines.push(Line::default());
    // Item log, most recent first.
    for (item, outcome) in exec.plan.items.iter().zip(&exec.outcomes).rev() {
        let Some(outcome) = outcome else { continue };
        let (mark, style, detail) = match outcome {
            ItemOutcome::Done { freed_bytes } => (
                "✓",
                Style::new().fg(Color::Green),
                freed_bytes.map(format::size).unwrap_or_default(),
            ),
            ItemOutcome::Skipped { reason } => {
                ("–", Style::new().fg(Color::Yellow), reason.clone())
            }
            ItemOutcome::Failed { error } => ("✗", Style::new().fg(Color::Red), error.clone()),
        };
        lines.push(Line::from_spans(vec![
            Span::styled(format!("{mark} "), style),
            Span::raw(format::truncate_left(
                &item.path.display().to_string(),
                width.saturating_sub(30),
            )),
            Span::styled(format!("  {detail}"), MUTED),
        ]));
    }
    paint_text_modal(cx, full, frame, lines, 0);
    let gauge_area = Rect::new(content.x, content.y, content.width, 1);
    // Measured in estimated bytes, so one large item (a `target/` directory) advances the bar
    // as its entries are removed instead of sitting at 0/1 until it is gone.
    let total_bytes = exec.plan.estimated_bytes();
    let (value, label) = if exec.report.is_none() && total_bytes > 0 {
        let done = exec.done_estimated_bytes().min(total_bytes);
        (
            ProgressBarValue::determinate(done, total_bytes),
            format!(
                "{} / {} · {finished}/{total} items",
                format::size(done),
                format::size(total_bytes)
            ),
        )
    } else {
        (
            ProgressBarValue::determinate(finished as u64, total as u64),
            format!("{finished}/{total} items"),
        )
    };
    cx.paint_component(
        &ProgressBarComponent::new("exec", value)
            .label(&label)
            .policy(ProgressBarPolicy::compact()),
        gauge_area,
    );
}

#[allow(clippy::too_many_lines)] // the key reference, as data
fn help_lines() -> Vec<Line> {
    let sections: [(&str, &[(&str, &str)]); 12] = [
        (
            "Views",
            &[
                (
                    "1 … 8 / [ ]",
                    "overview, files, map, types, age, flame, timeline, review",
                ),
                (
                    "",
                    "every view but the overview shows the same folder (the scope)",
                ),
                (
                    "i (most views)",
                    "choose the idle window \"safe\" is judged at",
                ),
            ],
        ),
        (
            "Mouse",
            &[
                (
                    "click",
                    "select; tabs, breadcrumbs, key hints and buttons act",
                ),
                ("double-click", "open / zoom into it"),
                (
                    "right-click",
                    "actions for it: show, zoom, mark, clean, reveal, keep…",
                ),
                (
                    "wheel",
                    "scroll lists; zoom the map and flame chart; timeline span",
                ),
                ("drag", "panel dividers; a range on the timeline"),
                (
                    "shift / ctrl-click",
                    "mark a range / toggle one row (files)",
                ),
            ],
        ),
        (
            "Files: navigate",
            &[
                ("↑ ↓ / k j", "move"),
                ("PgUp PgDn / ^u ^d", "page"),
                ("Home End / g G", "top / bottom"),
                ("→ enter / l", "open directory (expands summarized dirs)"),
                ("← backspace / h", "parent directory"),
                ("/", "filter by name (enter keeps, esc clears)"),
            ],
        ),
        (
            "Files: view",
            &[
                (
                    "s n c m o",
                    "sort by size / name / items / mtime / score (again: reverse)",
                ),
                ("a", "toggle disk (allocated) / apparent size"),
                (".", "toggle hidden files"),
                ("tab", "lens: all, ephemeral, stale, reclaimable"),
                ("i", "explain selected item"),
                ("esc", "clear a dashboard kind/ecosystem filter"),
                ("r", "rescan current directory"),
            ],
        ),
        (
            "Clean",
            &[
                ("space", "mark / unmark (moves down)"),
                ("x", "clear all marks"),
                ("p", "plan for marked items (or the selected one)"),
                ("d", "delete selected (files; plan preview first)"),
                (
                    "c",
                    "clean what is safe (overview: everywhere; other views: the scope)",
                ),
            ],
        ),
        (
            "Overview",
            &[
                ("tab / shift-tab", "next / previous panel"),
                (
                    "↑ ↓ / enter",
                    "select / open in the browser (kinds open a lens)",
                ),
                (
                    "space",
                    "mark a candidate, or a project's reclaimable items",
                ),
                ("I", "step to a longer idle window"),
                ("v / w", "group by kind or ecosystem / growth 24h or 7d"),
            ],
        ),
        (
            "Map and flame chart",
            &[
                (
                    "arrows / hjkl",
                    "move between tiles (flame: parent, child, siblings)",
                ),
                ("enter / ⌫ -", "zoom in / out"),
                ("m", "color by status, file type, kind, age"),
                ("z / d", "labeled tiles or dense cushions / depth (map)"),
                ("o", "show the selection in files"),
            ],
        ),
        (
            "Types",
            &[
                ("tab ← →", "type list / its largest files"),
                ("g", "by extension or by family"),
                ("M", "light this extension on the map"),
            ],
        ),
        (
            "Age",
            &[
                ("← → / ↑ ↓", "age bucket / folder"),
                ("tab", "the cell's largest files"),
                ("enter", "zoom into the folder"),
            ],
        ),
        (
            "Timeline",
            &[
                ("← →", "move in time (the readout shows what changed)"),
                ("s / S", "span: 7, 30, 90, 365 days"),
                ("enter", "zoom into what grew most"),
            ],
        ),
        (
            "Review",
            &[
                ("c / k / x / s", "clean / keep 30 days / never ask / skip"),
                (
                    "a",
                    "everything reclaimable, not only what needs a decision",
                ),
                ("enter", "show in files"),
            ],
        ),
        (
            "Plan preview",
            &[
                ("enter / y", "execute"),
                ("t", "dry run"),
                ("a", "cycle action: rule default / trash / delete"),
                ("? / q / ^c", "this help / quit"),
            ],
        ),
    ];
    let mut lines = Vec::new();
    for (title, keys) in sections {
        lines.push(styled(
            title,
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
        for (key, desc) in keys {
            lines.push(Line::from_spans(vec![
                Span::styled(
                    format!("  {key:<20}"),
                    Style::new()
                        .fg(Color::BrightWhite)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled((*desc).to_owned(), Style::new().fg(Color::White)),
            ]));
        }
        lines.push(Line::default());
    }
    lines
}

fn render_progress<B: Backend>(app: &App<B>, cx: &mut PaintCx<'_, '_>, body: Rect) {
    let width = body.width.saturating_sub(4).min(90);
    let area = Rect::new(
        body.x + (body.width - width) / 2,
        body.y + body.height.saturating_sub(12) / 2,
        width,
        body.height.min(12),
    );
    let Some(p) = app.progress.as_ref() else {
        write(cx, row(area, 0), &styled("waiting for the backend…", MUTED));
        return;
    };
    write(
        cx,
        row(area, 0),
        &Line::from_spans(vec![
            Span::styled(
                if p.running { "Scanning " } else { "Scanned " },
                Style::new().add_modifier(Modifier::BOLD),
            ),
            Span::styled(p.root.display().to_string(), Style::new().fg(ACCENT)),
        ]),
    );
    #[allow(clippy::cast_possible_truncation)] // pulse offset wraps
    let value = p.expected_entries.map_or_else(
        || ProgressBarValue::indeterminate((app.tick % u64::from(u16::MAX)) as u16),
        |expected| ProgressBarValue::determinate(p.entries().min(expected), expected),
    );
    cx.paint_component(
        &ProgressBarComponent::new("scan", value).policy(ProgressBarPolicy::compact()),
        row(area, 2),
    );
    let secs = p.elapsed.as_secs_f64().max(0.001);
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let rate = (p.entries() as f64 / secs) as u64;
    let stats = [
        ("files", format::count(p.files)),
        ("directories", format::count(p.dirs)),
        ("disk usage", format::size(p.allocated_bytes)),
        ("apparent size", format::size(p.apparent_bytes)),
        ("errors", format::count(p.errors)),
        (
            "elapsed",
            format!(
                "{:.1}s ({} items/s)",
                p.elapsed.as_secs_f64(),
                format::count(rate)
            ),
        ),
    ];
    for (i, (label, value)) in stats.iter().enumerate() {
        let y = 4 + u16::try_from(i).unwrap_or(0);
        write(
            cx,
            row(area, y),
            &Line::from_spans(vec![
                Span::styled(format!("{label:>14}  "), MUTED),
                Span::styled(value.clone(), Style::new().add_modifier(Modifier::BOLD)),
            ]),
        );
    }
    if let Some(current) = &p.current {
        write(
            cx,
            row(area, 11),
            &styled(
                format::truncate_left(&current.display().to_string(), usize::from(width)),
                MUTED,
            ),
        );
    }
}

#[allow(clippy::too_many_lines)] // three sequential sections
fn render_status<B: Backend>(app: &App<B>, cx: &mut PaintCx<'_, '_>, area: Rect) {
    let mode = app.size_mode();
    // The browser's directory total means nothing on the dashboard.
    let left_text = app
        .tree
        .as_deref()
        .filter(|_| app.view != View::Overview)
        .map_or_else(String::new, |tree| {
            let dir = if app.lens.is_flat() {
                NodeId::ROOT
            } else {
                app.cwd
            };
            format!(
                "{} in {} items",
                format::size(tree.size(dir, mode)),
                format::count(tree.info(dir).items)
            )
        });
    let marked_text = (!app.marked.is_empty()).then(|| {
        format!(
            "{} marked ({})",
            app.marked.len(),
            format::size(app.marked_bytes())
        )
    });
    let scan_text = app
        .progress
        .as_ref()
        .filter(|p| p.running)
        .map(|p| format!("scanning… {} items", format::count(p.entries())));
    let center_text = if app.filter_editing {
        Some((format!("filter: {}▏", app.filter), StatusSeverity::Info))
    } else {
        app.message.as_ref().map(|(text, level)| {
            (
                text.clone(),
                match level {
                    MessageLevel::Info => StatusSeverity::Info,
                    MessageLevel::Success => StatusSeverity::Success,
                    MessageLevel::Warning => StatusSeverity::Warning,
                    MessageLevel::Error => StatusSeverity::Error,
                },
            )
        })
    };
    let mut left = vec![StatusSegment::new(&left_text)];
    if let Some(text) = &marked_text {
        left.push(StatusSegment::new(text).severity(StatusSeverity::Warning));
    }
    let center: Vec<StatusSegment<'_>> = center_text
        .as_ref()
        .map(|(text, sev)| StatusSegment::new(text).severity(*sev))
        .into_iter()
        .collect();
    let mut right = Vec::new();
    if let Some(text) = &scan_text {
        right.push(StatusSegment::new(text).severity(StatusSeverity::Info));
    }
    let alerts_text = format!(
        "{} alert{}",
        app.alerts.len(),
        if app.alerts.len() == 1 { "" } else { "s" }
    );
    if !app.alerts.is_empty() {
        right.push(StatusSegment::new(&alerts_text).severity(StatusSeverity::Warning));
    }
    let mode_text = app
        .status
        .as_ref()
        .map_or("", |s| match (s.mode, s.connected) {
            (BackendMode::Local, _) => "local",
            (BackendMode::Daemon, true) => "daemon",
            (BackendMode::Daemon, false) => "daemon (offline)",
        });
    if !mode_text.is_empty() {
        right.push(StatusSegment::new(mode_text).severity(StatusSeverity::Muted));
    }
    cx.fill(rect_local(area), " ", Style::new().bg(Color::Indexed(236)));
    cx.paint_component(
        &StatusBarComponent::new("status")
            .left(&left)
            .center(&center)
            .right(&right),
        area,
    );
}

#[allow(clippy::too_many_lines)] // one hint list per view
fn render_hints<B: Backend>(app: &App<B>, cx: &mut PaintCx<'_, '_>, area: Rect) {
    let c = |ch: char| Some(Target::char(ch));
    let k = |code: KeyCode| Some(Target::code(code));
    let hints: Vec<(&str, &str, Option<Target>)> = if app.filter_editing {
        vec![
            ("type", "filter", None),
            ("enter", "keep", k(KeyCode::Enter)),
            ("esc", "clear", k(KeyCode::Escape)),
            ("↑↓", "move", None),
        ]
    } else {
        let mut hints = match app.view {
            View::Files => vec![
                ("→", "open", k(KeyCode::Right)),
                ("←", "up", k(KeyCode::Left)),
                ("space", "mark", k(KeyCode::Space)),
                ("p", "plan", c('p')),
                ("d", "delete", c('d')),
                ("i", "explain", c('i')),
                ("tab", "lens", k(KeyCode::Tab)),
                ("s/n/c/m/o", "sort", None),
                ("/", "filter", c('/')),
            ],
            View::Overview => vec![
                ("c", "clean safe", c('c')),
                ("i", "idle window", c('i')),
                ("tab", "panel", k(KeyCode::Tab)),
                ("enter", "open", k(KeyCode::Enter)),
                ("space", "mark", k(KeyCode::Space)),
                ("p", "plan marked", c('p')),
            ],
            View::Map | View::Flame => {
                let mut hints = vec![
                    ("enter", "zoom in", k(KeyCode::Enter)),
                    ("⌫", "zoom out", k(KeyCode::Backspace)),
                    ("m", "colors", c('m')),
                ];
                if app.view == View::Map {
                    hints.extend([("z", "style", c('z')), ("d", "depth", c('d'))]);
                }
                hints.extend([
                    ("c", "clean safe here", c('c')),
                    ("space", "mark", k(KeyCode::Space)),
                    ("p", "plan", c('p')),
                ]);
                hints
            }
            View::Types => vec![
                ("tab", "files", k(KeyCode::Tab)),
                ("g", "group", c('g')),
                ("M", "show on map", c('M')),
                ("enter", "open", k(KeyCode::Enter)),
                ("⌫", "up", k(KeyCode::Backspace)),
                ("c", "clean safe here", c('c')),
            ],
            View::Age => vec![
                ("←→", "age", None),
                ("tab", "files", k(KeyCode::Tab)),
                ("enter", "zoom in", k(KeyCode::Enter)),
                ("⌫", "up", k(KeyCode::Backspace)),
                ("c", "clean safe here", c('c')),
            ],
            View::Timeline => vec![
                ("←→", "move", None),
                ("s", "span", c('s')),
                ("enter", "zoom into grower", k(KeyCode::Enter)),
                ("⌫", "up", k(KeyCode::Backspace)),
                ("esc", "clear range", k(KeyCode::Escape)),
            ],
            View::Review => vec![
                ("c", "clean", c('c')),
                ("k", "keep", c('k')),
                ("x", "never ask", c('x')),
                ("s", "skip", c('s')),
                ("a", "everything", c('a')),
                ("enter", "show", k(KeyCode::Enter)),
            ],
        };
        hints.extend([
            ("1-8", "views", None),
            ("?", "help", c('?')),
            ("q", "quit", c('q')),
        ]);
        hints
    };
    chips(app, cx, area, &hints);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_degrade_with_width() {
        let wide = Columns::for_width(200);
        assert!(wide.mtime && wide.items && wide.class && wide.bar);
        let narrow = Columns::for_width(40);
        assert!(!narrow.mtime && !narrow.items);
        assert!(Columns::for_width(10).width() >= Columns::MARK + Columns::SIZE);
    }
}
