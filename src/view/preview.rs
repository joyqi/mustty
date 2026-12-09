//! Preview rendering: the laid-out rows in the body area, drawn through `draw_styled` so wide and
//! ambiguous characters take the same cells as in the editor.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::Widget;

use crate::preview::Row;
use crate::view::widgets::draw_styled;

pub struct PreviewWidget<'a> {
    pub rows: &'a [Row],
    /// Index of the first visible row
    pub scroll: usize,
    pub tab_width: u16,
}

impl Widget for PreviewWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let rows = self
            .rows
            .iter()
            .skip(self.scroll)
            .take(area.height as usize);
        for (dy, row) in rows.enumerate() {
            let text = row.text();
            let styles: Vec<Style> = row
                .spans
                .iter()
                .flat_map(|s| std::iter::repeat_n(s.style, s.content.chars().count()))
                .collect();
            let y = area.y + dy as u16;
            draw_styled(buf, area.x, y, area.width, &text, 0, self.tab_width, |c| {
                styles[c]
            });
        }
    }
}
