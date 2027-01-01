//! Terminal drawing geometry in cells and host pixels.

pub use ratatui::layout::Rect;

use crate::graphics::Metrics;

/// An absolute terminal rectangle in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawArea {
    pub cells: Rect,
    pub pixels: PixelRect,
    pub cell_width_px: u16,
    pub cell_height_px: u16,
    /// False when the terminal supplied no pixel dimensions and estimates are in use.
    pub pixels_measured: bool,
}

impl DrawArea {
    pub(crate) fn measure(cells: Rect, metrics: Metrics) -> Self {
        let horizontal = |value| u32::from(value) * u32::from(metrics.width);
        let vertical = |value| u32::from(value) * u32::from(metrics.height);
        Self {
            cells,
            pixels: PixelRect {
                x: horizontal(cells.x),
                y: vertical(cells.y),
                width: horizontal(cells.width),
                height: vertical(cells.height),
            },
            cell_width_px: metrics.width,
            cell_height_px: metrics.height,
            pixels_measured: metrics.measured,
        }
    }
}

/// Draw areas for the tab rendered in the current TUI frame.
pub struct TabGeometry<'a> {
    pub tab: &'a str,
    pub area: DrawArea,
    /// Pane viewports in the current layout, keyed by Pane ID.
    pub panes: Vec<(&'a str, DrawArea)>,
    pub tool_panes: Vec<ToolGeometry<'a>>,
}

impl TabGeometry<'_> {
    pub fn pane(&self, id: &str) -> Option<DrawArea> {
        self.panes
            .iter()
            .find_map(|&(pane, area)| (pane == id).then_some(area))
    }
}

pub struct ToolGeometry<'a> {
    pub pane: &'a str,
    pub source: &'a str,
    pub area: DrawArea,
}
