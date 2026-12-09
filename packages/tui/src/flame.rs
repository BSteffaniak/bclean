//! The flame (icicle) chart: the scope on the top row, its children below it in proportion
//! to their size, their children below them, and so on. It explains deep chains
//! (`~/Library/Containers/…/Caches/…`) better than a treemap.

use std::path::PathBuf;

use bclean_tree::{EntryKind, NodeId, SizeMode, Tree};
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRole;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::truncate_to_display_width;

use crate::app::App;
use crate::backend::Backend;
use crate::format;
use crate::hits::Target;
use crate::layout::partition;
use crate::palette;
use crate::render::{MUTED, rect_local, row, styled, write};

/// One bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bar {
    /// Node.
    pub node: NodeId,
    /// Level (0: the scope).
    pub level: u16,
    /// Left offset in cells.
    pub x: u16,
    /// Width in cells.
    pub width: u16,
}

/// The bars of the chart of `dir`, `width` cells wide, at most `levels` deep.
#[must_use]
pub fn bars(tree: &Tree, dir: NodeId, width: u16, levels: u16, mode: SizeMode) -> Vec<Bar> {
    let mut out = vec![Bar {
        node: dir,
        level: 0,
        x: 0,
        width,
    }];
    let mut index = 0;
    while index < out.len() {
        let bar = out[index].clone();
        index += 1;
        if bar.level + 1 >= levels || tree.kind(bar.node) != EntryKind::Dir {
            continue;
        }
        let mut children: Vec<(u64, NodeId)> = tree
            .children(bar.node)
            .map(|id| (tree.size(id, mode), id))
            .filter(|(s, _)| *s > 0)
            .collect();
        children.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| tree.name(a.1).cmp(tree.name(b.1)))
        });
        let sizes: Vec<u64> = children.iter().map(|c| c.0).collect();
        let total = tree.size(bar.node, mode);
        for ((offset, w), (_, id)) in partition(&sizes, total, bar.width)
            .into_iter()
            .zip(&children)
        {
            if w == 0 {
                continue;
            }
            out.push(Bar {
                node: *id,
                level: bar.level + 1,
                x: bar.x + offset,
                width: w,
            });
        }
    }
    out
}

impl<B: Backend> App<B> {
    /// Draws the flame chart into `body`.
    pub(crate) fn render_flame(&mut self, cx: &mut PaintCx<'_, '_>, body: Rect) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        if body.height < 6 || body.width < 20 {
            return;
        }
        let area = Rect::new(body.x, body.y, body.width, body.height - 2);
        let strip = Rect::new(body.x, body.bottom() - 2, body.width, 2);
        let mode = self.size_mode();
        // Slivers under two cells say nothing and would stretch the chart thin.
        let all: Vec<Bar> = bars(&tree, self.cwd, area.width, area.height, mode)
            .into_iter()
            .filter(|b| b.width >= 2)
            .collect();
        let levels = all.iter().map(|b| b.level).max().unwrap_or(0) + 1;
        let row_height = (area.height / levels).clamp(1, 3);
        let shown = area.height / row_height;
        if self
            .map
            .selected
            .as_ref()
            .is_none_or(|s| !all.iter().any(|b| tree.path(b.node) == *s))
        {
            self.map.selected = all
                .get(1)
                .or_else(|| all.first())
                .map(|b| tree.path(b.node));
        }
        let mut layout = Vec::new();
        for bar in all.iter().filter(|b| b.level < shown) {
            let rect = Rect::new(
                area.x + bar.x,
                area.y + bar.level * row_height,
                bar.width,
                row_height,
            );
            let path = tree.path(bar.node);
            let target = Target::Node(path.clone());
            let selected = self.map.selected.as_ref() == Some(&path);
            let color = self.node_color(&tree, Some(bar.node), &path);
            let fill = if self.hovered(&target) || selected {
                palette::shade(color, 1.3)
            } else {
                color
            };
            let mut style = Style::new()
                .bg(palette::rgb(fill))
                .fg(palette::text_on(fill));
            if selected {
                style = style.add_modifier(Modifier::BOLD | Modifier::UNDERLINE);
            }
            cx.fill(rect_local(rect), " ", style);
            if bar.width >= 3 {
                cx.fill(
                    rect_local(Rect::new(rect.right() - 1, rect.y, 1, rect.height)),
                    "▕",
                    style.fg(palette::rgb(palette::shade(fill, 0.55))),
                );
            }
            let name = if bar.level == 0 {
                crate::dashboard::tilde(&path)
            } else {
                tree.name(bar.node).to_string_lossy().into_owned()
            };
            let label = format!(
                "{}{name} {}",
                if selected { "▸" } else { " " },
                format::size(tree.size(bar.node, mode))
            );
            if bar.width >= 4 {
                write(
                    cx,
                    Rect::new(rect.x, rect.y, rect.width - 1, 1),
                    &Line::from_spans(vec![Span::styled(
                        truncate_to_display_width(&label, usize::from(rect.width - 1)),
                        style,
                    )]),
                );
            }
            self.hit(cx, rect, target, HitRole::ListItem);
            layout.push((rect, path));
        }
        if all.len() <= 1 {
            write(
                cx,
                row(area, row_height + 1),
                &styled("  nothing inside", MUTED),
            );
        }
        self.node_layout = layout;
        self.paint_info_strip(cx, strip, &tree);
    }

    /// Flame chart navigation: up to the parent, down to the largest child, left and right
    /// along the row. Returns whether it applied (the selection is drawn).
    pub(crate) fn flame_move(&mut self, dx: i32, dy: i32) -> bool {
        let Some(tree) = self.tree.clone() else {
            return false;
        };
        let Some(selected) = self.map.selected.clone() else {
            return false;
        };
        let drawn = |p: &PathBuf| self.node_layout.iter().any(|(_, q)| q == p);
        let Some(id) = tree.find(&selected) else {
            return false;
        };
        let next = match (dx, dy) {
            (0, -1) => tree
                .parent(id)
                .filter(|_| id != self.cwd)
                .map(|p| tree.path(p)),
            (0, 1) => {
                let mode = self.size_mode();
                let mut children: Vec<NodeId> = tree.children(id).collect();
                children.sort_by_key(|c| std::cmp::Reverse(tree.size(*c, mode)));
                children
                    .into_iter()
                    .map(|c| tree.path(c))
                    .find(|p| drawn(p))
            }
            _ => {
                let Some(current) = self
                    .node_layout
                    .iter()
                    .find(|(_, p)| *p == selected)
                    .map(|(r, _)| *r)
                else {
                    return false;
                };
                self.node_layout
                    .iter()
                    .filter(|(r, _)| r.y == current.y)
                    .filter(|(r, _)| {
                        if dx > 0 {
                            r.x >= current.right()
                        } else {
                            r.right() <= current.x
                        }
                    })
                    .min_by_key(|(r, _)| {
                        if dx > 0 {
                            r.x - current.right()
                        } else {
                            current.x - r.right()
                        }
                    })
                    .map(|(_, p)| p.clone())
            }
        };
        if let Some(next) = next.filter(|p| drawn(p)) {
            self.map.selected = Some(next);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bclean_tree::EntryMeta;

    #[test]
    fn bars_split_each_level_in_proportion() {
        let mut tree = Tree::new("/r", EntryMeta::dir());
        let a = tree.add_child(NodeId::ROOT, "a".as_ref(), EntryMeta::dir());
        tree.add_child(
            a,
            "x".as_ref(),
            EntryMeta::new(EntryKind::File, 300, 300, 0),
        );
        tree.add_child(
            a,
            "y".as_ref(),
            EntryMeta::new(EntryKind::File, 300, 300, 0),
        );
        tree.add_child(
            NodeId::ROOT,
            "b".as_ref(),
            EntryMeta::new(EntryKind::File, 400, 400, 0),
        );
        tree.recompute_aggregates();
        let bars = bars(&tree, NodeId::ROOT, 100, 10, SizeMode::Allocated);
        let width_of = |name: &str| {
            bars.iter()
                .find(|b| tree.name(b.node).to_string_lossy() == name)
                .map(|b| (b.level, b.x, b.width))
        };
        assert_eq!(width_of("a"), Some((1, 0, 60)));
        assert_eq!(width_of("b"), Some((1, 60, 40)));
        assert_eq!(width_of("y"), Some((2, 30, 30)));
    }
}
