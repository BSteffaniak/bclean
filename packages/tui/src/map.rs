//! The map: a treemap of the scope, like `WinDirStat`'s, and what it shares with the flame
//! chart (colors, the info strip, keys).
//!
//! Two styles: labeled tiles (directory frames with a title row, names and sizes inside tiles
//! big enough) and dense cushions (half-block "pixels" doubling the vertical resolution,
//! shaded like `WinDirStat`'s cushions, no labels). Colors mean status, file type, kind, or
//! age (`m` cycles). The arrow keys move between tiles, enter zooms in, backspace zooms out.

use std::path::{Path, PathBuf};

use bclean_model::ItemStatus;
use bclean_tree::{EntryKind, NodeFlags, NodeId, SizeMode, Tree};
use bmux_keyboard::KeyCode;
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRole;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::{display_width, truncate_to_display_width};

use crate::analysis::{Family, age_bucket, extension, unix_now};
use crate::app::{App, Handled, Key, MessageLevel};
use crate::backend::{ActionOverride, Backend};
use crate::format;
use crate::hits::Target;
use crate::layout::{FRect, squarify};
use crate::palette::{self, Rgb};
use crate::render::{MUTED, rect_local, row, styled, write};
use crate::views::ColorBy;

/// Most levels drawn below the scope.
pub const MAX_DEPTH: u8 = 6;

/// One drawn tile.
#[derive(Debug, Clone)]
pub struct Tile {
    /// What it stands for (for "N small items", the directory holding them).
    pub path: PathBuf,
    /// Node (`None` for the "small items" tile).
    pub node: Option<NodeId>,
    /// Where (in layout units: cells, or half-cells vertically when dense).
    pub rect: FRect,
    /// Depth below the scope (1: its children).
    pub depth: u8,
    /// A directory frame with a title row (its children are separate tiles).
    pub frame: bool,
    /// Items folded into a "small items" tile.
    pub folded: usize,
}

/// Lays the children of `dir` out in `rect`, down to `depth` levels. `title` rows are taken
/// off directory frames big enough for one; children smaller than `min_area` are folded into
/// one tile.
#[allow(clippy::too_many_arguments)] // the recursion's parameters
fn lay_out(
    tree: &Tree,
    dir: NodeId,
    rect: FRect,
    level: u8,
    depth: u8,
    mode: SizeMode,
    titles: bool,
    min_area: f64,
    out: &mut Vec<Tile>,
) {
    let mut children: Vec<(u64, NodeId)> = tree
        .children(dir)
        .map(|id| (tree.size(id, mode), id))
        .filter(|(size, _)| *size > 0)
        .collect();
    if children.is_empty() {
        return;
    }
    children.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| tree.name(a.1).cmp(tree.name(b.1)))
    });
    let total: u64 = children.iter().map(|c| c.0).sum();
    // Fold the tail that would be too small to see or click.
    #[allow(clippy::cast_precision_loss)] // areas
    let per_byte = rect.area() / total.max(1) as f64;
    let mut keep = children.len();
    #[allow(clippy::cast_precision_loss)] // areas
    let too_small = |size: u64| (size as f64) * per_byte < min_area;
    while keep > 1 && too_small(children[keep - 1].0) {
        keep -= 1;
    }
    let folded: u64 = children[keep..].iter().map(|c| c.0).sum();
    let mut sizes: Vec<u64> = children[..keep].iter().map(|c| c.0).collect();
    if folded > 0 {
        sizes.push(folded);
    }
    let rects = squarify(&sizes, rect);
    for (index, r) in rects.into_iter().enumerate() {
        if r.w <= 0.0 || r.h <= 0.0 {
            continue;
        }
        if index >= keep {
            out.push(Tile {
                path: tree.path(dir),
                node: None,
                rect: r,
                depth: level,
                frame: false,
                folded: children.len() - keep,
            });
            continue;
        }
        let id = children[index].1;
        let has_children = tree.kind(id) == EntryKind::Dir && tree.has_children(id);
        let descend = level < depth && has_children;
        let (cw, ch) = (r.w, r.h);
        let has_title_row = descend && titles && ch >= 3.0 && cw >= 8.0;
        let deep_enough = descend && (!titles || has_title_row) && cw >= 2.0 && ch >= 2.0;
        out.push(Tile {
            path: tree.path(id),
            node: Some(id),
            rect: r,
            depth: level,
            frame: deep_enough,
            folded: 0,
        });
        if deep_enough {
            let inner = if titles {
                FRect::new(r.x, r.y + 1.0, r.w, r.h - 1.0)
            } else {
                r
            };
            lay_out(
                tree,
                id,
                inner,
                level + 1,
                depth,
                mode,
                titles,
                min_area,
                out,
            );
        }
    }
}

/// The tiles of the map of `dir` in `area`.
#[must_use]
pub fn tiles(
    tree: &Tree,
    dir: NodeId,
    area: Rect,
    depth: u8,
    dense: bool,
    mode: SizeMode,
) -> Vec<Tile> {
    let mut out = Vec::new();
    let (h, min_area, depth) = if dense {
        (f64::from(area.height) * 2.0, 1.0, MAX_DEPTH)
    } else {
        (f64::from(area.height), 3.0, depth)
    };
    let rect = FRect::new(0.0, 0.0, f64::from(area.width), h);
    lay_out(tree, dir, rect, 1, depth, mode, !dense, min_area, &mut out);
    out
}

impl<B: Backend> App<B> {
    /// The fill color of `node` (at `path`) for the current color mode.
    pub(crate) fn node_color(&self, tree: &Tree, node: Option<NodeId>, path: &Path) -> Rgb {
        let Some(id) = node else {
            return palette::FRAME;
        };
        let name = tree.name(id).to_string_lossy();
        let is_file = tree.kind(id) != EntryKind::Dir;
        let summarized = tree.flags(id).contains(NodeFlags::SUMMARIZED) && !tree.has_children(id);
        if let Some(ext) = &self.map.highlight {
            let matches = is_file && extension(&name).as_deref() == Some(ext.as_str());
            return if matches {
                palette::shade(palette::family(Family::of(ext)), 1.15)
            } else {
                palette::shade(palette::PLAIN, 0.45)
            };
        }
        let base = match self.map.color {
            ColorBy::Status => self.statuses.as_ref().map_or(palette::PLAIN, |statuses| {
                statuses.item_at(path).map_or_else(
                    || {
                        if is_file {
                            palette::PLAIN
                        } else {
                            statuses.inside(path).map_or(palette::PLAIN, |status| {
                                palette::mix(palette::status(status), palette::PLAIN, 0.55)
                            })
                        }
                    },
                    |item| palette::status(item.status),
                )
            }),
            ColorBy::Type => {
                if summarized {
                    palette::SUMMARIZED
                } else if is_file {
                    extension(&name).map_or(palette::PLAIN, |ext| palette::family(Family::of(&ext)))
                } else {
                    palette::PLAIN
                }
            }
            ColorBy::Kind => {
                let mut current = Some(id);
                let mut color = palette::PLAIN;
                while let Some(n) = current {
                    if let Some(class) = self.classes.get(n) {
                        color = palette::kind(class.ephemeral.as_ref().map(|e| e.kind));
                        break;
                    }
                    if n == self.cwd {
                        break;
                    }
                    current = tree.parent(n);
                }
                color
            }
            ColorBy::Age => palette::age(age_bucket(tree.info(id).max_mtime, unix_now())),
        };
        palette::shade(base, palette::jitter(&name))
    }

    /// Legend of the current color mode.
    pub(crate) fn color_legend(&self) -> Vec<(Rgb, String)> {
        if let Some(ext) = &self.map.highlight {
            return vec![
                (palette::family(Family::of(ext)), format!(".{ext} files")),
                (
                    palette::shade(palette::PLAIN, 0.45),
                    "everything else".to_owned(),
                ),
            ];
        }
        match self.map.color {
            ColorBy::Status => {
                let mut legend = vec![
                    (palette::SAFE, "safe".to_owned()),
                    (palette::IN_USE, "in use".to_owned()),
                    (palette::RECENT, "recent".to_owned()),
                    (palette::REVIEW, "review".to_owned()),
                    (palette::PLAIN, "not reclaimable".to_owned()),
                ];
                if self.statuses.is_none() {
                    legend.push((palette::FRAME, "loading statuses…".to_owned()));
                }
                legend
            }
            ColorBy::Type => [
                Family::Video,
                Family::Images,
                Family::Archives,
                Family::DiskImages,
                Family::Documents,
                Family::Code,
                Family::Binaries,
                Family::Databases,
                Family::Summarized,
            ]
            .into_iter()
            .map(|f| (palette::family(f), f.label().to_owned()))
            .collect(),
            ColorBy::Kind => vec![
                (
                    palette::kind(Some(bclean_model::EphemeralKind::BuildArtifact)),
                    "build".to_owned(),
                ),
                (
                    palette::kind(Some(bclean_model::EphemeralKind::Dependencies)),
                    "deps".to_owned(),
                ),
                (
                    palette::kind(Some(bclean_model::EphemeralKind::PackageCache)),
                    "caches".to_owned(),
                ),
                (
                    palette::kind(Some(bclean_model::EphemeralKind::Temp)),
                    "temp & logs".to_owned(),
                ),
                (
                    palette::kind(Some(bclean_model::EphemeralKind::VmImage)),
                    "VMs & sims".to_owned(),
                ),
                (palette::PLAIN, "unclassified".to_owned()),
            ],
            ColorBy::Age => crate::analysis::AGE_BUCKETS
                .iter()
                .enumerate()
                .map(|(i, (label, _))| (palette::age(i), (*label).to_owned()))
                .collect(),
        }
    }

    /// Draws the map into `body`.
    pub(crate) fn render_map(&mut self, cx: &mut PaintCx<'_, '_>, body: Rect) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        if body.height < 6 || body.width < 20 {
            return;
        }
        let area = Rect::new(body.x, body.y, body.width, body.height - 2);
        let strip = Rect::new(body.x, body.bottom() - 2, body.width, 2);
        let mode = self.size_mode();
        let tiles = tiles(&tree, self.cwd, area, self.map.depth, self.map.dense, mode);
        if tiles.is_empty() {
            write(cx, row(area, 1), &styled("  nothing here", MUTED));
        }
        self.ensure_selection(&tiles);
        if self.map.dense {
            self.paint_dense(cx, area, &tree, &tiles);
        } else {
            self.paint_labeled(cx, area, &tree, &tiles);
        }
        self.node_layout = tiles
            .iter()
            .filter(|t| !t.frame)
            .map(|t| (cell_rect(t.rect, area, self.map.dense), t.path.clone()))
            .collect();
        self.paint_info_strip(cx, strip, &tree);
    }

    /// Selects the largest tile when nothing (or something no longer drawn) is selected.
    fn ensure_selection(&mut self, tiles: &[Tile]) {
        let drawn = |p: &Path| tiles.iter().any(|t| t.path == p);
        if self.map.selected.as_deref().is_some_and(drawn) {
            return;
        }
        self.map.selected = tiles.iter().find(|t| !t.frame).map(|t| t.path.clone());
    }

    #[allow(clippy::too_many_lines)] // frames, then tiles with labels, marks, and targets
    fn paint_labeled(&self, cx: &mut PaintCx<'_, '_>, area: Rect, tree: &Tree, tiles: &[Tile]) {
        let selected = self.map.selected.clone();
        for tile in tiles {
            let rect = cell_rect(tile.rect, area, false);
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            let target = Target::Node(tile.path.clone());
            let hovered = self.hovered(&target);
            if tile.frame {
                let base = palette::shade(palette::FRAME, f64::from(tile.depth).mul_add(0.08, 1.0));
                let fill = if hovered {
                    palette::shade(base, 1.2)
                } else {
                    base
                };
                cx.fill(rect_local(rect), " ", Style::new().bg(palette::rgb(fill)));
                let size = tile.node.map_or(0, |id| tree.size(id, self.size_mode()));
                let name = tile.node.map_or_else(String::new, |id| {
                    tree.name(id).to_string_lossy().into_owned()
                });
                let title = format!(" {name}/ {} ", format::size(size));
                write(
                    cx,
                    Rect::new(rect.x, rect.y, rect.width, 1),
                    &Line::from_spans(vec![Span::styled(
                        truncate_to_display_width(&title, usize::from(rect.width)),
                        Style::new()
                            .bg(palette::rgb(fill))
                            .fg(Color::Rgb(220, 220, 225))
                            .add_modifier(Modifier::BOLD),
                    )]),
                );
                // The title row selects and zooms the directory itself.
                self.hit(
                    cx,
                    Rect::new(rect.x, rect.y, rect.width, 1),
                    target,
                    HitRole::ListItem,
                );
                continue;
            }
            let color = self.node_color(tree, tile.node, &tile.path);
            let fill = if hovered {
                palette::shade(color, 1.25)
            } else {
                color
            };
            let style = Style::new()
                .bg(palette::rgb(fill))
                .fg(palette::text_on(fill));
            let summarized = tile.node.is_some_and(|id| {
                tree.flags(id).contains(NodeFlags::SUMMARIZED) && !tree.has_children(id)
            });
            cx.fill(
                rect_local(rect),
                if summarized { "░" } else { " " },
                style.fg(palette::rgb(palette::shade(fill, 0.8))),
            );
            // Separate neighbors of the same color with a darker right edge.
            if rect.width >= 3 {
                cx.fill(
                    rect_local(Rect::new(rect.right() - 1, rect.y, 1, rect.height)),
                    "▕",
                    Style::new()
                        .bg(palette::rgb(fill))
                        .fg(palette::rgb(palette::shade(fill, 0.6))),
                );
            }
            let (name, size) = if tile.node.is_none() {
                (format!("{} small", tile.folded), String::new())
            } else {
                let id = tile.node.unwrap_or(NodeId::ROOT);
                let mut name = tree.name(id).to_string_lossy().into_owned();
                if tree.kind(id) == EntryKind::Dir {
                    name.push('/');
                }
                (name, format::size(tree.size(id, self.size_mode())))
            };
            // Labels sit inside the frame the selection outline draws on the edges.
            let is_selected = selected.as_ref() == Some(&tile.path);
            let inset = u16::from(rect.width >= 4);
            let top = u16::from(is_selected && rect.height >= 3);
            let width = usize::from(rect.width.saturating_sub(1 + inset * 2));
            let mut lines = Vec::new();
            if width >= 3 {
                let one_line =
                    rect.height - top < 2 && display_width(&name) + display_width(&size) < width;
                if one_line {
                    lines.push((format!("{name} {size}"), true));
                } else {
                    lines.push((name, true));
                    if !size.is_empty() {
                        lines.push((size, false));
                    }
                }
                if summarized {
                    lines.push(("not listed · enter loads it".to_owned(), false));
                }
            }
            for (offset, (text, bold)) in lines.into_iter().enumerate() {
                let y = rect.y + top + u16::try_from(offset).unwrap_or(u16::MAX);
                if y >= rect.bottom().saturating_sub(top) {
                    break;
                }
                let line_style = if bold {
                    style.add_modifier(Modifier::BOLD)
                } else {
                    style
                };
                write(
                    cx,
                    Rect::new(rect.x + inset, y, u16::try_from(width).unwrap_or(0), 1),
                    &Line::from_spans(vec![Span::styled(
                        truncate_to_display_width(&text, width),
                        line_style,
                    )]),
                );
            }
            if self.marked.contains(&tile.path) && rect.width >= 2 {
                write(
                    cx,
                    Rect::new(rect.right().saturating_sub(2), rect.y, 1, 1),
                    &Line::from_spans(vec![Span::styled("●", style.fg(Color::BrightYellow))]),
                );
            }
            self.hit(cx, rect, target, HitRole::ListItem);
        }
        if let Some(tile) = selected
            .as_ref()
            .and_then(|s| tiles.iter().find(|t| &t.path == s && !t.frame))
        {
            outline(cx, cell_rect(tile.rect, area, false));
        }
    }

    fn paint_dense(&self, cx: &mut PaintCx<'_, '_>, area: Rect, tree: &Tree, tiles: &[Tile]) {
        let (w, h) = (usize::from(area.width), usize::from(area.height) * 2);
        let mut pixels = vec![palette::FRAME; w * h];
        for tile in tiles.iter().filter(|t| !t.frame) {
            let color = self.node_color(tree, tile.node, &tile.path);
            let hovered = self.hovered(&Target::Node(tile.path.clone()));
            let color = if hovered {
                palette::shade(color, 1.25)
            } else {
                color
            };
            let (x0, y0, tw, th) = tile.rect.cells();
            let (x0, y0, tw, th) = (
                usize::from(x0),
                usize::from(y0),
                usize::from(tw).max(1),
                usize::from(th).max(1),
            );
            for py in y0..(y0 + th).min(h) {
                for px in x0..(x0 + tw).min(w) {
                    #[allow(clippy::cast_precision_loss)] // pixel positions
                    let (u, v) = ((px - x0) as f64 / tw as f64, (py - y0) as f64 / th as f64);
                    // Cushion: lit from the top left, darker toward the bottom right edge.
                    let (du, dv) = (u - 0.35, v - 0.3);
                    let light = 0.55f64.mul_add(-du.mul_add(du, dv * dv), 1.12);
                    pixels[py * w + px] = palette::shade(color, light.clamp(0.55, 1.15));
                }
            }
        }
        for y in 0..area.height {
            for x in 0..area.width {
                let (ux, uy) = (usize::from(x), usize::from(y) * 2);
                let top = pixels[uy * w + ux];
                let bottom = pixels[(uy + 1).min(h - 1) * w + ux];
                cx.set_cell(
                    i32::from(area.x + x),
                    i64::from(area.y + y),
                    "▀",
                    Style::new().fg(palette::rgb(top)).bg(palette::rgb(bottom)),
                );
            }
        }
        // Small tiles first, so a big one never hides a small one's target.
        let mut order: Vec<&Tile> = tiles.iter().filter(|t| !t.frame).collect();
        order.sort_by(|a, b| b.rect.area().total_cmp(&a.rect.area()));
        for tile in order {
            self.hit(
                cx,
                cell_rect(tile.rect, area, true),
                Target::Node(tile.path.clone()),
                HitRole::ListItem,
            );
        }
        if let Some(tile) = self
            .map
            .selected
            .as_ref()
            .and_then(|s| tiles.iter().find(|t| &t.path == s && !t.frame))
        {
            outline(cx, cell_rect(tile.rect, area, true));
        }
    }

    /// Two rows under the map or flame chart: what the pointer is over (or the selection),
    /// then the color legend.
    pub(crate) fn paint_info_strip(&self, cx: &mut PaintCx<'_, '_>, area: Rect, tree: &Tree) {
        let hovered = match &self.hover {
            Some(Target::Node(path)) => Some(path.clone()),
            _ => None,
        };
        let shown = hovered.or_else(|| self.map.selected.clone());
        cx.fill(rect_local(area), " ", Style::new().bg(Color::Indexed(235)));
        let base = Style::new().bg(Color::Indexed(235));
        if let Some(path) = shown {
            let mut spans = vec![Span::styled(
                format!(" {} ", crate::dashboard::tilde(&path)),
                base.add_modifier(Modifier::BOLD),
            )];
            if let Some(id) = tree.find(&path) {
                let info = tree.info(id);
                let size = tree.size(id, self.size_mode());
                spans.push(Span::styled(
                    format!(
                        "· {} · {} of {} · {} items · modified {} ago ",
                        format::size(size),
                        format::percent(size, tree.size(self.cwd, self.size_mode())).trim(),
                        crate::dashboard::tilde(&tree.path(self.cwd)),
                        format::count(info.items),
                        format::age(u64::try_from(unix_now() - info.max_mtime).unwrap_or(0))
                    ),
                    base.patch(MUTED),
                ));
            }
            if let Some(item) = self.statuses.as_ref().and_then(|s| s.item_at(&path)) {
                spans.push(Span::styled(
                    format!("· {}", item.status.label()),
                    base.fg(palette::rgb(palette::status(item.status)))
                        .add_modifier(Modifier::BOLD),
                ));
                if let Some(note) = &item.note {
                    spans.push(Span::styled(format!(": {note}"), base.patch(MUTED)));
                }
                if item.status == ItemStatus::Safe {
                    spans.push(Span::styled(
                        format!(" ({} reclaimable)", format::size(item.size)),
                        base.patch(MUTED),
                    ));
                }
            }
            write(cx, row(area, 0), &Line::from_spans(spans));
        }
        let mut legend = vec![Span::styled(
            format!(
                " {}: ",
                if self.map.highlight.is_some() {
                    "highlight"
                } else {
                    self.map.color.label()
                }
            ),
            base.patch(MUTED),
        )];
        for (color, label) in self.color_legend() {
            legend.push(Span::styled("■ ", base.fg(palette::rgb(color))));
            legend.push(Span::styled(format!("{label}  "), base));
        }
        write(cx, row(area, 1), &Line::from_spans(legend));
    }

    /// Keys of the map (and of the flame chart, with `flame`).
    pub(crate) fn handle_map_key(&mut self, key: &Key, flame: bool) -> Handled {
        match (key.code, key.ch()) {
            (KeyCode::Up, _) | (_, Some('k')) => self.step(flame, 0, -1),
            (KeyCode::Down, _) | (_, Some('j')) => self.step(flame, 0, 1),
            (KeyCode::Left, _) | (_, Some('h')) => self.step(flame, -1, 0),
            (KeyCode::Right, _) | (_, Some('l')) => self.step(flame, 1, 0),
            (KeyCode::Enter, _) => {
                if let Some(selected) = self.map.selected.clone() {
                    let step = if flame {
                        Some(selected.clone())
                    } else {
                        self.child_of_scope(&selected)
                    };
                    if let Some(step) = step {
                        self.zoom_into(&step);
                        // Keep heading toward what was selected.
                        if selected.starts_with(&step) && selected != step {
                            self.map.selected = Some(selected);
                        }
                    }
                }
            }
            (KeyCode::Backspace, _) | (_, Some('-' | 'u')) => {
                if !self.scope_up() {
                    self.info("already at the top", MessageLevel::Info);
                }
            }
            (KeyCode::Escape, _) => {
                if self.map.highlight.take().is_none() {
                    return Handled::Ignored;
                }
            }
            (KeyCode::Space, _) => {
                if let Some(path) = self.map.selected.clone()
                    && !self.marked.remove(&path)
                {
                    self.marked.insert(path);
                }
            }
            (_, Some('m')) => {
                self.map.highlight = None;
                self.map.color = self.map.color.next();
                self.info(
                    format!("colors: {}", self.map.color.label()),
                    MessageLevel::Info,
                );
            }
            (_, Some('z')) if !flame => {
                self.map.dense = !self.map.dense;
                self.info(
                    if self.map.dense {
                        "dense cushions (z: labeled tiles)"
                    } else {
                        "labeled tiles (z: dense cushions)"
                    },
                    MessageLevel::Info,
                );
            }
            (_, Some('d')) if !flame => {
                self.map.depth = if self.map.depth >= 4 {
                    1
                } else {
                    self.map.depth + 1
                };
                self.info(format!("depth {}", self.map.depth), MessageLevel::Info);
            }
            (_, Some('c')) => self.clean_safe_in_scope(),
            (_, Some('o')) => {
                if let Some(path) = self.map.selected.clone() {
                    self.show_in_browser(&path, false);
                }
            }
            (_, Some('p')) => self.plan_marked_or(self.map.selected.clone()),
            (_, Some('x')) => {
                let count = self.marked.len();
                self.marked.clear();
                self.info(format!("cleared {count} marks"), MessageLevel::Info);
            }
            (_, Some('i')) => self.open_window_picker(),
            (_, Some('?')) => self.modal = Some(crate::app::Modal::Help { scroll: 0 }),
            (_, Some('q')) => return Handled::Quit,
            _ => return Handled::Ignored,
        }
        Handled::Redraw
    }

    /// Plans the marked items, or `fallback` when nothing is marked.
    pub(crate) fn plan_marked_or(&mut self, fallback: Option<PathBuf>) {
        let paths = if self.marked.is_empty() {
            fallback.into_iter().collect()
        } else {
            crate::listing::top_level_paths(self.marked.iter().cloned())
        };
        self.request_plan(paths, ActionOverride::RuleDefault);
    }

    fn step(&mut self, flame: bool, dx: i32, dy: i32) {
        if !(flame && self.flame_move(dx, dy)) {
            self.move_selection(dx, dy);
        }
    }

    /// Moves the selection to the nearest tile or bar in direction (`dx`, `dy`).
    fn move_selection(&mut self, dx: i32, dy: i32) {
        let layout = &self.node_layout;
        let Some(current) = self
            .map
            .selected
            .as_ref()
            .and_then(|s| layout.iter().find(|(_, p)| p == s))
            .map(|(r, _)| *r)
        else {
            self.map.selected = layout.first().map(|(_, p)| p.clone());
            return;
        };
        if let Some(next) = nearest(layout, current, dx, dy) {
            self.map.selected = Some(next);
        }
    }
}

/// The tile nearest to `from` in direction (`dx`, `dy`): beyond its edge that way, scored by
/// distance along the direction plus twice the offset across it.
#[must_use]
pub fn nearest(layout: &[(Rect, PathBuf)], from: Rect, dx: i32, dy: i32) -> Option<PathBuf> {
    let center = |r: Rect| {
        (
            i32::from(r.x) * 2 + i32::from(r.width),
            i32::from(r.y) * 2 + i32::from(r.height),
        )
    };
    let (fx, fy) = center(from);
    layout
        .iter()
        .filter(|(r, _)| *r != from)
        .filter(|(r, _)| match (dx, dy) {
            (1, _) => r.x >= from.right(),
            (-1, _) => r.right() <= from.x,
            (_, 1) => r.y >= from.bottom(),
            _ => r.bottom() <= from.y,
        })
        .min_by_key(|(r, _)| {
            let (cx, cy) = center(*r);
            let (along, across) = if dx == 0 {
                ((cy - fy).abs(), (cx - fx).abs())
            } else {
                ((cx - fx).abs(), (cy - fy).abs())
            };
            along + across * 2
        })
        .map(|(_, p)| p.clone())
}

/// A tile's rectangle in terminal cells (dense layouts are in half cells vertically).
#[must_use]
pub fn cell_rect(rect: FRect, area: Rect, dense: bool) -> Rect {
    let snapped = if dense {
        let top = (rect.y * 0.5).floor();
        let end = rect.y + rect.h;
        let bottom = (end / 2.0).ceil();
        FRect::new(rect.x, top, rect.w, bottom - top)
    } else {
        rect
    };
    let (left, top, width, height) = snapped.cells();
    let left = area.x.saturating_add(left).min(area.right());
    let top = area.y.saturating_add(top).min(area.bottom());
    Rect::new(
        left,
        top,
        width.max(u16::from(rect.w > 0.0)).min(area.right() - left),
        height.max(u16::from(rect.h > 0.0)).min(area.bottom() - top),
    )
}

/// Draws a bright frame around `rect` (the selection).
pub fn outline(cx: &mut PaintCx<'_, '_>, rect: Rect) {
    let style = Style::new()
        .fg(Color::BrightWhite)
        .add_modifier(Modifier::BOLD);
    let (x0, y0) = (i32::from(rect.x), i64::from(rect.y));
    let (x1, y1) = (
        i32::from(rect.right().saturating_sub(1)),
        i64::from(rect.bottom().saturating_sub(1)),
    );
    if rect.width < 2 || rect.height < 2 {
        cx.restyle(
            rect_local(rect),
            Style::new().add_modifier(Modifier::REVERSED),
        );
        return;
    }
    for x in x0..=x1 {
        cx.replace_cell(
            x,
            y0,
            if x == x0 {
                "┏"
            } else if x == x1 {
                "┓"
            } else {
                "━"
            },
            style,
        );
        cx.replace_cell(
            x,
            y1,
            if x == x0 {
                "┗"
            } else if x == x1 {
                "┛"
            } else {
                "━"
            },
            style,
        );
    }
    for y in (y0 + 1)..y1 {
        cx.replace_cell(x0, y, "┃", style);
        cx.replace_cell(x1, y, "┃", style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bclean_tree::EntryMeta;

    fn sample() -> Tree {
        let mut tree = Tree::new("/r", EntryMeta::dir());
        let a = tree.add_child(NodeId::ROOT, "a".as_ref(), EntryMeta::dir());
        for (name, size) in [("big", 600), ("mid", 200)] {
            tree.add_child(
                a,
                name.as_ref(),
                EntryMeta::new(EntryKind::File, size, size, 0),
            );
        }
        tree.add_child(
            NodeId::ROOT,
            "b".as_ref(),
            EntryMeta::new(EntryKind::File, 200, 200, 0),
        );
        for i in 0..50 {
            tree.add_child(
                NodeId::ROOT,
                format!("tiny{i}").as_ref(),
                EntryMeta::new(EntryKind::File, 1, 1, 0),
            );
        }
        tree.recompute_aggregates();
        tree
    }

    #[test]
    fn tiles_nest_frames_and_fold_small_items() {
        let tree = sample();
        let tiles = tiles(
            &tree,
            NodeId::ROOT,
            Rect::new(0, 0, 40, 12),
            3,
            false,
            SizeMode::Allocated,
        );
        let a = tiles.iter().find(|t| t.path == Path::new("/r/a")).unwrap();
        assert!(a.frame);
        assert!(
            tiles
                .iter()
                .any(|t| t.path == Path::new("/r/a/big") && t.depth == 2)
        );
        let folded = tiles.iter().find(|t| t.node.is_none()).unwrap();
        assert_eq!(folded.folded, 50);
        let dense = super::tiles(
            &tree,
            NodeId::ROOT,
            Rect::new(0, 0, 40, 12),
            3,
            true,
            SizeMode::Allocated,
        );
        assert!(dense.iter().all(|t| t.rect.y + t.rect.h <= 24.0 + 1e-9));
    }

    #[test]
    fn nearest_moves_in_the_asked_direction() {
        let layout = vec![
            (Rect::new(0, 0, 10, 5), PathBuf::from("/tl")),
            (Rect::new(10, 0, 10, 5), PathBuf::from("/tr")),
            (Rect::new(0, 5, 20, 5), PathBuf::from("/bottom")),
        ];
        let tl = layout[0].0;
        assert_eq!(nearest(&layout, tl, 1, 0), Some(PathBuf::from("/tr")));
        assert_eq!(nearest(&layout, tl, 0, 1), Some(PathBuf::from("/bottom")));
        assert_eq!(nearest(&layout, tl, -1, 0), None);
    }
}
