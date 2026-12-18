//! Mouse input: clicks, double clicks, right-click menus, scrolling, hover, and drags, routed
//! against the targets of the last painted frame (see [`crate::hits`]).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bclean_model::ActionSpec;
use bclean_tree::{EntryKind, NodeId};
use bmux_keyboard::KeyCode;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind, MouseModifiers};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::PaintCx;
use bmux_tui_components::panel_layout::Arrangement;
use bmux_tui_components::uniform_list::UniformList;

use crate::app::{App, Handled, Key, Menu, MessageLevel, Modal, PanelKey, View};
use crate::backend::{ActionOverride, Backend};
use crate::dashboard::DashPanel;
use crate::hits::{Split, Target};
use crate::views::ReviewMemory;

/// Two clicks on one target within this long are a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(450);

/// A drag in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drag {
    /// Moving a divider inside `area`.
    Split(Split, Rect),
    /// Selecting a range of timeline columns from the first.
    Timeline(usize),
}

/// An entry of the context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    /// Show it in the file list.
    Open,
    /// Make it the scope (map, flame chart, …).
    Zoom,
    /// Mark or unmark it.
    Mark,
    /// Plan cleaning it with its rule's action.
    Clean,
    /// Plan deleting it.
    Delete,
    /// Show why it is classified as it is.
    Explain,
    /// Show it in the system file manager.
    Reveal,
    /// Don't ask about it in the review for 30 days.
    Keep,
    /// Never ask about it in the review.
    Ignore,
}

impl MenuAction {
    /// Menu text.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Open => "Show in Files",
            Self::Zoom => "Zoom into it",
            Self::Mark => "Mark / unmark",
            Self::Clean => "Clean…",
            Self::Delete => "Delete…",
            Self::Explain => "Explain",
            Self::Reveal => {
                if cfg!(target_os = "macos") {
                    "Reveal in Finder"
                } else {
                    "Show in file manager"
                }
            }
            Self::Keep => "Keep (don't ask for 30 days)",
            Self::Ignore => "Never ask about it",
        }
    }
}

impl<B: Backend> App<B> {
    /// Registers `target` over `area` for this frame, with the pointer role `role` (a hand
    /// for actions and rows, resize arrows for dividers).
    pub(crate) fn hit(&self, cx: &mut PaintCx<'_, '_>, area: Rect, target: Target, role: HitRole) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let mut hits = self.hits.borrow_mut();
        let id = format!("bclean.{}", hits.len());
        cx.push_hit(
            HitRegion::new(id, area)
                .role(role)
                .hoverable(true)
                .layer(self.hit_layer.get()),
        );
        hits.push(area, target);
    }

    /// Registers the dividers of `split`'s layout as arranged in `area`.
    pub(crate) fn split_hits(
        &self,
        cx: &mut PaintCx<'_, '_>,
        split: Split,
        area: Rect,
        arrangement: &Arrangement<PanelKey>,
    ) {
        for divider in &arrangement.dividers {
            self.hit(
                cx,
                divider.rect,
                Target::Split(split, area),
                HitRole::ResizeHandle,
            );
        }
    }

    /// Whether the pointer is over `target`.
    pub(crate) fn hovered(&self, target: &Target) -> bool {
        self.hover.as_ref() == Some(target)
    }

    /// Handles one mouse event.
    pub(crate) fn handle_mouse(&mut self, mouse: &MouseEvent, event: &Event) -> Handled {
        let point = mouse.position;
        let target = self.frame_hits.at(point).cloned();
        match mouse.kind {
            MouseEventKind::Move => {
                if self.hover == target {
                    Handled::Ignored
                } else {
                    self.hover = target;
                    Handled::Redraw
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.message = None;
                let Some(target) = target else {
                    return Handled::Ignored;
                };
                let double = self
                    .last_click
                    .as_ref()
                    .is_some_and(|(t, at)| *t == target && at.elapsed() < DOUBLE_CLICK);
                self.last_click = if double {
                    None
                } else {
                    Some((target.clone(), Instant::now()))
                };
                self.click(&target, double, mouse.modifiers, point)
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.message = None;
                target.map_or(Handled::Ignored, |target| self.open_menu(&target, point))
            }
            // The "back" button of five-button mice.
            MouseEventKind::Down(MouseButton::Other(8)) => {
                if self.modal.is_some() {
                    return Handled::Ignored;
                }
                if self.view == View::Files {
                    self.go_up();
                } else {
                    self.scope_up();
                }
                Handled::Redraw
            }
            MouseEventKind::Drag(MouseButton::Left) => self.drag_to(point, target.as_ref()),
            MouseEventKind::Up(MouseButton::Left) => {
                if self.drag.take().is_some() {
                    Handled::Redraw
                } else {
                    Handled::Ignored
                }
            }
            MouseEventKind::ScrollUp => self.scroll(target.as_ref(), -1, event),
            MouseEventKind::ScrollDown => self.scroll(target.as_ref(), 1, event),
            _ => Handled::Ignored,
        }
    }

    #[allow(clippy::too_many_lines)] // one arm per kind of target
    fn click(
        &mut self,
        target: &Target,
        double: bool,
        modifiers: MouseModifiers,
        point: Point,
    ) -> Handled {
        match target {
            Target::Key(stroke) => return self.handle_key(*stroke),
            Target::IdleWindow => {
                self.modal = None;
                self.open_window_picker();
            }
            Target::View(view) => self.set_view(*view),
            Target::Lens(lens) => {
                self.set_view(View::Files);
                self.set_lens(*lens);
            }
            Target::Dir(path) => {
                if let Some(id) = self.tree.as_deref().and_then(|t| t.find(path)) {
                    self.set_scope(id);
                }
            }
            Target::Sort(by) => self.set_sort(*by),
            Target::Row(index) => self.click_row(*index, double, modifiers),
            Target::DashRow(panel, index) => {
                self.dash.focus = *panel;
                self.dash.selected[panel_index(*panel)] = *index;
                if double {
                    self.dash_open();
                }
            }
            Target::Node(path) => self.click_node(path, double),
            Target::TypeRow(index) => {
                self.types.cursor = *index;
                self.types.file = 0;
                self.types.files_focused = false;
                if double {
                    self.highlight_type_on_map();
                }
            }
            Target::TypeFile(index) => {
                self.types.file = *index;
                self.types.files_focused = true;
                if double && let Some(path) = self.selected_type_file() {
                    self.show_in_browser(&path, false);
                }
            }
            Target::AgeCell(row, col) => {
                self.age.row = *row;
                self.age.col = *col;
                self.age.file = 0;
                self.age.files_focused = false;
                if double {
                    self.age_zoom();
                }
            }
            Target::AgeFile(index) => {
                self.age.file = *index;
                self.age.files_focused = true;
                if double && let Some(path) = self.selected_age_file() {
                    self.show_in_browser(&path, false);
                }
            }
            Target::Day(column) => {
                self.timeline.cursor = Some(*column);
                self.timeline.range = None;
                self.drag = Some(Drag::Timeline(*column));
            }
            Target::ReviewRow(index) => {
                self.review.cursor = *index;
                if double && let Some(item) = self.review_queue().get(*index) {
                    let path = item.path.clone();
                    self.show_in_browser(&path, false);
                }
            }
            Target::PickerRow(index) => {
                // One click chooses, like a menu.
                if let Some(Modal::WindowPicker { cursor }) = self.modal.as_mut() {
                    *cursor = *index;
                }
                return self.handle_key(bmux_keyboard::KeyStroke::simple(KeyCode::Enter));
            }
            Target::PlanRow(index) => {
                let on_checkbox = self
                    .frame_hits
                    .area_of(target)
                    .is_some_and(|area| point.x < area.x + 6);
                if let Some(Modal::PlanPreview { cursor, .. }) = self.modal.as_mut() {
                    *cursor = *index;
                }
                if on_checkbox || double {
                    return self.handle_key(bmux_keyboard::KeyStroke::simple(KeyCode::Space));
                }
            }
            Target::MenuItem(index) => {
                if let Some(Modal::Menu(menu)) = self.modal.take() {
                    self.run_menu(&menu, *index);
                }
            }
            Target::Split(split, area) => self.drag = Some(Drag::Split(*split, *area)),
            Target::Backdrop => return self.close_modal_by_click(),
        }
        Handled::Redraw
    }

    /// A click outside an open modal: closes it as escape would, except while cleaning.
    fn close_modal_by_click(&mut self) -> Handled {
        match &self.modal {
            Some(Modal::Execution(exec)) if exec.report.is_none() => Handled::Ignored,
            Some(_) => self.handle_key(bmux_keyboard::KeyStroke::simple(KeyCode::Escape)),
            None => Handled::Ignored,
        }
    }

    /// A click on a file-list row: select; double-click opens; shift-click marks the range
    /// from the last clicked row; ctrl- or alt-click toggles the row's mark.
    fn click_row(&mut self, index: usize, double: bool, modifiers: MouseModifiers) {
        let listing = self.listing();
        let Some(tree) = self.tree.clone() else {
            return;
        };
        if index >= listing.len() {
            return;
        }
        if modifiers.shift
            && let Some(anchor) = self.anchor
        {
            let (lo, hi) = (anchor.min(index), anchor.max(index).min(listing.len() - 1));
            for id in &listing[lo..=hi] {
                if *id != NodeId::ROOT {
                    self.marked.insert(tree.path(*id));
                }
            }
            self.rows.selected = index;
            return;
        }
        self.rows.selected = index;
        self.anchor = Some(index);
        if modifiers.ctrl || modifiers.alt {
            let path = tree.path(listing[index]);
            if !self.marked.remove(&path) {
                self.marked.insert(path);
            }
            return;
        }
        if double {
            self.open_selected();
        }
    }

    /// A click on a tile or bar: select it; double-click zooms into it (a directory) or
    /// shows it in the file list (a file).
    fn click_node(&mut self, path: &Path, double: bool) {
        self.map.selected = Some(path.to_path_buf());
        if double {
            self.zoom_into(path);
        }
    }

    /// Makes `path` the scope if it is a directory (expanding a summarized one), or shows it
    /// in the file list.
    pub(crate) fn zoom_into(&mut self, path: &Path) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let Some(id) = tree.find(path) else {
            return;
        };
        if tree.kind(id) != EntryKind::Dir {
            self.show_in_browser(path, false);
            return;
        }
        if tree.flags(id).contains(bclean_tree::NodeFlags::SUMMARIZED) && !tree.has_children(id) {
            // Load its contents; the scope moves there once they arrive.
            let path = path.to_path_buf();
            if self.expanding.insert(path.clone()) {
                self.backend.expand(path.clone());
            }
            self.info(
                format!("loading {}…", tree.name(id).to_string_lossy()),
                MessageLevel::Info,
            );
            self.enter_after_expand = Some(path);
            return;
        }
        self.set_scope(id);
        self.map.selected = None;
    }

    fn drag_to(&mut self, point: Point, target: Option<&Target>) -> Handled {
        match self.drag {
            Some(Drag::Split(split, area)) => {
                if self.splits.drag(split, area, point.x) {
                    Handled::Redraw
                } else {
                    Handled::Ignored
                }
            }
            Some(Drag::Timeline(start)) => {
                if let Some(Target::Day(column)) = target
                    && *column != start
                {
                    self.timeline.range = Some((start.min(*column), start.max(*column)));
                    self.timeline.cursor = Some(*column);
                    return Handled::Redraw;
                }
                Handled::Ignored
            }
            _ => Handled::Ignored,
        }
    }

    /// The wheel: scrolls lists, zooms the map and flame chart, changes the timeline span.
    fn scroll(&mut self, target: Option<&Target>, delta: isize, event: &Event) -> Handled {
        if let Some(modal) = self.modal.as_mut() {
            match modal {
                Modal::PlanPreview { plan, cursor, .. } => {
                    *cursor = cursor
                        .saturating_add_signed(delta * 3)
                        .min(plan.items.len().saturating_sub(1));
                }
                Modal::Help { scroll } => *scroll = scroll.saturating_add_signed(delta * 3),
                Modal::WindowPicker { cursor } => {
                    *cursor = cursor
                        .saturating_add_signed(delta)
                        .min(bclean_model::SAFE_AFTER_STEPS.len() - 1);
                }
                Modal::Menu(menu) => {
                    menu.cursor = menu
                        .cursor
                        .saturating_add_signed(delta)
                        .min(menu.items.len().saturating_sub(1));
                }
                _ => return Handled::Ignored,
            }
            return Handled::Redraw;
        }
        match self.view {
            View::Files => {
                let list = UniformList::new("rows", self.listing().len());
                list.handle_event(self.list_area, &mut self.rows, event);
            }
            View::Overview => {
                if let Some(Target::DashRow(panel, _)) = target {
                    self.dash.focus = *panel;
                }
                let len = self.dashboard.as_deref().map_or(0, |summary| {
                    crate::dashboard::rows(summary, &self.dash, self.dash.focus)
                });
                self.dash.move_by(delta, len);
            }
            View::Map | View::Flame => {
                if delta < 0 {
                    // In toward what the pointer is over.
                    if let Some(Target::Node(path)) = target {
                        let child = self.child_of_scope(path);
                        if let Some(child) = child {
                            self.zoom_into(&child);
                        }
                    }
                } else {
                    self.scope_up();
                }
            }
            View::Types => {
                if matches!(target, Some(Target::TypeFile(_))) {
                    self.types.files_focused = true;
                    self.types.file = self.types.file.saturating_add_signed(delta);
                } else {
                    self.types.files_focused = false;
                    self.types.cursor = self.types.cursor.saturating_add_signed(delta);
                    self.types.file = 0;
                }
                self.clamp_types();
            }
            View::Age => {
                if matches!(target, Some(Target::AgeFile(_))) {
                    self.age.files_focused = true;
                    self.age.file = self.age.file.saturating_add_signed(delta);
                } else {
                    self.age.row = self.age.row.saturating_add_signed(delta);
                    self.age.file = 0;
                }
                self.clamp_age();
            }
            View::Timeline => {
                let spans = crate::views::TIMELINE_SPANS.len();
                self.timeline.span = if delta > 0 {
                    (self.timeline.span + 1).min(spans - 1)
                } else {
                    self.timeline.span.saturating_sub(1)
                };
                self.timeline.cursor = None;
                self.timeline.range = None;
            }
            View::Review => {
                self.review.cursor = self.review.cursor.saturating_add_signed(delta);
                self.clamp_review();
            }
        }
        Handled::Redraw
    }

    /// The child of the scope on the way to `path` (the tile to zoom into).
    pub(crate) fn child_of_scope(&self, path: &Path) -> Option<PathBuf> {
        let tree = self.tree.as_deref()?;
        let scope = tree.path(self.cwd);
        let rest = path.strip_prefix(&scope).ok()?;
        let first = rest.components().next()?;
        Some(scope.join(first))
    }

    /// The path a target stands for, for the context menu.
    fn target_path(&mut self, target: &Target) -> Option<PathBuf> {
        match target {
            Target::Row(index) => {
                let listing = self.listing();
                let id = *listing.get(*index)?;
                self.rows.selected = *index;
                self.tree.as_deref().map(|t| t.path(id))
            }
            Target::DashRow(panel, index) => {
                self.dash.focus = *panel;
                self.dash.selected[panel_index(*panel)] = *index;
                let summary = self.dashboard.as_deref()?;
                match panel {
                    DashPanel::Wins => summary.top_items.get(*index).map(|i| i.path.clone()),
                    DashPanel::Projects => summary.projects.get(*index).map(|p| p.path.clone()),
                    DashPanel::Growth => crate::dashboard::growth(summary, &self.dash)
                        .get(*index)
                        .map(|g| g.path.clone()),
                    DashPanel::Kinds => None,
                }
            }
            Target::Node(path) => {
                self.map.selected = Some(path.clone());
                Some(path.clone())
            }
            Target::TypeFile(index) => {
                self.types.file = *index;
                self.types.files_focused = true;
                self.selected_type_file()
            }
            Target::AgeFile(index) => {
                self.age.file = *index;
                self.age.files_focused = true;
                self.selected_age_file()
            }
            Target::ReviewRow(index) => {
                self.review.cursor = *index;
                self.review_queue().get(*index).map(|i| i.path.clone())
            }
            _ => None,
        }
    }

    fn open_menu(&mut self, target: &Target, point: Point) -> Handled {
        if self.modal.is_some() && !matches!(self.modal, Some(Modal::Menu(_))) {
            return Handled::Ignored;
        }
        self.modal = None;
        let Some(path) = self.target_path(target) else {
            return Handled::Redraw;
        };
        let tree = self.tree.clone();
        let node = tree
            .as_deref()
            .and_then(|t| t.find(&path).map(|id| (t, id)));
        let is_dir = node.is_some_and(|(t, id)| t.kind(id) == EntryKind::Dir);
        let is_root = node.is_some_and(|(_, id)| id == NodeId::ROOT);
        let reclaimable = self
            .statuses
            .as_ref()
            .and_then(|s| s.item_at(&path))
            .is_some()
            || node.is_some_and(|(_, id)| self.classes.get(id).is_some_and(|c| c.is_reclaimable()));
        let mut items = vec![MenuAction::Open];
        if is_dir {
            items.push(MenuAction::Zoom);
        }
        if node.is_some() && !is_root {
            items.extend([MenuAction::Mark, MenuAction::Clean, MenuAction::Delete]);
        }
        if node.is_some() {
            items.push(MenuAction::Explain);
        }
        items.push(MenuAction::Reveal);
        if reclaimable {
            items.extend([MenuAction::Keep, MenuAction::Ignore]);
        }
        self.modal = Some(Modal::Menu(Menu {
            path,
            at: (point.x, point.y),
            items,
            cursor: 0,
        }));
        Handled::Redraw
    }

    /// Keys of the context menu.
    pub(crate) fn handle_menu_key(&mut self, key: &Key, mut menu: Menu) -> Handled {
        let last = menu.items.len().saturating_sub(1);
        match (key.code, key.ch()) {
            (KeyCode::Escape, _) | (_, Some('q')) => {
                self.after_modal_closed();
                return Handled::Redraw;
            }
            (KeyCode::Enter, _) => {
                let index = menu.cursor;
                self.run_menu(&menu, index);
                return Handled::Redraw;
            }
            (KeyCode::Up, _) | (_, Some('k')) => menu.cursor = menu.cursor.saturating_sub(1),
            (KeyCode::Down, _) | (_, Some('j')) => menu.cursor = (menu.cursor + 1).min(last),
            _ => {}
        }
        self.modal = Some(Modal::Menu(menu));
        Handled::Redraw
    }

    fn run_menu(&mut self, menu: &Menu, index: usize) {
        self.modal = None;
        let Some(action) = menu.items.get(index).copied() else {
            return;
        };
        let path = menu.path.clone();
        match action {
            MenuAction::Open => self.show_in_browser(&path, false),
            MenuAction::Zoom => {
                if self.view == View::Files || self.view == View::Overview {
                    self.set_view(View::Map);
                }
                self.zoom_into(&path);
            }
            MenuAction::Mark => {
                if !self.marked.remove(&path) {
                    self.marked.insert(path);
                }
            }
            MenuAction::Clean => self.request_plan(vec![path], ActionOverride::RuleDefault),
            MenuAction::Delete => {
                self.request_plan(vec![path], ActionOverride::Force(ActionSpec::Delete));
            }
            MenuAction::Explain => {
                self.show_in_browser(&path, false);
                self.splits.set_explain_open(true);
            }
            MenuAction::Reveal => match reveal(&path) {
                Ok(()) => self.info(
                    format!("revealed {}", crate::dashboard::tilde(&path)),
                    MessageLevel::Info,
                ),
                Err(e) => self.info(format!("cannot reveal it: {e}"), MessageLevel::Error),
            },
            MenuAction::Keep => self.decide(&path, false),
            MenuAction::Ignore => self.decide(&path, true),
        }
        if self.modal.is_none() {
            self.after_modal_closed();
        }
    }

    /// Records a review decision about `path`: never ask again, or not for 30 days.
    pub(crate) fn decide(&mut self, path: &Path, forever: bool) {
        let label = crate::dashboard::tilde(path);
        if forever {
            self.memory.ignored.insert(path.to_path_buf());
            self.info(format!("won't ask about {label} again"), MessageLevel::Info);
        } else {
            let until = crate::analysis::unix_now() + ReviewMemory::KEEP_SECS;
            self.memory.kept.insert(path.to_path_buf(), until);
            self.info(format!("keeping {label} for 30 days"), MessageLevel::Info);
        }
        self.clamp_review();
    }
}

const fn panel_index(panel: DashPanel) -> usize {
    match panel {
        DashPanel::Wins => 0,
        DashPanel::Projects => 1,
        DashPanel::Kinds => 2,
        DashPanel::Growth => 3,
    }
}

/// Shows `path` in the system file manager.
fn reveal(path: &Path) -> std::io::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg("-R").arg(path);
        c
    } else if cfg!(windows) {
        let mut c = std::process::Command::new("explorer");
        c.arg(format!("/select,{}", path.display()));
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path.parent().unwrap_or(path));
        c
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}
