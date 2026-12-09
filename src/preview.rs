//! Preview (Ctrl+E): the body laid out as rendered Markdown, read-only and scrolling, in place of
//! the editor. pulldown-cmark decides the structure; everything visible is decided here: wrapping
//! (UAX #14, through `wrap_line`), hanging indents, table columns, code highlighting and styles.
//! Rendering lives in `view::preview`.
//!
//! The rows are laid out once on open and again when the width changes. The document cannot change
//! while the preview is open, so nothing else invalidates them.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

use crate::code::{self, CodeState, LangId};
use crate::config::Config;
use crate::help::{self, Outcome};
use crate::input::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crate::markdown::{Token, front_matter_lines};
use crate::text::grapheme::{grapheme_width, graphemes};
use crate::text::wrap::wrap_line;
use crate::view::theme;

/// One screen row of the preview.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub spans: Vec<Span<'static>>,
    /// The body line it came from; a blank row between blocks takes the line of the row above
    pub line: usize,
}

impl Row {
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    pub fn width(&self) -> u16 {
        width(&self.text())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Preview {
    pub rows: Vec<Row>,
    /// Index of the first visible row
    pub scroll: usize,
    /// The width the rows were laid out at
    pub width: u16,
}

impl Preview {
    /// Lays out `source` (the body) at `width` and starts at the first row from `top_line`, the
    /// editor's top line, so the page does not jump.
    pub fn open(source: &str, width: u16, config: &Config, top_line: usize) -> Self {
        let rows = layout(source, width, config);
        let scroll = first_row_at(&rows, top_line);
        Self {
            rows,
            scroll,
            width,
        }
    }

    /// Lays the rows out again at a new width, keeping the source line at the top.
    pub fn relayout(&mut self, source: &str, width: u16, config: &Config) {
        let line = self.rows.get(self.scroll).map_or(0, |r| r.line);
        self.rows = layout(source, width, config);
        self.scroll = first_row_at(&self.rows, line);
        self.width = width;
    }

    /// A key in a body area `visible` rows tall. `Ctrl+E` and `Esc` close; arrows, `j` / `k`,
    /// PgUp / PgDn and Home / End scroll as in the help panel.
    pub fn handle_key(&mut self, key: &KeyEvent, visible: usize) -> Outcome {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return Outcome::Ignored;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let total = self.rows.len();
        let delta = match key.code {
            KeyCode::Char('q' | 'Q') if ctrl => return Outcome::Quit,
            KeyCode::Char('e' | 'E') if ctrl => return Outcome::Close,
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Char('j') if !ctrl => Some(1),
            KeyCode::Char('k') if !ctrl => Some(-1),
            code => help::scroll_delta(code, self.scroll, total, visible),
        };
        match delta {
            Some(d) if self.scroll_by(d, visible) => Outcome::Scrolled,
            _ => Outcome::Ignored,
        }
    }

    /// Scrolls by `delta` rows within bounds; false when it didn't move.
    pub fn scroll_by(&mut self, delta: isize, visible: usize) -> bool {
        help::scroll_by(&mut self.scroll, delta, self.rows.len(), visible)
    }

    /// Keeps the last page full after the window grows.
    pub fn clamp(&mut self, visible: usize) -> usize {
        help::clamp(&mut self.scroll, self.rows.len(), visible)
    }

    /// How far down the last visible row is, in percent (100 when everything fits).
    pub fn percent(&self, visible: usize) -> usize {
        let total = self.rows.len();
        if total == 0 {
            return 100;
        }
        (self.scroll + visible).min(total) * 100 / total
    }
}

/// The first row from `line` on (the last row when the document ends before it).
fn first_row_at(rows: &[Row], line: usize) -> usize {
    rows.iter()
        .position(|r| r.line >= line)
        .unwrap_or(rows.len().saturating_sub(1))
}

/// Display width; the rows hold no tabs, so every grapheme's width is fixed.
fn width(s: &str) -> u16 {
    graphemes(s).fold(0, |col, (_, g)| col + grapheme_width(g, col, 1))
}

const BULLET: &str = "• ";
const QUOTE: &str = "│ ";

/// Lays out `source`, the document body (front matter included, title not), as rows no wider than
/// `width`.
pub fn layout(source: &str, width: u16, config: &Config) -> Vec<Row> {
    let mut line_starts = vec![0];
    line_starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
    let mut b = Builder {
        rows: Vec::new(),
        width: width.max(1),
        code_color: config.code_color.color(),
        link_color: config.link_color.map(|c| c.color()),
        highlight: config.code_highlight,
        tab: config.tab_width.max(1),
        containers: Vec::new(),
        lists: Vec::new(),
        inline: Inline::default(),
        styles: Vec::new(),
        blank: false,
        raw: None,
        table: None,
        line_starts,
    };

    // Front matter is shown as the editor shows it: the raw lines, dimmed, one per row
    let front = front_matter_lines(source.split('\n'));
    for (i, line) in source.split('\n').take(front).enumerate() {
        b.raw_line(line, i, &[], Style::from(Modifier::DIM));
    }
    b.blank = front > 0;
    let start = b.line_starts.get(front).copied().unwrap_or(source.len());

    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for (event, range) in Parser::new_ext(&source[start..], options).into_offset_iter() {
        let line = b.line_of(start + range.start);
        b.event(event, line);
    }
    b.flush();
    b.rows
}

/// A block the rows are nested in, outermost first.
enum Container {
    Quote,
    /// A list item: its marker until the first row is drawn, and the width text hangs at
    Item {
        marker: Option<String>,
        width: u16,
    },
}

/// Inline text waiting to be wrapped: one style and one source line per char. `\n` is a hard break.
#[derive(Default)]
struct Inline {
    text: String,
    styles: Vec<Style>,
    lines: Vec<usize>,
}

impl Inline {
    fn push(&mut self, text: &str, style: Style, line: usize) {
        for c in text.chars() {
            // Tabs in text count as one space; the rows never hold a tab, so widths don't depend on the column
            self.text.push(if c == '\t' { ' ' } else { c });
            self.styles.push(style);
            self.lines.push(line);
        }
    }

    fn width(&self) -> u16 {
        width(&self.text)
    }

    /// Wrapped at `width`: each row's spans (trailing spaces dropped) and the line it starts on.
    fn wrap(&self, width: u16) -> Vec<(Vec<Span<'static>>, usize)> {
        let chars: Vec<char> = self.text.chars().collect();
        let mut out = Vec::new();
        let mut from = 0;
        for segment in self.text.split('\n') {
            let len = segment.chars().count();
            for r in wrap_line(segment, width, 1) {
                let (start, mut end) = (from + r.start, from + r.end);
                while end > start && chars[end - 1].is_whitespace() {
                    end -= 1;
                }
                let spans = spans_of(&chars[start..end], &self.styles[start..end]);
                let line = self.lines.get(start).or(self.lines.last()).copied();
                out.push((fit(spans, width), line.unwrap_or(0)));
            }
            from += len + 1;
        }
        out
    }
}

/// Runs of equal style as spans.
fn spans_of(chars: &[char], styles: &[Style]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (&c, &style) in chars.iter().zip(styles) {
        match spans.last_mut() {
            Some(s) if s.style == style => s.content.to_mut().push(c),
            _ => spans.push(Span::styled(c.to_string(), style)),
        }
    }
    spans
}

/// Cut `spans` to at most `max` columns, never splitting a grapheme.
fn fit(spans: Vec<Span<'static>>, max: u16) -> Vec<Span<'static>> {
    let mut col = 0;
    let mut out = Vec::new();
    for span in spans {
        let mut kept = String::new();
        let mut full = false;
        for (_, g) in graphemes(&span.content) {
            let w = grapheme_width(g, col, 1);
            if col + w > max {
                full = true;
                break;
            }
            col += w;
            kept.push_str(g);
        }
        if !kept.is_empty() {
            out.push(Span::styled(kept, span.style));
        }
        if full {
            break;
        }
    }
    out
}

/// Drops trailing whitespace, so rows end where their text does.
fn trim_end(mut spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    while let Some(last) = spans.last_mut() {
        let trimmed = last.content.trim_end().len();
        if trimmed > 0 {
            last.content.to_mut().truncate(trimmed);
            break;
        }
        spans.pop();
    }
    spans
}

/// A table being collected: each row's source line and cells.
struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<(usize, Vec<Inline>)>,
    /// Rows in the header (0 or 1)
    head: usize,
}

/// A fenced or indented code block, or an HTML block, being collected.
struct Raw {
    lang: Option<LangId>,
    /// Source line of its first content line
    line: usize,
    text: String,
    style: Style,
}

struct Builder {
    rows: Vec<Row>,
    width: u16,
    code_color: Color,
    link_color: Option<Color>,
    highlight: bool,
    tab: u16,
    containers: Vec<Container>,
    /// The next number of each open list; `None` for a bullet list
    lists: Vec<Option<u64>>,
    inline: Inline,
    /// Inline styles in effect (emphasis, links…), patched in order
    styles: Vec<Style>,
    /// A blank row is owed before the next block
    blank: bool,
    raw: Option<Raw>,
    table: Option<Table>,
    line_starts: Vec<usize>,
}

impl Builder {
    fn line_of(&self, byte: usize) -> usize {
        self.line_starts.partition_point(|&s| s <= byte) - 1
    }

    fn style(&self) -> Style {
        self.styles
            .iter()
            .fold(Style::default(), |acc, &s| acc.patch(s))
    }

    fn text(&mut self, text: &str, line: usize) {
        let style = self.style();
        self.text_styled(text, style, line);
    }

    fn text_styled(&mut self, text: &str, style: Style, line: usize) {
        match &mut self.raw {
            Some(raw) => raw.text.push_str(text),
            // Text never holds a line break outside code; `\n` marks a hard break
            None => self.inline.push(&text.replace('\n', " "), style, line),
        }
    }

    fn event(&mut self, event: Event, line: usize) {
        match event {
            Event::Start(tag) => self.start(tag, line),
            Event::End(tag) => self.end(tag, line),
            Event::Text(t) => self.text(&t, line),
            Event::Code(t) => {
                let style = self.style().patch(self.token(Token::Code));
                self.text_styled(&t, style, line);
            }
            // HTML is not rendered: it shows as written, dimmed
            Event::Html(t) | Event::InlineHtml(t) => {
                let style = self.style().add_modifier(Modifier::DIM);
                self.text_styled(&t, style, line);
            }
            Event::SoftBreak => self.text(" ", line),
            Event::HardBreak => self.inline.push("\n", Style::default(), line),
            Event::Rule => {
                self.begin_block(false);
                let rule = "─".repeat(self.avail() as usize);
                let style = self.token(Token::Rule);
                self.push_row(vec![Span::styled(rule, style)], line);
                self.blank = true;
            }
            // A task box takes the bullet's place, and the text hangs under the box's text
            Event::TaskListMarker(done) => {
                let mark = if done { "[x] " } else { "[ ] " };
                match self.containers.last_mut() {
                    Some(Container::Item { marker, width })
                        if marker.as_deref() == Some(BULLET) =>
                    {
                        *marker = Some(mark.to_owned());
                        *width = self::width(mark);
                    }
                    _ => self.text(mark, line),
                }
            }
            // Footnotes and math are off, so these never come
            Event::FootnoteReference(_) | Event::InlineMath(_) | Event::DisplayMath(_) => {}
        }
    }

    fn start(&mut self, tag: Tag, line: usize) {
        match tag {
            Tag::Paragraph => self.begin_block(false),
            Tag::Heading { level, .. } => {
                self.begin_block(level <= HeadingLevel::H2);
                self.styles.push(Style::from(Modifier::BOLD));
            }
            Tag::BlockQuote(_) => {
                self.begin_block(false);
                self.containers.push(Container::Quote);
                self.styles.push(self.token(Token::Quote));
            }
            Tag::CodeBlock(kind) => {
                self.begin_block(false);
                let (lang, line) = match kind {
                    CodeBlockKind::Fenced(info) => (code::aliases::from_info(&info), line + 1),
                    CodeBlockKind::Indented => (None, line),
                };
                let style = self.token(Token::FencedCode);
                self.raw = Some(Raw {
                    lang,
                    line,
                    text: String::new(),
                    style,
                });
            }
            Tag::HtmlBlock => {
                self.begin_block(false);
                self.raw = Some(Raw {
                    lang: None,
                    line,
                    text: String::new(),
                    style: Style::from(Modifier::DIM),
                });
            }
            Tag::List(first) => {
                self.begin_block(false);
                self.lists.push(first);
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ => BULLET.to_owned(),
                };
                let width = width(&marker);
                self.containers.push(Container::Item {
                    marker: Some(marker),
                    width,
                });
            }
            Tag::Table(aligns) => {
                self.begin_block(false);
                self.table = Some(Table {
                    aligns,
                    rows: Vec::new(),
                    head: 0,
                });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.rows.push((line, Vec::new()));
                    t.head += usize::from(matches!(tag, Tag::TableHead));
                }
            }
            Tag::TableCell => self.inline = Inline::default(),
            Tag::Emphasis => self.styles.push(self.token(Token::Emph)),
            Tag::Strong => self.styles.push(self.token(Token::Strong)),
            Tag::Strikethrough => self.styles.push(Modifier::CROSSED_OUT.into()),
            Tag::Link { .. } => self.styles.push(theme::link(self.link_color)),
            // Images can't be shown in a cell grid: their alt text stands in
            Tag::Image { .. } => {
                self.styles.push(Modifier::DIM.into());
                self.text("[image: ", line);
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd, line: usize) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                self.blank = true;
            }
            TagEnd::Heading(_) => {
                self.flush();
                self.styles.pop();
                self.blank = true;
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.containers.pop();
                self.styles.pop();
                self.blank = true;
            }
            TagEnd::CodeBlock | TagEnd::HtmlBlock => {
                if let Some(raw) = self.raw.take() {
                    // Each line starts in the state the last one left
                    let mut state = CodeState::Normal;
                    for (i, l) in raw.text.lines().enumerate() {
                        let ranges = match raw.lang {
                            Some(lang) if self.highlight => {
                                let (ranges, next) = code::scan(lang, l, state);
                                state = next;
                                ranges
                            }
                            _ => Vec::new(),
                        };
                        self.raw_line(l, raw.line + i, &ranges, raw.style);
                    }
                }
                self.blank = true;
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                // A list nested in an item runs on with the item's text
                self.blank = !self
                    .containers
                    .iter()
                    .any(|c| matches!(c, Container::Item { .. }));
            }
            TagEnd::Item => {
                self.flush();
                // An empty item still shows its marker
                if let Some(Container::Item {
                    marker: Some(_), ..
                }) = self.containers.last()
                {
                    self.push_row(Vec::new(), line);
                }
                self.containers.pop();
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.inline);
                if let Some((_, cells)) = self.table.as_mut().and_then(|t| t.rows.last_mut()) {
                    cells.push(cell);
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.table_rows(t);
                }
                self.blank = true;
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link => {
                self.styles.pop();
            }
            TagEnd::Image => {
                self.text("]", line);
                self.styles.pop();
            }
            _ => {}
        }
    }

    fn token(&self, token: Token) -> Style {
        theme::style(token, self.code_color, self.link_color)
    }

    /// Columns the container prefixes take.
    fn indent(&self) -> u16 {
        self.containers
            .iter()
            .map(|c| match c {
                Container::Quote => width(QUOTE),
                Container::Item { width, .. } => *width,
            })
            .sum()
    }

    /// Columns left for text inside the containers (at least 1: deep nesting is cut, not wrapped
    /// to nothing).
    fn avail(&self) -> u16 {
        self.width.saturating_sub(self.indent()).max(1)
    }

    /// Container prefixes: quote bars and list indents. With `take`, an item's marker is drawn
    /// (once, on its first row); otherwise items are blank, so text hangs under the first row's.
    fn prefix(&mut self, take: bool) -> Vec<Span<'static>> {
        let dim = Style::from(Modifier::DIM);
        self.containers
            .iter_mut()
            .map(|c| match c {
                Container::Quote => Span::styled(QUOTE, dim),
                Container::Item { marker, width } => match marker.take_if(|_| take) {
                    Some(m) => Span::raw(m),
                    None => Span::raw(" ".repeat(*width as usize)),
                },
            })
            .collect()
    }

    fn push_row(&mut self, content: Vec<Span<'static>>, line: usize) {
        let mut spans = self.prefix(true);
        spans.extend(content);
        let spans = trim_end(fit(spans, self.width));
        self.rows.push(Row { spans, line });
    }

    /// Starts a block: wraps up the text before it and draws the blank row owed, plus one more
    /// before H1 and H2.
    fn begin_block(&mut self, section: bool) {
        self.flush();
        if !self.rows.is_empty() {
            for _ in 0..u8::from(self.blank) + u8::from(section) {
                let spans = trim_end(fit(self.prefix(false), self.width));
                let line = self.rows.last().map_or(0, |r| r.line);
                self.rows.push(Row { spans, line });
            }
        }
        self.blank = false;
    }

    /// Wraps the pending text into rows.
    fn flush(&mut self) {
        if self.inline.text.is_empty() {
            return;
        }
        let inline = std::mem::take(&mut self.inline);
        for (spans, line) in inline.wrap(self.avail()) {
            self.push_row(spans, line);
        }
    }

    /// One line of code, HTML or front matter: never wrapped, cut at the measure. `ranges` are the
    /// code scanner's, laid over `base`.
    fn raw_line(&mut self, text: &str, line: usize, ranges: &[code::StyledRange], base: Style) {
        let mut chars = Vec::new();
        let mut styles = Vec::new();
        let mut col = 0;
        for (c, g) in graphemes(text) {
            let style = ranges
                .iter()
                .find(|r| (r.start..r.end).contains(&c))
                .map_or(base, |r| {
                    base.patch(theme::style(
                        Token::Syntax(r.token),
                        self.code_color,
                        self.link_color,
                    ))
                });
            let w = grapheme_width(g, col, self.tab);
            col += w;
            // Tabs become spaces up to the next tab stop
            let g = if g == "\t" { " " } else { g };
            for _ in 0..if g == " " { w } else { 1 } {
                for ch in g.chars() {
                    chars.push(ch);
                    styles.push(style);
                }
            }
        }
        let avail = self.avail();
        self.push_row(fit(spans_of(&chars, &styles), avail), line);
    }

    /// A framed table: a box around it, bars between columns, a rule between rows, one space of
    /// padding inside each cell and a bold header. When the table is wider than the measure, the
    /// widest columns give way and their cells wrap. Box-drawing characters are ambiguous width,
    /// as the `─` of a thematic break already is; they are laid out one column wide.
    fn table_rows(&mut self, t: Table) {
        let columns = t
            .rows
            .iter()
            .map(|(_, cells)| cells.len())
            .max()
            .unwrap_or(0)
            .max(t.aligns.len());
        if columns == 0 {
            return;
        }
        let mut natural = vec![0u16; columns];
        for (_, cells) in &t.rows {
            for (c, cell) in cells.iter().enumerate() {
                natural[c] = natural[c].max(cell.width());
            }
        }
        let frame = 3 * columns as u16 + 1;
        let widths = fit_columns(&natural, self.avail().saturating_sub(frame));
        let border = self.token(Token::Rule);
        let rule = |[left, mid, right]: [&str; 3]| {
            let segments: Vec<String> =
                widths.iter().map(|&w| "─".repeat(w as usize + 2)).collect();
            vec![Span::styled(
                format!("{left}{}{right}", segments.join(mid)),
                border,
            )]
        };
        let first = t.rows.first().map_or(0, |(line, _)| *line);
        let last = t.rows.last().map_or(0, |(line, _)| *line);
        self.push_row(rule(["┌", "┬", "┐"]), first);
        let empty = Inline::default();
        for (r, (line, cells)) in t.rows.iter().enumerate() {
            let head = r < t.head;
            let wrapped: Vec<Vec<Vec<Span<'static>>>> = (0..columns)
                .map(|c| {
                    let cell = cells.get(c).unwrap_or(&empty);
                    if cell.text.is_empty() {
                        return Vec::new();
                    }
                    cell.wrap(widths[c].max(1))
                        .into_iter()
                        .map(|(spans, _)| fit(spans, widths[c]))
                        .collect()
                })
                .collect();
            let height = wrapped.iter().map(Vec::len).max().unwrap_or(0).max(1);
            for k in 0..height {
                let mut spans = vec![Span::styled("│", border)];
                for c in 0..columns {
                    let mut cell = wrapped[c].get(k).cloned().unwrap_or_default();
                    if head {
                        for s in &mut cell {
                            s.style = s.style.add_modifier(Modifier::BOLD);
                        }
                    }
                    let room =
                        widths[c].saturating_sub(cell.iter().map(|s| width(&s.content)).sum());
                    let left = match t.aligns.get(c) {
                        Some(Alignment::Right) => room,
                        Some(Alignment::Center) => room / 2,
                        _ => 0,
                    };
                    spans.push(Span::raw(" ".repeat(left as usize + 1)));
                    spans.extend(cell);
                    spans.push(Span::raw(" ".repeat((room - left) as usize + 1)));
                    spans.push(Span::styled("│", border));
                }
                self.push_row(spans, *line);
            }
            if r + 1 < t.rows.len() {
                self.push_row(rule(["├", "┼", "┤"]), line + 1);
            }
        }
        self.push_row(rule(["└", "┴", "┘"]), last);
    }
}

/// Column widths within `room`: columns that fit their fair share keep their natural width, and
/// what is left is split evenly among the rest (narrowest first, so leftovers go to wider ones).
fn fit_columns(natural: &[u16], room: u16) -> Vec<u16> {
    let mut order: Vec<usize> = (0..natural.len()).collect();
    order.sort_by_key(|&c| natural[c]);
    let mut widths = vec![0; natural.len()];
    let mut room = room;
    for (k, &c) in order.iter().enumerate() {
        let share = room / (natural.len() - k) as u16;
        widths[c] = natural[c].min(share.max(1));
        room = room.saturating_sub(widths[c]);
    }
    widths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::KeyEvent;
    use proptest::prelude::*;

    /// Rows as text, styled spans marked `⟨B:…⟩` (Bold, Italic, Underlined, Dim, X crossed out,
    /// a colour by name), each row prefixed with its source line.
    fn show(rows: &[Row]) -> String {
        let mut out = String::new();
        for row in rows {
            out.push_str(&format!("{:>3}│", row.line));
            for s in &row.spans {
                let st = s.style;
                let mut tag = String::new();
                for (m, c) in [
                    (Modifier::BOLD, 'B'),
                    (Modifier::ITALIC, 'I'),
                    (Modifier::UNDERLINED, 'U'),
                    (Modifier::DIM, 'D'),
                    (Modifier::CROSSED_OUT, 'X'),
                ] {
                    if st.add_modifier.contains(m) {
                        tag.push(c);
                    }
                }
                if let Some(fg) = st.fg {
                    tag.push_str(&format!("{fg}"));
                }
                if tag.is_empty() {
                    out.push_str(&s.content);
                } else {
                    out.push_str(&format!("⟨{tag}:{}⟩", s.content));
                }
            }
            out.push('\n');
        }
        out
    }

    const FIXTURE: &str = include_str!("../tests/fixtures/preview.md");

    #[test]
    fn every_construct_snapshot() {
        let rows = layout(FIXTURE, 48, &Config::default());
        insta::assert_snapshot!(show(&rows));
    }

    #[test]
    fn wide_tables_wrap_their_cells() {
        let src = "| a | long column |\n|---|---|\n| x | 一二三四五六七八九十 |\n";
        let rows = layout(src, 14, &Config::default());
        let text: Vec<String> = rows.iter().map(Row::text).collect();
        assert_eq!(
            text,
            [
                "┌───┬────────┐",
                "│ a │ long   │",
                "│   │ column │",
                "├───┼────────┤",
                "│ x │ 一二三 │",
                "│   │ 四五六 │",
                "│   │ 七八九 │",
                "│   │ 十     │",
                "└───┴────────┘",
            ]
        );
    }

    #[test]
    fn a_frame_boxes_the_table() {
        let src = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        let rows = layout(src, 12, &Config::default());
        let text: Vec<String> = rows.iter().map(Row::text).collect();
        assert_eq!(
            text,
            [
                "┌───┬───┐",
                "│ a │ b │",
                "├───┼───┤",
                "│ 1 │ 2 │",
                "├───┼───┤",
                "│ 3 │ 4 │",
                "└───┴───┘",
            ]
        );
        let lines: Vec<usize> = rows.iter().map(|r| r.line).collect();
        assert_eq!(lines, [0, 0, 1, 2, 3, 3, 3]);
        let head_only = layout("| a | b |\n|---|---|\n", 12, &Config::default());
        assert_eq!(
            head_only.iter().map(Row::text).collect::<Vec<_>>(),
            ["┌───┬───┐", "│ a │ b │", "└───┴───┘"]
        );
    }

    #[test]
    fn columns_share_the_room() {
        assert_eq!(fit_columns(&[3, 10], 20), [3, 10]);
        assert_eq!(fit_columns(&[3, 30, 30], 20), [3, 8, 9]);
        assert_eq!(fit_columns(&[5, 5], 4), [2, 2]);
        assert_eq!(fit_columns(&[5, 5], 0), [1, 1]);
    }

    #[test]
    fn nested_lists_and_quotes_hang() {
        let src = "- one two three four\n  - five six seven\n> quoted text that wraps\n";
        let rows = layout(src, 12, &Config::default());
        let text: Vec<String> = rows.iter().map(Row::text).collect();
        assert_eq!(
            text,
            [
                "• one two",
                "  three four",
                "  • five six",
                "    seven",
                "",
                "│ quoted",
                "│ text that",
                "│ wraps",
            ]
        );
    }

    #[test]
    fn opens_at_the_editor_top_line() {
        let src = "para one\n\npara two\n\n# Head\n\nlast\n";
        let p = Preview::open(src, 40, &Config::default(), 2);
        assert_eq!(p.rows[p.scroll].text(), "para two");
        let p = Preview::open(src, 40, &Config::default(), 3);
        assert_eq!(
            p.rows[p.scroll].text(),
            "Head",
            "a blank line goes to the next block"
        );
        let p = Preview::open(src, 40, &Config::default(), 99);
        assert_eq!(p.scroll, p.rows.len() - 1);
    }

    #[test]
    fn relayout_keeps_the_top_line() {
        let src: String = (0..30)
            .map(|i| format!("paragraph {i} with some words\n\n"))
            .collect();
        let mut p = Preview::open(&src, 40, &Config::default(), 20);
        assert_eq!(p.rows[p.scroll].line, 20);
        p.relayout(&src, 10, &Config::default());
        assert_eq!((p.width, p.rows[p.scroll].line), (10, 20));
    }

    #[test]
    fn keys_scroll_and_close() {
        let src: String = (0..30).map(|i| format!("p{i}\n\n")).collect();
        let mut p = Preview::open(&src, 40, &Config::default(), 0);
        let key = |c| KeyEvent::from(c);
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        assert_eq!(p.handle_key(&key(KeyCode::Char('k')), 10), Outcome::Ignored);
        assert_eq!(
            p.handle_key(&key(KeyCode::Char('j')), 10),
            Outcome::Scrolled
        );
        assert_eq!(p.handle_key(&key(KeyCode::Down), 10), Outcome::Scrolled);
        assert_eq!(p.scroll, 2);
        assert_eq!(p.handle_key(&key(KeyCode::End), 10), Outcome::Scrolled);
        assert_eq!(p.scroll, p.rows.len() - 10);
        assert_eq!(p.percent(10), 100);
        assert_eq!(p.handle_key(&key(KeyCode::Home), 10), Outcome::Scrolled);
        assert_eq!(p.percent(10), 10 * 100 / p.rows.len());
        assert_eq!(p.handle_key(&ctrl('e'), 10), Outcome::Close);
        assert_eq!(p.handle_key(&key(KeyCode::Esc), 10), Outcome::Close);
        assert_eq!(p.handle_key(&ctrl('q'), 10), Outcome::Quit);
        assert_eq!(p.handle_key(&key(KeyCode::Char('x')), 10), Outcome::Ignored);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// Any text at any width: no panic, no row wider than the measure and no tab in it, and
        /// scrolling stays within bounds.
        #[test]
        fn rows_fit_the_measure(
            parts in prop::collection::vec(
                prop::sample::select(vec![
                    "# ", "## ", "> ", "- ", "1. ", "  ", "\t", "```rust\n", "```\n", "---\n",
                    "| a | b |\n", "|---|:-:|\n", "*", "**", "~~", "`", "[x](y)", "![i](j)",
                    "<b>", "\\\n", "\n", "\n\n", "word ", "中文字符", "ｗｉｄｅ", "a\u{301}",
                    "- [ ] ", "+++\n", "👨\u{200d}👩\u{200d}👧", "very-long-unbreakable-word",
                ]),
                0..40,
            ),
            width in 1u16..80,
            visible in 1usize..30,
            scrolls in prop::collection::vec(-40isize..40, 0..6),
        ) {
            let src = parts.concat();
            let mut p = Preview::open(&src, width, &Config::default(), 0);
            for row in &p.rows {
                prop_assert!(row.width() <= width, "{:?} wider than {width}", row.text());
                prop_assert!(!row.text().contains('\t'));
            }
            for d in scrolls {
                p.scroll_by(d, visible);
                prop_assert!(p.scroll <= p.rows.len().saturating_sub(visible));
            }
            prop_assert!(p.percent(visible) <= 100);
        }
    }
}
