//! The timeline: the scope's size over the last 7, 30, 90, or 365 days, stacked by its
//! largest subfolders, with the cleans bclean made marked under it. Point at (or select) a
//! moment to see what grew just before it; drag across a range to see what grew in it.

use std::path::PathBuf;

use bclean_model::{PathSeries, SizeHistory};
use bmux_keyboard::KeyCode;
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRole;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::truncate_to_display_width;

use crate::analysis::unix_now;
use crate::app::{App, Handled, Key, MessageLevel};
use crate::backend::Backend;
use crate::dashboard::tilde;
use crate::format;
use crate::hits::Target;
use crate::palette::{self, Rgb};
use crate::render::{MUTED, row, styled, write};
use crate::views::TIMELINE_SPANS;

/// Subfolders stacked separately (the rest are "other").
pub const SERIES: usize = 8;

const COLORS: [Rgb; SERIES + 1] = [
    (86, 156, 214),
    (220, 140, 70),
    (106, 180, 110),
    (190, 100, 180),
    (210, 190, 80),
    (90, 190, 190),
    (200, 90, 90),
    (150, 130, 210),
    (110, 115, 125),
];
const BACKGROUND: Rgb = (26, 28, 33);

/// The stacked values of one column: per subfolder, then "other".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Column {
    /// Time the column shows.
    pub at: i64,
    /// Total size (`None`: no history yet at this time).
    pub total: Option<u64>,
    /// Per stacked series (subfolders, then "other").
    pub parts: Vec<u64>,
}

/// Columns of a chart `width` wide over `history`.
#[must_use]
pub fn columns(history: &SizeHistory, now: i64, width: usize) -> Vec<Column> {
    let Some(scope) = history.series.first() else {
        return Vec::new();
    };
    let children: &[PathSeries] = history.series.get(1..).unwrap_or_default();
    let span = (now - history.since).max(1);
    (0..width)
        .map(|i| {
            let at = history.since
                + i64::try_from(i + 1).unwrap_or(0) * span
                    / i64::try_from(width.max(1)).unwrap_or(1);
            let total = scope.at(at);
            let mut parts: Vec<u64> = children.iter().map(|c| c.at(at).unwrap_or(0)).collect();
            let sum: u64 = parts.iter().sum();
            parts.push(total.unwrap_or(0).saturating_sub(sum));
            Column { at, total, parts }
        })
        .collect()
}

impl<B: Backend> App<B> {
    /// Columns of the current chart (needs its width).
    fn timeline_columns(&self, width: usize) -> Vec<Column> {
        self.history
            .as_deref()
            .map_or_else(Vec::new, |h| columns(h, unix_now(), width))
    }

    /// Names of the stacked series.
    fn series_names(&self) -> Vec<String> {
        let Some(history) = self.history.as_deref() else {
            return Vec::new();
        };
        let mut names: Vec<String> = history
            .series
            .iter()
            .skip(1)
            .map(|s| {
                s.path
                    .file_name()
                    .map_or_else(|| tilde(&s.path), |n| n.to_string_lossy().into_owned())
            })
            .collect();
        names.push("other".to_owned());
        names
    }

    /// Draws the timeline into `body`.
    #[allow(clippy::too_many_lines)] // chart, axis, legend, readout
    pub(crate) fn render_timeline(&mut self, cx: &mut PaintCx<'_, '_>, body: Rect) {
        let span_label = format!("{} days", self.timeline.days());
        let Some(history) = self.history.clone() else {
            write(cx, row(body, 1), &styled("  loading size history…", MUTED));
            return;
        };
        let scope_path = self.tree.as_deref().map(|t| t.path(self.cwd));
        if history.series.first().map(|s| &s.path) != scope_path.as_ref() {
            write(cx, row(body, 1), &styled("  loading size history…", MUTED));
            return;
        }
        if history.series.first().is_none_or(|s| s.points.is_empty()) {
            write(
                cx,
                row(body, 1),
                &styled(
                    format!(
                        "  no size history for this folder in the last {span_label} — bclean records \
                         folders above a size threshold a few levels deep; try a parent (backspace)"
                    ),
                    MUTED,
                ),
            );
            return;
        }
        if body.height < 10 || body.width < 50 {
            return;
        }
        let legend_width = 42_u16.min(body.width / 3);
        let chart = Rect::new(
            body.x + 11,
            body.y,
            body.width - legend_width - 12,
            body.height - 6,
        );
        let width = usize::from(chart.width);
        self.node_layout_width = width;
        let cols = self.timeline_columns(width);
        let max = cols
            .iter()
            .filter_map(|c| c.total)
            .max()
            .unwrap_or(1)
            .max(1);
        let names = self.series_names();
        // Y axis labels.
        for (fraction, y) in [(1.0, 0), (0.5, chart.height / 2), (0.0, chart.height - 1)] {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let value = (max as f64 * fraction) as u64;
            write(
                cx,
                Rect::new(body.x, chart.y + y, 10, 1),
                &styled(format!("{:>10}", format::size(value)), MUTED),
            );
        }
        let pixels = usize::from(chart.height) * 2;
        let range = self.timeline.range;
        let cursor = self
            .timeline
            .cursor
            .unwrap_or_else(|| width.saturating_sub(1))
            .min(width.saturating_sub(1));
        let hovered = match &self.hover {
            Some(Target::Day(i)) => Some(*i),
            _ => None,
        };
        for (x, column) in cols.iter().enumerate() {
            // Pixel heights of each stacked part, bottom up.
            let mut bounds = Vec::with_capacity(column.parts.len());
            let mut acc = 0_u64;
            for part in &column.parts {
                acc += part;
                #[allow(clippy::cast_possible_truncation)] // at most `pixels`
                bounds.push(((u128::from(acc) * pixels as u128) / u128::from(max)) as usize);
            }
            let in_range = range.is_some_and(|(a, b)| x >= a && x <= b);
            let lit = x == cursor || Some(x) == hovered || in_range;
            let pixel = |p: usize| -> Rgb {
                // p counts from the bottom.
                let color = bounds
                    .iter()
                    .position(|&b| p < b)
                    .map_or(BACKGROUND, |i| COLORS[i.min(COLORS.len() - 1)]);
                if column.total.is_none() {
                    BACKGROUND
                } else if lit {
                    palette::shade(color, if color == BACKGROUND { 1.8 } else { 1.3 })
                } else {
                    color
                }
            };
            for y in 0..chart.height {
                let top = pixels - 1 - usize::from(y) * 2;
                let (upper, lower) = (pixel(top), pixel(top.saturating_sub(1)));
                cx.set_cell(
                    i32::from(chart.x) + i32::try_from(x).unwrap_or(0),
                    i64::from(chart.y + y),
                    "▀",
                    Style::new().fg(palette::rgb(upper)).bg(palette::rgb(lower)),
                );
            }
            self.hit(
                cx,
                Rect::new(
                    chart.x + u16::try_from(x).unwrap_or(0),
                    chart.y,
                    1,
                    chart.height + 1,
                ),
                Target::Day(x),
                HitRole::ListItem,
            );
        }
        // Clean markers and date ticks.
        let marks_y = chart.bottom();
        let span = (unix_now() - history.since).max(1);
        for clean in &history.cleans {
            let x = usize::try_from(
                (clean.at - history.since) * i64::try_from(width).unwrap_or(0) / span,
            )
            .unwrap_or(0)
            .min(width.saturating_sub(1));
            cx.set_cell(
                i32::from(chart.x) + i32::try_from(x).unwrap_or(0),
                i64::from(marks_y),
                "▲",
                Style::new().fg(palette::rgb(palette::SAFE)),
            );
        }
        let ticks = 4.min(width / 12).max(1);
        for tick in 0..=ticks {
            let x = (width.saturating_sub(10)) * tick / ticks;
            let at = history.since
                + span * i64::try_from(x).unwrap_or(0) / i64::try_from(width.max(1)).unwrap_or(1);
            write(
                cx,
                Rect::new(chart.x + u16::try_from(x).unwrap_or(0), marks_y + 1, 10, 1),
                &styled(format::date(at), MUTED),
            );
        }
        // Legend: each series with its size now and its change over the span.
        let legend = Rect::new(
            body.right() - legend_width,
            body.y,
            legend_width,
            chart.height,
        );
        let first = cols.iter().find(|c| c.total.is_some());
        let last = cols.last();
        write(
            cx,
            row(legend, 0),
            &styled(
                format!("last {span_label} (s: span)"),
                Style::new().add_modifier(Modifier::BOLD),
            ),
        );
        for (i, name) in names.iter().enumerate() {
            let y = 1 + u16::try_from(i).unwrap_or(0);
            if y >= legend.height {
                break;
            }
            let now_size = last.map_or(0, |c| c.parts.get(i).copied().unwrap_or(0));
            let then = first.map_or(0, |c| c.parts.get(i).copied().unwrap_or(0));
            let delta = i128::from(now_size) - i128::from(then);
            let color = COLORS[i.min(COLORS.len() - 1)];
            let mut spans = vec![
                Span::styled("■ ", Style::new().fg(palette::rgb(color))),
                Span::raw(format!("{:<16}", truncate_to_display_width(name, 15))),
                Span::styled(format!("{:>9}", format::size(now_size)), Style::new()),
            ];
            spans.push(Span::styled(
                format!(" {}", signed(delta)),
                delta_style(delta),
            ));
            let area = row(legend, y);
            write(cx, area, &Line::from_spans(spans));
            if let Some(path) = history.series.get(i + 1).map(|s| s.path.clone()) {
                self.hit(cx, area, Target::Node(path), HitRole::ListItem);
            }
        }

        // Readout: the moment pointed at (or the dragged range), and what grew.
        let readout = Rect::new(body.x, marks_y + 2, body.width, 3);
        let (from, to) = range.unwrap_or_else(|| {
            let at = hovered.unwrap_or(cursor);
            (at.saturating_sub(1), at)
        });
        let (Some(a), Some(b)) = (cols.get(from), cols.get(to)) else {
            return;
        };
        let total_delta = i128::from(b.total.unwrap_or(0)) - i128::from(a.total.unwrap_or(0));
        let what = if range.is_some() {
            format!("{} → {}", format::datetime(a.at), format::datetime(b.at))
        } else {
            format!("{} ", format::datetime(b.at))
        };
        write(
            cx,
            row(readout, 0),
            &Line::from_spans(vec![
                Span::styled(
                    format!(" {what}  "),
                    Style::new().add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!("{} ", format::size(b.total.unwrap_or(0)))),
                Span::styled(signed(total_delta), delta_style(total_delta)),
                Span::styled(
                    if range.is_some() {
                        "  over the range (esc clears)"
                    } else {
                        "  since the column before (drag to pick a range)"
                    },
                    MUTED,
                ),
            ]),
        );
        let mut growth: Vec<(i128, &str)> = names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                (
                    i128::from(b.parts.get(i).copied().unwrap_or(0))
                        - i128::from(a.parts.get(i).copied().unwrap_or(0)),
                    n.as_str(),
                )
            })
            .filter(|(d, _)| *d != 0)
            .collect();
        growth.sort_by_key(|(d, _)| std::cmp::Reverse(d.unsigned_abs()));
        let mut spans = vec![Span::styled(" changed: ", MUTED)];
        if growth.is_empty() {
            spans.push(Span::styled("nothing", MUTED));
        }
        for (delta, name) in growth.iter().take(5) {
            spans.push(Span::raw(format!("{name} ")));
            spans.push(Span::styled(
                format!("{}   ", signed(*delta)),
                delta_style(*delta),
            ));
        }
        write(cx, row(readout, 1), &Line::from_spans(spans));
        let cleaned: Vec<String> = history
            .cleans
            .iter()
            .filter(|c| c.at > a.at && c.at <= b.at)
            .map(|c| format!("{} ({})", tilde(&c.path), format::size(c.freed)))
            .collect();
        if !cleaned.is_empty() {
            write(
                cx,
                row(readout, 2),
                &Line::from_spans(vec![
                    Span::styled(" ▲ cleaned: ", Style::new().fg(palette::rgb(palette::SAFE))),
                    Span::styled(cleaned.join(", "), MUTED),
                ]),
            );
        }
    }

    /// The subfolder that grew most at the selection (for enter).
    fn timeline_grower(&self) -> Option<PathBuf> {
        let history = self.history.as_deref()?;
        let width = self.node_layout_width.max(1);
        let cols = columns(history, unix_now(), width);
        let (a, b) = self.timeline.range.unwrap_or_else(|| {
            let at = self.timeline.cursor.unwrap_or(width - 1).min(width - 1);
            (at.saturating_sub(1), at)
        });
        let (a, b) = (cols.get(a)?, cols.get(b)?);
        (0..history.series.len().saturating_sub(1))
            .max_by_key(|&i| i128::from(b.parts[i]) - i128::from(a.parts[i]))
            .and_then(|i| history.series.get(i + 1))
            .map(|s| s.path.clone())
    }

    /// Keys of the timeline.
    pub(crate) fn handle_timeline_key(&mut self, key: &Key) -> Handled {
        let last = self.node_layout_width.saturating_sub(1);
        let cursor = self.timeline.cursor.unwrap_or(last);
        match (key.code, key.ch()) {
            (KeyCode::Left, _) | (_, Some('h')) => {
                self.timeline.cursor = Some(cursor.saturating_sub(1));
                self.timeline.range = None;
            }
            (KeyCode::Right, _) | (_, Some('l')) => {
                self.timeline.cursor = Some((cursor + 1).min(last));
                self.timeline.range = None;
            }
            (KeyCode::Home, _) => self.timeline.cursor = Some(0),
            (KeyCode::End, _) => self.timeline.cursor = None,
            (_, Some(c @ ('s' | 'S'))) => {
                let n = TIMELINE_SPANS.len();
                self.timeline.span = if c == 's' {
                    (self.timeline.span + 1) % n
                } else {
                    (self.timeline.span + n - 1) % n
                };
                self.timeline.cursor = None;
                self.timeline.range = None;
                self.info(
                    format!("last {} days", self.timeline.days()),
                    MessageLevel::Info,
                );
            }
            (KeyCode::Escape, _) => {
                if self.timeline.range.take().is_none() {
                    return Handled::Ignored;
                }
            }
            (KeyCode::Enter, _) => {
                if let Some(path) = self.timeline_grower() {
                    self.zoom_into(&path);
                }
            }
            (KeyCode::Backspace, _) | (_, Some('-' | 'u')) => {
                self.scope_up();
            }
            (_, Some('r')) => {
                self.history_requested = None;
                self.info("reloading history…", MessageLevel::Info);
            }
            (_, Some('i')) => self.open_window_picker(),
            (_, Some('?')) => self.modal = Some(crate::app::Modal::Help { scroll: 0 }),
            (_, Some('q')) => return Handled::Quit,
            _ => return Handled::Ignored,
        }
        Handled::Redraw
    }
}

/// `+1.2 GiB`, `-300 MiB`, or `±0`.
fn signed(delta: i128) -> String {
    let size = format::size(u64::try_from(delta.unsigned_abs()).unwrap_or(u64::MAX));
    match delta.signum() {
        1 => format!("+{size}"),
        -1 => format!("-{size}"),
        _ => "±0".to_owned(),
    }
}

const fn delta_style(delta: i128) -> Style {
    match delta.signum() {
        1 => Style::new().fg(Color::Yellow),
        -1 => Style::new().fg(Color::Green),
        _ => MUTED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_stack_children_and_the_rest() {
        let history = SizeHistory {
            since: 0,
            series: vec![
                PathSeries {
                    path: "/r".into(),
                    points: vec![(0, 100), (50, 160)],
                },
                PathSeries {
                    path: "/r/a".into(),
                    points: vec![(0, 40), (50, 90)],
                },
            ],
            cleans: Vec::new(),
        };
        let cols = columns(&history, 100, 4);
        assert_eq!(cols.len(), 4);
        assert_eq!(cols[0].total, Some(100));
        assert_eq!(cols[0].parts, vec![40, 60]);
        assert_eq!(cols[3].parts, vec![90, 70]);
        assert_eq!(signed(-5), "-5 B");
    }
}
