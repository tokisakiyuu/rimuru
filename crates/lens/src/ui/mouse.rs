//! Terminal mouse event normalization, drag gestures, and scrollable list hit testing.

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Position, Rect},
    widgets::ListState,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Click,
    Drag,
    Release,
    Scroll(isize),
    ScrollHorizontal(i16),
}

impl Action {
    pub fn from_event(event: MouseEvent) -> Option<(Self, Position)> {
        let action = match event.kind {
            MouseEventKind::Down(MouseButton::Left) => Self::Click,
            MouseEventKind::Drag(MouseButton::Left) => Self::Drag,
            MouseEventKind::Up(MouseButton::Left) => Self::Release,
            MouseEventKind::ScrollUp => Self::Scroll(-3),
            MouseEventKind::ScrollDown => Self::Scroll(3),
            MouseEventKind::ScrollLeft => Self::ScrollHorizontal(-4),
            MouseEventKind::ScrollRight => Self::ScrollHorizontal(4),
            _ => return None,
        };
        Some((action, Position::new(event.column, event.row)))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Gesture {
    Pending,
    HorizontalPan,
    VerticalSelect,
}

pub(super) struct Drag {
    start: Position,
    horizontal: u16,
    pub gesture: Gesture,
}

impl Drag {
    pub fn new(start: Position, horizontal: u16) -> Self {
        Self {
            start,
            horizontal,
            gesture: Gesture::Pending,
        }
    }

    pub fn update(&mut self, at: Position, allow_pan: bool) -> Gesture {
        if self.gesture == Gesture::Pending {
            if at.y != self.start.y {
                self.gesture = Gesture::VerticalSelect;
            } else if allow_pan && at.x.abs_diff(self.start.x) >= 2 {
                self.gesture = Gesture::HorizontalPan;
            }
        }
        self.gesture
    }

    pub fn horizontal_at(&self, at: Position) -> u16 {
        let offset = i32::from(self.horizontal) + i32::from(self.start.x) - i32::from(at.x);
        offset.clamp(0, i32::from(u16::MAX)) as u16
    }
}

#[derive(Default)]
pub(super) struct ListHit {
    pub area: Rect,
    offset: usize,
    manual: bool,
}

impl ListHit {
    pub fn row(&self, position: Position) -> Option<usize> {
        self.area
            .contains(position)
            .then(|| self.offset + usize::from(position.y - self.area.y))
    }

    pub fn follow(&mut self) {
        self.manual = false;
    }

    pub fn scroll(&mut self, delta: isize, count: usize) {
        self.offset = self
            .offset
            .saturating_add_signed(delta)
            .min(count.saturating_sub(usize::from(self.area.height).max(1)));
        self.manual = true;
    }

    pub fn offset(&mut self, area: Rect, count: usize, state: &ListState) -> usize {
        self.area = area;
        if self.manual {
            self.offset = self
                .offset
                .min(count.saturating_sub(usize::from(area.height).max(1)));
        } else if let Some(selected) = state.selected() {
            self.offset = state
                .offset()
                .min(selected)
                .max((selected + 1).saturating_sub(usize::from(area.height).max(1)));
        } else {
            self.offset = state.offset();
        }
        self.offset
    }
}
