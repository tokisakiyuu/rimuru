use ratatui::{
    layout::Rect,
    style::{Color, Style},
    widgets::{Block, Borders},
};

#[derive(Clone, Copy)]
pub struct HelpStyle {
    pub text: Color,
    pub background: Color,
    pub border: Color,
    pub accent: Color,
}

impl HelpStyle {
    pub fn block(self) -> Block<'static> {
        Block::default()
            .title(" Keyboard shortcuts ")
            .borders(Borders::ALL)
            .style(Style::new().fg(self.text).bg(self.background))
            .border_style(Style::new().fg(self.border))
    }
}

pub fn area(bounds: Rect, height: u16) -> Rect {
    let width = bounds.width.saturating_sub(2).min(58);
    let available = bounds.height.saturating_sub(1);
    let height = height.min(available);
    Rect::new(
        bounds.x + (bounds.width - width) / 2,
        bounds.y + (available - height) / 2,
        width,
        height,
    )
}
