//! The type view: the scope's bytes by file extension (or family), like `WinDirStat`'s
//! extension list, with the largest files of the selected type.

use std::fmt::Write as _;
use std::path::PathBuf;

use bmux_keyboard::KeyCode;
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRole;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::{display_width, truncate_to_display_width};

use crate::analysis::{Family, TypeStat};
use crate::app::{App, Handled, Key, MessageLevel, View};
use crate::backend::Backend;
use crate::dashboard::{panel, tilde};
use crate::format;
use crate::hits::{Split, Target};
use crate::palette;
use crate::render::{MUTED, SELECTED, rect_local, row, styled, write};

impl<B: Backend> App<B> {
    /// The types (or families) listed.
    pub(crate) fn type_rows(&self) -> &[TypeStat] {
        self.analysis.as_deref().map_or(&[], |a| {
            if self.types.families {
                &a.families
            } else {
                &a.types
            }
        })
    }

    /// Keeps the type view's selections in range.
    pub(crate) fn clamp_types(&mut self) {
        let len = self.type_rows().len();
        self.types.cursor = self.types.cursor.min(len.saturating_sub(1));
        let files = self
            .type_rows()
            .get(self.types.cursor)
            .map_or(0, |t| t.largest.len());
        self.types.file = self.types.file.min(files.saturating_sub(1));
    }

    /// The selected file of the type view.
    pub(crate) fn selected_type_file(&self) -> Option<PathBuf> {
        self.type_rows()
            .get(self.types.cursor)?
            .largest
            .get(self.types.file)
            .map(|(_, p)| p.clone())
    }

    /// Lights the selected extension on the map.
    pub(crate) fn highlight_type_on_map(&mut self) {
        let Some(stat) = self.type_rows().get(self.types.cursor) else {
            return;
        };
        match stat.label.strip_prefix('.') {
            Some(ext) => {
                self.map.highlight = Some(ext.to_owned());
                self.set_view(View::Map);
            }
            None => self.info(
                "only extensions can be lit on the map (g: by extension)",
                MessageLevel::Info,
            ),
        }
    }

    /// Draws the type view into `body`.
    #[allow(clippy::too_many_lines)] // two lists, a divider, and a footer
    pub(crate) fn render_types(&self, cx: &mut PaintCx<'_, '_>, body: Rect) {
        let Some(analysis) = self.analysis.as_deref() else {
            write(
                cx,
                row(body, 1),
                &styled("  breaking the folder down by type…", MUTED),
            );
            return;
        };
        if body.height < 6 {
            return;
        }
        let list_area = Rect::new(body.x, body.y, body.width, body.height - 1);
        let left_width = crate::render::percent_of(list_area.width, self.splits.types);
        let left = Rect::new(list_area.x, list_area.y, left_width, list_area.height);
        let right = Rect::new(
            list_area.x + left_width,
            list_area.y,
            list_area.width - left_width,
            list_area.height,
        );
        let title = if self.types.families {
            "By family (g: by extension)"
        } else {
            "By extension (g: by family)"
        };
        let inner = panel(cx, left, title, !self.types.files_focused);
        let rows = self.type_rows();
        let total = analysis.total.max(1);
        let max = rows.first().map_or(1, |t| t.bytes.max(1));
        let visible = usize::from(inner.height);
        let first = self.types.cursor.saturating_sub(visible.saturating_sub(1));
        let label_width = 16_usize.min(usize::from(inner.width) / 3);
        let numbers = 28_u16;
        let bar_width = inner
            .width
            .saturating_sub(u16::try_from(label_width).unwrap_or(16) + numbers + 3);
        for (offset, (index, stat)) in rows
            .iter()
            .enumerate()
            .skip(first)
            .take(visible)
            .enumerate()
        {
            let y = u16::try_from(offset).unwrap_or(u16::MAX);
            let area = row(inner, y);
            let target = Target::TypeRow(index);
            let selected = index == self.types.cursor;
            let style = if selected && !self.types.files_focused {
                SELECTED
            } else if selected || self.hovered(&target) {
                Style::new().bg(Color::Indexed(237))
            } else {
                Style::new()
            };
            cx.fill(rect_local(area), " ", style);
            let color = palette::family(stat.family.unwrap_or(Family::Other));
            let mut spans = vec![
                Span::styled("■ ", style.fg(palette::rgb(color))),
                Span::styled(
                    format!(
                        "{:<label_width$}",
                        truncate_to_display_width(&stat.label, label_width)
                    ),
                    style.add_modifier(Modifier::BOLD),
                ),
                Span::styled(" ", style),
            ];
            #[allow(clippy::cast_possible_truncation)] // at most the bar width
            let cells = ((u128::from(stat.bytes) * u128::from(bar_width)).div_ceil(u128::from(max)))
                as usize;
            spans.push(Span::styled(
                "█".repeat(cells.min(usize::from(bar_width))),
                style.fg(palette::rgb(color)),
            ));
            spans.push(Span::styled(
                " ".repeat(usize::from(bar_width).saturating_sub(cells)),
                style,
            ));
            spans.push(Span::styled(
                format!(
                    " {:>9} {:>6} {:>9}",
                    format::size(stat.bytes),
                    format::percent(stat.bytes, total).trim(),
                    format::count(stat.files)
                ),
                style,
            ));
            write(cx, area, &Line::from_spans(spans));
            self.hit(cx, area, target, HitRole::ListItem);
        }
        if rows.is_empty() {
            write(cx, row(inner, 0), &styled("no files here", MUTED));
        }

        let selected = rows.get(self.types.cursor);
        let title = selected.map_or_else(
            || "Largest files".to_owned(),
            |s| format!("Largest {} · enter open · M on map", s.label),
        );
        let inner = panel(cx, right, &title, self.types.files_focused);
        if let Some(stat) = selected {
            let visible = usize::from(inner.height);
            let first = self.types.file.saturating_sub(visible.saturating_sub(1));
            for (offset, (index, (size, path))) in stat
                .largest
                .iter()
                .enumerate()
                .skip(first)
                .take(visible)
                .enumerate()
            {
                let y = u16::try_from(offset).unwrap_or(u16::MAX);
                let area = row(inner, y);
                let target = Target::TypeFile(index);
                let is_selected = index == self.types.file && self.types.files_focused;
                let style = if is_selected {
                    SELECTED
                } else if self.hovered(&target) {
                    Style::new().bg(Color::Indexed(237))
                } else {
                    Style::new()
                };
                cx.fill(rect_local(area), " ", style);
                let size = format!("{:>9}  ", format::size(*size));
                let mark = if self.marked.contains(path) {
                    "● "
                } else {
                    "  "
                };
                let width = usize::from(inner.width).saturating_sub(display_width(&size) + 2);
                write(
                    cx,
                    area,
                    &Line::from_spans(vec![
                        Span::styled(mark, style.fg(Color::Yellow)),
                        Span::styled(size, style.add_modifier(Modifier::BOLD)),
                        Span::styled(format::truncate_left(&tilde(path), width), style),
                    ]),
                );
                self.hit(cx, area, target, HitRole::ListItem);
            }
        }
        // The divider between the lists.
        self.hit(
            cx,
            Rect::new(right.x, right.y, 1, right.height),
            Target::Split(Split::Types, list_area),
            HitRole::ResizeHandle,
        );

        let mut footer = format!(
            "  {} in {} files",
            format::size(analysis.total),
            format::count(analysis.files)
        );
        if analysis.summarized > 0 {
            let _ = write!(
                footer,
                " · {} in folders not listed by file (enter them on the map to list them)",
                format::size(analysis.summarized)
            );
        }
        if self.analysis_pending.is_some() {
            footer.push_str(" · updating…");
        }
        write(cx, row(body, body.height - 1), &styled(footer, MUTED));
    }

    /// Keys of the type view.
    pub(crate) fn handle_types_key(&mut self, key: &Key) -> Handled {
        let files = self.types.files_focused;
        match (key.code, key.ch()) {
            (KeyCode::Up, _) | (_, Some('k')) => {
                if files {
                    self.types.file = self.types.file.saturating_sub(1);
                } else {
                    self.types.cursor = self.types.cursor.saturating_sub(1);
                    self.types.file = 0;
                }
            }
            (KeyCode::Down, _) | (_, Some('j')) => {
                if files {
                    self.types.file += 1;
                } else {
                    self.types.cursor += 1;
                    self.types.file = 0;
                }
            }
            (KeyCode::Home, _) => {
                if files {
                    self.types.file = 0;
                } else {
                    self.types.cursor = 0;
                }
            }
            (KeyCode::Tab | KeyCode::Right | KeyCode::Left, _) | (_, Some('l' | 'h')) => {
                self.types.files_focused = !files;
            }
            (KeyCode::Enter, _) => {
                if files {
                    if let Some(path) = self.selected_type_file() {
                        self.show_in_browser(&path, false);
                    }
                } else {
                    self.types.files_focused = true;
                }
            }
            (KeyCode::Escape, _) if files => self.types.files_focused = false,
            (KeyCode::Backspace, _) | (_, Some('-' | 'u')) => {
                self.scope_up();
            }
            (_, Some('g')) => {
                self.types.families = !self.types.families;
                self.types.cursor = 0;
                self.types.file = 0;
            }
            (_, Some('M')) => self.highlight_type_on_map(),
            (KeyCode::Space, _) if files => {
                if let Some(path) = self.selected_type_file() {
                    if !self.marked.remove(&path) {
                        self.marked.insert(path);
                    }
                    self.types.file += 1;
                }
            }
            (_, Some('o')) => {
                if let Some(path) = self.selected_type_file() {
                    self.show_in_browser(&path, false);
                }
            }
            (_, Some('p')) => self.plan_marked_or(self.selected_type_file()),
            (_, Some('c')) => self.clean_safe_in_scope(),
            (_, Some('i')) => self.open_window_picker(),
            (_, Some('?')) => self.modal = Some(crate::app::Modal::Help { scroll: 0 }),
            (_, Some('q')) => return Handled::Quit,
            _ => return Handled::Ignored,
        }
        self.clamp_types();
        Handled::Redraw
    }
}
