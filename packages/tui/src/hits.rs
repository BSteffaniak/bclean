//! Mouse targets: what each part of the last frame does when clicked, hovered, or dragged.
//!
//! Renderers register a [`Target`] for every interactive rectangle while they paint
//! ([`crate::App::hit`]). Each registration also goes into bmux's interaction scene with a
//! role, so the terminal shows the matching pointer (a hand over buttons and rows, resize
//! arrows over splitters). Input is routed against the targets of the last painted frame,
//! topmost (last registered) first, so a modal's targets win over what is under it.

use std::path::PathBuf;

use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::geometry::{Point, Rect};

use crate::app::View;
use crate::dashboard::DashPanel;
use crate::listing::{Lens, SortBy};

/// A draggable divider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Split {
    /// Between the overview's left and right columns.
    Overview,
    /// Between the file list and the docked explain panel.
    Explain,
    /// Between the type list and its largest files.
    Types,
}

/// What a rectangle of the last frame does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Acts like pressing a key (key hints, buttons, labels that open something).
    Key(KeyStroke),
    /// Opens the idle-window picker.
    IdleWindow,
    /// Switches to a view.
    View(View),
    /// Switches the file list's lens.
    Lens(Lens),
    /// Shows a directory (a breadcrumb).
    Dir(PathBuf),
    /// Sorts the file list (a column header).
    Sort(SortBy),
    /// A row of the file list.
    Row(usize),
    /// A row of an overview panel.
    DashRow(DashPanel, usize),
    /// A path drawn as a tile or bar (map, flame chart) or listed in a view: click selects,
    /// double-click opens.
    Node(PathBuf),
    /// A row of the type list.
    TypeRow(usize),
    /// A file in the type view's largest-files list.
    TypeFile(usize),
    /// A cell of the age heatmap (row, age bucket).
    AgeCell(usize, usize),
    /// A file in the age view's largest-files list.
    AgeFile(usize),
    /// A column (sample) of the timeline.
    Day(usize),
    /// An item of the review queue.
    ReviewRow(usize),
    /// An entry of the idle-window picker.
    PickerRow(usize),
    /// An item of the clean-plan review.
    PlanRow(usize),
    /// An entry of the context menu.
    MenuItem(usize),
    /// A divider that resizes what is on either side when dragged.
    Split(Split, Rect),
    /// Outside an open modal: a click closes it.
    Backdrop,
}

impl Target {
    /// A target that presses `c`.
    #[must_use]
    pub const fn char(c: char) -> Self {
        Self::Key(char_stroke(c))
    }

    /// A target that presses `code`.
    #[must_use]
    pub const fn code(code: KeyCode) -> Self {
        Self::Key(KeyStroke::simple(code))
    }
}

/// The stroke for typing `c` (uppercase letters as shift + lowercase, as terminals send).
#[must_use]
pub const fn char_stroke(c: char) -> KeyStroke {
    if c.is_ascii_uppercase() {
        KeyStroke {
            key: KeyCode::Char(c.to_ascii_lowercase()),
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        }
    } else {
        KeyStroke::simple(KeyCode::Char(c))
    }
}

/// Targets of one frame, in paint order.
#[derive(Debug, Clone, Default)]
pub struct Hits {
    regions: Vec<(Rect, Target)>,
}

impl Hits {
    /// Registers `target` over `area`.
    pub fn push(&mut self, area: Rect, target: Target) {
        if area.width > 0 && area.height > 0 {
            self.regions.push((area, target));
        }
    }

    /// The topmost target at `point`.
    #[must_use]
    pub fn at(&self, point: Point) -> Option<&Target> {
        self.regions
            .iter()
            .rev()
            .find(|(area, _)| area.contains(point))
            .map(|(_, target)| target)
    }

    /// The area `target` was drawn at, if it was.
    #[must_use]
    pub fn area_of(&self, target: &Target) -> Option<Rect> {
        self.regions
            .iter()
            .rev()
            .find(|(_, t)| t == target)
            .map(|(area, _)| *area)
    }

    /// Number of registered targets.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.regions.len()
    }

    /// Whether nothing was registered.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    /// Every target with its area, in paint order.
    pub fn iter(&self) -> impl Iterator<Item = &(Rect, Target)> {
        self.regions.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_registered_target_wins() {
        let mut hits = Hits::default();
        hits.push(Rect::new(0, 0, 10, 10), Target::Backdrop);
        hits.push(Rect::new(2, 2, 3, 1), Target::char('c'));
        hits.push(Rect::new(0, 0, 0, 5), Target::char('x'));
        assert_eq!(hits.at(Point::new(3, 2)), Some(&Target::char('c')));
        assert_eq!(hits.at(Point::new(1, 1)), Some(&Target::Backdrop));
        assert_eq!(hits.at(Point::new(11, 1)), None);
        assert_eq!(hits.len(), 2);
        assert!(char_stroke('C').modifiers.shift);
    }
}
