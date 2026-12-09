//! The age view: a heatmap of the scope's children (rows) by how long ago their files were
//! modified (columns). Darker cells hold more bytes, so "big and untouched for a year" stands
//! out. The selected cell's largest files are listed below.

use std::path::PathBuf;

use bmux_keyboard::KeyCode;
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRole;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::{display_width, truncate_to_display_width};

use crate::analysis::{AGE_BUCKETS, AgeRow};
use crate::app::{App, Handled, Key};
use crate::backend::Backend;
use crate::dashboard::{panel, tilde};
use crate::format;
use crate::hits::Target;
use crate::palette;
use crate::render::{MUTED, SELECTED, rect_local, row, styled, write};

impl<B: Backend> App<B> {
    /// Rows of the heatmap: the scope's largest children, then the rest together.
    pub(crate) fn age_rows(&self) -> Vec<&AgeRow> {
        self.analysis.as_deref().map_or_else(Vec::new, |a| {
            a.age_rows.iter().chain(a.age_rest.as_ref()).collect()
        })
    }

    /// Keeps the age view's selections in range.
    pub(crate) fn clamp_age(&mut self) {
        let rows = self.age_rows();
        let len = rows.len();
        let files = rows
            .get(self.age.row.min(len.saturating_sub(1)))
            .map_or(0, |r| r.largest[self.age.col.min(5)].len());
        self.age.row = self.age.row.min(len.saturating_sub(1));
        self.age.col = self.age.col.min(AGE_BUCKETS.len() - 1);
        self.age.file = self.age.file.min(files.saturating_sub(1));
    }

    /// The selected file of the age view.
    pub(crate) fn selected_age_file(&self) -> Option<PathBuf> {
        let rows = self.age_rows();
        rows.get(self.age.row)?.largest[self.age.col]
            .get(self.age.file)
            .map(|(_, p)| p.clone())
    }

    /// Zooms into the selected row (a directory).
    pub(crate) fn age_zoom(&mut self) {
        let Some(row) = self
            .age_rows()
            .get(self.age.row)
            .map(|r| (r.dir, r.path.clone()))
        else {
            return;
        };
        if row.0 {
            self.zoom_into(&row.1);
            self.age.row = 0;
            self.age.file = 0;
        }
    }

    /// Draws the age view into `body`.
    #[allow(clippy::too_many_lines)] // the grid, its header, and the file list
    pub(crate) fn render_age(&self, cx: &mut PaintCx<'_, '_>, body: Rect) {
        let Some(analysis) = self.analysis.as_deref() else {
            write(
                cx,
                row(body, 1),
                &styled("  breaking the folder down by age…", MUTED),
            );
            return;
        };
        if body.height < 8 || body.width < 40 {
            return;
        }
        let rows = self.age_rows();
        let files_height = (body.height / 3).clamp(5, 12);
        let grid = Rect::new(body.x, body.y, body.width, body.height - files_height - 1);
        let files = Rect::new(body.x, grid.bottom(), body.width, files_height);
        let name_width = 24_u16.min(grid.width / 4);
        let total_width = 10_u16;
        let cell_width = (grid.width.saturating_sub(name_width + total_width + 2)) / 6;
        // Header.
        let header = row(grid, 0);
        let mut spans = vec![Span::styled(
            format!("{:<w$}", "modified", w = usize::from(name_width)),
            MUTED,
        )];
        for (label, _) in AGE_BUCKETS {
            spans.push(Span::styled(
                format!("{label:>w$}", w = usize::from(cell_width)),
                MUTED.add_modifier(Modifier::BOLD),
            ));
        }
        spans.push(Span::styled(format!("{:>10}", "total"), MUTED));
        write(cx, header, &Line::from_spans(spans));
        let max = rows
            .iter()
            .flat_map(|r| r.cells.iter().copied())
            .max()
            .unwrap_or(1)
            .max(1);
        let visible = usize::from(grid.height.saturating_sub(2));
        let first = self.age.row.saturating_sub(visible.saturating_sub(1));
        for (offset, (index, age_row)) in rows
            .iter()
            .enumerate()
            .skip(first)
            .take(visible)
            .enumerate()
        {
            let y = grid.y + 1 + u16::try_from(offset).unwrap_or(u16::MAX);
            let selected_row = index == self.age.row;
            let name = if age_row.dir {
                format!("{}/", age_row.name)
            } else {
                age_row.name.clone()
            };
            let name_style = if selected_row {
                Style::new()
                    .add_modifier(Modifier::BOLD)
                    .fg(Color::BrightWhite)
            } else {
                Style::new()
            };
            write(
                cx,
                Rect::new(grid.x, y, name_width, 1),
                &Line::from_spans(vec![Span::styled(
                    truncate_to_display_width(&name, usize::from(name_width) - 1),
                    name_style,
                )]),
            );
            for (col, bytes) in age_row.cells.iter().enumerate() {
                let x = grid.x + name_width + u16::try_from(col).unwrap_or(0) * cell_width;
                let rect = Rect::new(x, y, cell_width.saturating_sub(1), 1);
                let target = Target::AgeCell(index, col);
                #[allow(clippy::cast_precision_loss)] // shading only
                let t = if *bytes == 0 {
                    0.0
                } else {
                    0.85f64.mul_add((*bytes as f64 / max as f64).sqrt(), 0.15)
                };
                let base = palette::mix((30, 32, 38), palette::age(col), t);
                let selected = selected_row && col == self.age.col;
                let fill = if self.hovered(&target) {
                    palette::shade(base, 1.25)
                } else {
                    base
                };
                let mut style = Style::new()
                    .bg(palette::rgb(fill))
                    .fg(palette::text_on(fill));
                if selected {
                    style = style.add_modifier(Modifier::BOLD | Modifier::UNDERLINE);
                }
                cx.fill(rect_local(rect), " ", style);
                let text = if *bytes == 0 {
                    String::new()
                } else {
                    format::size(*bytes)
                };
                write(
                    cx,
                    rect,
                    &Line::from_spans(vec![Span::styled(
                        format!(
                            "{}{text:>w$}",
                            if selected { "▸" } else { " " },
                            w = usize::from(rect.width.saturating_sub(1))
                        ),
                        style,
                    )]),
                );
                self.hit(cx, rect, target, HitRole::ListItem);
            }
            let x = grid.x + name_width + 6 * cell_width;
            write(
                cx,
                Rect::new(x, y, grid.right().saturating_sub(x), 1),
                &styled(format!("{:>10}", format::size(age_row.total)), name_style),
            );
        }
        // Totals.
        let y = grid.bottom().saturating_sub(1);
        let mut spans = vec![Span::styled(
            format!("{:<w$}", "all", w = usize::from(name_width)),
            MUTED.add_modifier(Modifier::BOLD),
        )];
        for bytes in analysis.age_total {
            spans.push(Span::styled(
                format!("{:>w$}", format::size(bytes), w = usize::from(cell_width)),
                MUTED,
            ));
        }
        spans.push(Span::styled(
            format!("{:>10}", format::size(analysis.total)),
            MUTED,
        ));
        write(
            cx,
            Rect::new(grid.x, y, grid.width, 1),
            &Line::from_spans(spans),
        );

        let selected = rows.get(self.age.row);
        let title = selected.map_or_else(
            || "Largest files".to_owned(),
            |r| {
                format!(
                    "{} · modified {} · enter zoom · o show",
                    r.name, AGE_BUCKETS[self.age.col].0
                )
            },
        );
        let inner = panel(cx, files, &title, self.age.files_focused);
        if let Some(age_row) = selected {
            let list = &age_row.largest[self.age.col];
            if list.is_empty() {
                write(
                    cx,
                    row(inner, 0),
                    &styled("nothing modified in this period", MUTED),
                );
            }
            let visible = usize::from(inner.height);
            let first = self.age.file.saturating_sub(visible.saturating_sub(1));
            for (offset, (index, (size, path))) in list
                .iter()
                .enumerate()
                .skip(first)
                .take(visible)
                .enumerate()
            {
                let area = row(inner, u16::try_from(offset).unwrap_or(u16::MAX));
                let target = Target::AgeFile(index);
                let style = if self.age.files_focused && index == self.age.file {
                    SELECTED
                } else if self.hovered(&target) {
                    Style::new().bg(Color::Indexed(237))
                } else {
                    Style::new()
                };
                cx.fill(rect_local(area), " ", style);
                let size = format!("{:>9}  ", format::size(*size));
                let width = usize::from(inner.width).saturating_sub(display_width(&size));
                write(
                    cx,
                    area,
                    &Line::from_spans(vec![
                        Span::styled(size, style.add_modifier(Modifier::BOLD)),
                        Span::styled(format::truncate_left(&tilde(path), width), style),
                    ]),
                );
                self.hit(cx, area, target, HitRole::ListItem);
            }
        }
        let footer = if self.analysis_pending.is_some() {
            "  updating…"
        } else {
            "  ←→ age · ↑↓ folder · tab files · enter zoom · backspace up"
        };
        write(cx, row(body, body.height - 1), &styled(footer, MUTED));
    }

    /// Keys of the age view.
    pub(crate) fn handle_age_key(&mut self, key: &Key) -> Handled {
        let files = self.age.files_focused;
        match (key.code, key.ch()) {
            (KeyCode::Up, _) | (_, Some('k')) => {
                if files {
                    self.age.file = self.age.file.saturating_sub(1);
                } else {
                    self.age.row = self.age.row.saturating_sub(1);
                    self.age.file = 0;
                }
            }
            (KeyCode::Down, _) | (_, Some('j')) => {
                if files {
                    self.age.file += 1;
                } else {
                    self.age.row += 1;
                    self.age.file = 0;
                }
            }
            (KeyCode::Left, _) | (_, Some('h')) if !files => {
                self.age.col = self.age.col.saturating_sub(1);
                self.age.file = 0;
            }
            (KeyCode::Right, _) | (_, Some('l')) if !files => {
                self.age.col += 1;
                self.age.file = 0;
            }
            (KeyCode::Tab, _) => self.age.files_focused = !files,
            (KeyCode::Escape, _) if files => self.age.files_focused = false,
            (KeyCode::Enter, _) => {
                if files {
                    if let Some(path) = self.selected_age_file() {
                        self.show_in_browser(&path, false);
                    }
                } else {
                    self.age_zoom();
                }
            }
            (KeyCode::Backspace, _) | (_, Some('-' | 'u')) => {
                self.scope_up();
            }
            (_, Some('o')) => {
                if let Some(path) = self.selected_age_file() {
                    self.show_in_browser(&path, false);
                }
            }
            (KeyCode::Space, _) if files => {
                if let Some(path) = self.selected_age_file() {
                    if !self.marked.remove(&path) {
                        self.marked.insert(path);
                    }
                    self.age.file += 1;
                }
            }
            (_, Some('p')) => self.plan_marked_or(self.selected_age_file()),
            (_, Some('c')) => self.clean_safe_in_scope(),
            (_, Some('i')) => self.open_window_picker(),
            (_, Some('?')) => self.modal = Some(crate::app::Modal::Help { scroll: 0 }),
            (_, Some('q')) => return Handled::Quit,
            _ => return Handled::Ignored,
        }
        self.clamp_age();
        Handled::Redraw
    }
}
