//! The review queue: what is reclaimable but not safe yet (it needs a decision, or was used
//! within the idle window), biggest first, one item at a time. Clean it, keep it for 30
//! days, never be asked again, or skip it. Decisions are remembered between sessions, so the
//! queue shrinks over time.

use bclean_model::{DashboardItem, ItemStatus, kind_label};
use bmux_keyboard::KeyCode;
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRole;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::display_width;

use crate::analysis::unix_now;
use crate::app::{App, Handled, Key};
use crate::backend::{ActionOverride, Backend};
use crate::dashboard::{panel, tilde};
use crate::format;
use crate::hits::Target;
use crate::palette;
use crate::render::{MUTED, SELECTED, rect_local, row, styled, write};

/// The decision buttons: key, label.
const BUTTONS: [(char, &str); 5] = [
    ('c', "Clean"),
    ('k', "Keep 30 days"),
    ('x', "Never ask"),
    ('s', "Skip"),
    ('o', "Show in Files"),
];

impl<B: Backend> App<B> {
    /// The queue: items under the scope not safe yet (all of them with `a`), not decided
    /// on, largest first.
    pub(crate) fn review_queue(&self) -> Vec<&DashboardItem> {
        let (Some(statuses), Some(tree)) = (self.statuses.as_ref(), self.tree.as_deref()) else {
            return Vec::new();
        };
        let scope = tree.path(self.cwd);
        let now = unix_now();
        statuses
            .items
            .iter()
            .filter(|i| i.path.starts_with(&scope))
            .filter(|i| {
                self.review.everything
                    || matches!(i.status, ItemStatus::Review | ItemStatus::Recent)
            })
            .filter(|i| !self.memory.decided(&i.path, now))
            .collect()
    }

    /// Keeps the review cursor in range.
    pub(crate) fn clamp_review(&mut self) {
        let len = self.review_queue().len();
        self.review.cursor = self.review.cursor.min(len.saturating_sub(1));
    }

    /// Draws the review queue into `body`.
    #[allow(clippy::too_many_lines)] // the card, its buttons, and the queue
    pub(crate) fn render_review(&self, cx: &mut PaintCx<'_, '_>, body: Rect) {
        if self.statuses.is_none() {
            write(
                cx,
                row(body, 1),
                &styled("  loading what needs a decision…", MUTED),
            );
            return;
        }
        let queue = self.review_queue();
        if queue.is_empty() {
            write(
                cx,
                row(body, 1),
                &styled(
                    if self.review.everything {
                        "  nothing reclaimable left to decide on here"
                    } else {
                        "  nothing here needs a decision — a shows everything reclaimable, including safe and in-use items"
                    },
                    MUTED,
                ),
            );
            return;
        }
        if body.height < 12 {
            return;
        }
        let total: u64 = queue.iter().map(|i| i.size).sum();
        let cursor = self.review.cursor.min(queue.len() - 1);
        let item = queue[cursor];
        let card = Rect::new(body.x, body.y, body.width, 9);
        let inner = panel(
            cx,
            card,
            &format!(
                "{} of {} · {} {}",
                cursor + 1,
                queue.len(),
                format::size(total),
                if self.review.everything {
                    "reclaimable (a: only undecided)"
                } else {
                    "not safe yet (a: everything)"
                }
            ),
            true,
        );
        let status_style = Style::new()
            .fg(palette::rgb(palette::status(item.status)))
            .add_modifier(Modifier::BOLD);
        write(
            cx,
            row(inner, 0),
            &Line::from_spans(vec![
                Span::styled(
                    format::size(item.size),
                    Style::new()
                        .add_modifier(Modifier::BOLD)
                        .fg(Color::BrightWhite),
                ),
                Span::raw("  "),
                Span::styled(
                    format::truncate_left(
                        &tilde(&item.path),
                        usize::from(inner.width).saturating_sub(14),
                    ),
                    Style::new().add_modifier(Modifier::BOLD),
                ),
            ]),
        );
        let tag = item
            .category
            .clone()
            .unwrap_or_else(|| kind_label(item.kind).to_owned());
        let idle = item.idle_secs.map_or_else(
            || "idle time unknown".to_owned(),
            |s| format!("idle {}", format::age(s)),
        );
        write(
            cx,
            row(inner, 1),
            &Line::from_spans(vec![
                Span::styled(item.status.label(), status_style),
                Span::styled(format!(" · {tag} · {idle}"), MUTED),
            ]),
        );
        let why = item.note.clone().unwrap_or_else(|| match item.status {
            ItemStatus::Recent => format!(
                "used within the idle window ({}); safe once it has been idle longer",
                crate::app::safe_after_label(self.safe_after)
            ),
            ItemStatus::InUse => "a process is using it".to_owned(),
            ItemStatus::Safe => {
                "safe: c cleans it, or clean everything safe from the overview".to_owned()
            }
            ItemStatus::Review => "needs your decision".to_owned(),
        });
        write(cx, row(inner, 2), &styled(why, Style::new()));
        // Buttons.
        let mut x = inner.x;
        let y = inner.y + 4;
        for (key, label) in BUTTONS {
            let text = format!(" {key} {label} ");
            let width = u16::try_from(display_width(&text)).unwrap_or(0);
            if x + width > inner.right() {
                break;
            }
            let rect = Rect::new(x, y, width, 1);
            let target = Target::char(key);
            let hovered = self.hovered(&target);
            let style = match (key, hovered) {
                ('c', false) => Style::new()
                    .bg(palette::rgb(palette::SAFE))
                    .fg(Color::Black),
                ('c', true) => Style::new()
                    .bg(palette::rgb(palette::shade(palette::SAFE, 1.3)))
                    .fg(Color::Black),
                (_, true) => Style::new().bg(Color::Indexed(245)).fg(Color::Black),
                _ => Style::new().bg(Color::Indexed(238)).fg(Color::BrightWhite),
            };
            write(
                cx,
                rect,
                &Line::from_spans(vec![Span::styled(text, style.add_modifier(Modifier::BOLD))]),
            );
            self.hit(cx, rect, target, HitRole::Action);
            x += width + 2;
        }
        write(
            cx,
            row(inner, 6),
            &styled(
                "↑↓ move through the queue · enter show in Files · decisions are remembered",
                MUTED,
            ),
        );

        // The queue.
        let list = Rect::new(body.x, card.bottom(), body.width, body.height - card.height);
        let inner = panel(cx, list, "Queue", false);
        let visible = usize::from(inner.height);
        let first = cursor
            .saturating_sub(visible / 2)
            .min(queue.len().saturating_sub(visible));
        for (offset, (index, entry)) in queue
            .iter()
            .enumerate()
            .skip(first)
            .take(visible)
            .enumerate()
        {
            let area = row(inner, u16::try_from(offset).unwrap_or(u16::MAX));
            let target = Target::ReviewRow(index);
            let style = if index == cursor {
                SELECTED
            } else if self.hovered(&target) {
                Style::new().bg(Color::Indexed(237))
            } else {
                Style::new()
            };
            cx.fill(rect_local(area), " ", style);
            let size = format!("{:>9}  ", format::size(entry.size));
            let status = format!("{:<8}", entry.status.label());
            let width = usize::from(inner.width).saturating_sub(display_width(&size) + 8);
            write(
                cx,
                area,
                &Line::from_spans(vec![
                    Span::styled(size, style.add_modifier(Modifier::BOLD)),
                    Span::styled(
                        status,
                        if index == cursor {
                            style
                        } else {
                            Style::new().fg(palette::rgb(palette::status(entry.status)))
                        },
                    ),
                    Span::styled(format::truncate_left(&tilde(&entry.path), width), style),
                ]),
            );
            self.hit(cx, area, target, HitRole::ListItem);
        }
    }

    /// Keys of the review queue.
    pub(crate) fn handle_review_key(&mut self, key: &Key) -> Handled {
        let current = self
            .review_queue()
            .get(self.review.cursor)
            .map(|i| i.path.clone());
        match (key.code, key.ch()) {
            (KeyCode::Up, _) => self.review.cursor = self.review.cursor.saturating_sub(1),
            (KeyCode::Down | KeyCode::Right, _) | (_, Some('s' | 'j')) => self.review.cursor += 1,
            (KeyCode::Left, _) => self.review.cursor = self.review.cursor.saturating_sub(1),
            (KeyCode::Home, _) => self.review.cursor = 0,
            (_, Some('c')) => {
                if let Some(path) = current {
                    self.request_plan(vec![path], ActionOverride::RuleDefault);
                }
            }
            (_, Some('k')) => {
                if let Some(path) = current {
                    self.decide(&path, false);
                }
            }
            (_, Some('x')) => {
                if let Some(path) = current {
                    self.decide(&path, true);
                }
            }
            (KeyCode::Enter, _) | (_, Some('o')) => {
                if let Some(path) = current {
                    self.show_in_browser(&path, false);
                }
            }
            (_, Some('a')) => {
                self.review.everything = !self.review.everything;
                self.review.cursor = 0;
            }
            (KeyCode::Backspace, _) | (_, Some('-')) => {
                self.scope_up();
            }
            (_, Some('i')) => self.open_window_picker(),
            (_, Some('?')) => self.modal = Some(crate::app::Modal::Help { scroll: 0 }),
            (_, Some('q')) => return Handled::Quit,
            _ => return Handled::Ignored,
        }
        self.clamp_review();
        Handled::Redraw
    }
}
