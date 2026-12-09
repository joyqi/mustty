pub mod help;
pub mod layout;
pub mod mouse;
pub mod preview;
pub mod screen;
pub mod settings;
pub mod theme;
pub mod viewport;
pub mod widgets;

use ratatui::Frame;
use ratatui::layout::Position;
use ratatui::style::{Modifier, Style};

use crate::app::App;
use crate::editor::Focus;
use crate::i18n::t;
use crate::io::file::IoError;
use crate::status::{SaveMark, StatusModel};
use crate::text::wrap::line_text;
use crate::view::layout::Layout;
use layout::compute_layout;
use screen::{ScreenMap, TitleMap};
use widgets::{BodyWidget, PromptWidget, StatusWidget, TitleWidget, text_width, title_placement};

pub fn render(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let layout = compute_layout(area, app.measure());
    if layout.too_small {
        app.screen = None;
        // No cursor position set → ratatui hides the hardware cursor
        frame.buffer_mut().set_stringn(
            area.x,
            area.y,
            t("status-window-too-small"),
            area.width as usize,
            Style::default(),
        );
        return;
    }
    let body = layout.body;
    app.sync_body(body);
    if app.settings.is_some() {
        render_settings(frame, app, &layout);
        return;
    }
    if app.help.is_some() {
        render_help(frame, app, &layout);
        return;
    }
    if app.preview.is_some() {
        render_preview(frame, app, &layout);
        return;
    }
    let placeholder = app.placeholder();
    let tab = app.config.tab_width;
    let ed = &app.editor;
    let mut cursor = None;

    // Title: centered when it fits, otherwise scrolled horizontally around the cursor. The placement goes into the ScreenMap
    let focused = ed.focus == Focus::Title;
    let text = ed.doc().title_text();
    let (title_text, title_style, title_col) = if text.is_empty() && !focused {
        (placeholder.as_str(), Style::from(Modifier::DIM), None)
    } else {
        let before: String = text.chars().take(ed.title_cursor).collect();
        let col = focused.then(|| text_width(&before, tab));
        (text, Style::from(Modifier::BOLD), col)
    };
    let title_map = layout.title.map(|rect| {
        let (pad, scroll) = title_placement(title_text, title_col, rect.width, tab);
        TitleMap { rect, pad, scroll }
    });
    let map = ScreenMap::new(body, &app.viewport, title_map);
    if let Some(t) = map.title {
        let widget = TitleWidget {
            text: title_text,
            style: title_style,
            pad: t.pad,
            scroll: t.scroll,
            tab_width: tab,
        };
        frame.render_widget(widget, t.rect);
        cursor = title_col.and_then(|col| map.title_screen(col));
    }

    let top = map.top;
    let focus = ed.focus;
    let caret = ed.cursor;
    let selection = app.visible_selection();
    let paragraph = (app.config.focus_mode && focus == Focus::Body).then(|| {
        let rope = ed.doc().body();
        let visible_end = (top.line + body.height as usize + 1).min(rope.len_lines());
        current_paragraph(rope, rope.char_to_line(caret.head), top.line, visible_end)
    });
    let code_color = app.config.code_color.color();
    let marks = app.find.marks((focus == Focus::Body).then_some(caret.head));
    let (doc, wrap, highlight) = app.editor.view();
    frame.render_widget(
        BodyWidget {
            rope: doc.body(),
            wrap,
            highlight,
            top,
            top_padding: map.top_padding,
            selection,
            focus: paragraph,
            code_color,
            code_highlight: app.config.code_highlight,
            link_color: app.config.link_color.map(|c| c.color()),
            rule_lines: app.config.rule_lines,
            cursor_line: (focus == Focus::Body).then(|| doc.body().char_to_line(caret.head)),
            find: marks,
        },
        body,
    );
    if focus == Focus::Body {
        let (doc, wrap, _) = app.editor.view();
        let pos = caret.visual(doc.body(), wrap);
        cursor = map.body_screen(pos, wrap, doc.body(), area.right());
    }
    app.screen = Some(map);

    let ed = &app.editor;
    if let Some(r) = layout.status {
        if let Some(p) = &app.status.prompt {
            let prompt = PromptWidget {
                label: p.label(),
                input: &p.line.text,
                cursor_col: text_width(p.line.before_cursor(), tab),
                right: None,
                selection: p.line.selection().map(|r| {
                    text_width(p.line.prefix(r.start), tab)..text_width(p.line.prefix(r.end), tab)
                }),
                tab_width: tab,
            };
            cursor = Some(Position::new(r.x + prompt.cursor_x(r.width), r.y));
            frame.render_widget(prompt, r);
        } else if let Some(bar) = &app.find.bar {
            // The match count, right-aligned: `3/12` (dim), "No matches", or nothing for an
            // empty query
            let count;
            let right = if bar.line.text.is_empty() {
                None
            } else if app.find.is_empty() {
                Some((t("find-no-match"), Style::default()))
            } else {
                let total = app.find.len();
                count = match app.current_match() {
                    Some(n) => format!("{n}/{total}"),
                    None => total.to_string(),
                };
                Some((count.as_str(), Style::from(Modifier::DIM)))
            };
            let prompt = PromptWidget {
                label: t("find-label"),
                input: &bar.line.text,
                cursor_col: text_width(bar.line.before_cursor(), tab),
                right,
                selection: None,
                tab_width: tab,
            };
            cursor = Some(Position::new(r.x + prompt.cursor_x(r.width), r.y));
            frame.render_widget(prompt, r);
        } else {
            let status = &app.status;
            // A message or the external-modification notice replaces the left segment (mark included); otherwise it shows the file name and save-state mark
            let (left, left_style, mark) = match &status.message {
                Some(m) => (m.text.clone(), Style::default(), None),
                None if status.externally_modified => (
                    IoError::ExternallyModified.to_string(),
                    Style::default(),
                    None,
                ),
                None => {
                    let name = StatusModel::file_name(ed.doc().meta.path.as_deref());
                    let mark = SaveMark::of(ed.is_dirty(), ed.doc().meta.stamp.is_some());
                    (name, Modifier::DIM.into(), mark)
                }
            };
            let position = match ed.focus {
                Focus::Title => t("status-title").to_owned(),
                Focus::Body => StatusModel::position(ed.doc().body(), ed.cursor.head),
            };
            frame.render_widget(
                StatusWidget {
                    mode: app.mode_indicator(),
                    left: &left,
                    left_style,
                    mark: mark.map(|m| (m.symbol(), m.style())),
                    words: &status.words_label(),
                    position: &position,
                    hint: status.hint_until.map(|_| t("status-hint")),
                    tab_width: tab,
                },
                r,
            );
        }
    }

    if let Some(p) = cursor {
        frame.set_cursor_position(p);
    }
}

/// Chrome shared by the panels: the title row shows the panel name (the document title in the
/// preview) and the status bar shows the key hint, with error messages taking precedence over the
/// hint. Panels don't hit-test the mouse. The cursor is shown only in the settings panel (on the
/// help line, to preview the cursor shape).
fn render_panel_chrome(
    frame: &mut Frame,
    app: &mut App,
    layout: &Layout,
    (title, title_style): (&str, Style),
    hint: &str,
) {
    app.screen = None;
    let tab = app.config.tab_width;
    if let Some(rect) = layout.title {
        let (pad, scroll) = title_placement(title, None, rect.width, tab);
        let widget = TitleWidget {
            text: title,
            style: title_style,
            pad,
            scroll,
            tab_width: tab,
        };
        frame.render_widget(widget, rect);
    }
    if let Some(r) = layout.status {
        // Error messages, such as a failed write-back, take precedence over the key hint
        let (text, style) = match &app.status.message {
            Some(m) => (m.text.as_str(), Style::default()),
            None => (hint, Style::from(Modifier::DIM)),
        };
        frame
            .buffer_mut()
            .set_stringn(r.x, r.y, text, r.width as usize, style);
    }
}

/// Settings panel: the body area is replaced by the settings list.
fn render_settings(frame: &mut Frame, app: &mut App, layout: &Layout) {
    let title = (t("settings-title"), Style::from(Modifier::BOLD));
    render_panel_chrome(frame, app, layout, title, t("settings-hint"));
    let (rows, _) = settings::list_rows(layout.body.height);
    let Some(panel) = app.settings.as_mut() else {
        return;
    };
    let scroll = panel.follow(rows);
    let selected = panel.selected;
    let widget = settings::SettingsWidget {
        config: &app.config,
        selected,
        scroll,
    };
    frame.render_widget(widget, layout.body);
    // The hardware cursor sits at a fixed column on the help line (not on the reversed selected row), so changing cursor / cursor_blink shows the new shape immediately
    if let Some(p) = settings::cursor_position(layout.body) {
        frame.set_cursor_position(p);
    }
}

/// Help panel: the body area is replaced by the key table, scrolled by `Help::scroll` when it overflows.
fn render_help(frame: &mut Frame, app: &mut App, layout: &Layout) {
    let title = (t("help-title"), Style::from(Modifier::BOLD));
    render_panel_chrome(frame, app, layout, title, t("help-hint"));
    let lines = app.help_lines();
    let Some(panel) = app.help.as_mut() else {
        return;
    };
    let scroll = panel.clamp(lines.len(), layout.body.height as usize);
    frame.render_widget(
        help::HelpWidget {
            lines: &lines,
            scroll,
        },
        layout.body,
    );
}

/// Preview: the body area shows the rendered rows; the title row keeps the document title, and the
/// status bar the key hint with the position as a percentage on the right. Rows are laid out again
/// when the body width changes.
fn render_preview(frame: &mut Frame, app: &mut App, layout: &Layout) {
    let placeholder = app.placeholder();
    let text = app.editor.doc().title_text().to_owned();
    let title = if text.is_empty() {
        (placeholder.as_str(), Style::from(Modifier::DIM))
    } else {
        (text.as_str(), Style::from(Modifier::BOLD))
    };
    render_panel_chrome(frame, app, layout, title, t("preview-hint"));
    let body = layout.body;
    let visible = body.height as usize;
    let tab = app.config.tab_width;
    let Some(preview) = app.preview.as_mut() else {
        return;
    };
    if preview.width != body.width {
        let source = app.editor.doc().body().to_string();
        preview.relayout(&source, body.width, &app.config);
    }
    let scroll = preview.clamp(visible);
    frame.render_widget(
        preview::PreviewWidget {
            rows: &preview.rows,
            scroll,
            tab_width: tab,
        },
        body,
    );
    // The position, right-aligned after the hint when both fit; a message hides it, as it does the hint
    if let Some(r) = layout.status
        && app.status.message.is_none()
    {
        let percent = format!("{}%", preview.percent(visible));
        let w = text_width(&percent, tab);
        if text_width(t("preview-hint"), tab) + 1 + w <= r.width {
            let style = Style::from(Modifier::DIM);
            frame
                .buffer_mut()
                .set_stringn(r.right() - w, r.y, &percent, w as usize, style);
        }
    }
}

/// Logical line range of the cursor's paragraph (adjacent non-blank lines), searched only within `[lo, hi)` since nothing outside the visible range matters.
fn current_paragraph(
    rope: &ropey::Rope,
    line: usize,
    lo: usize,
    hi: usize,
) -> std::ops::Range<usize> {
    let blank = |l: usize| line_text(rope, l).trim().is_empty();
    if blank(line) {
        return line..line + 1;
    }
    let mut start = line;
    while start > lo && !blank(start - 1) {
        start -= 1;
    }
    let mut end = line + 1;
    while end < hi && !blank(end) {
        end += 1;
    }
    start..end
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use ratatui::Terminal;
    use ratatui::backend::{Backend, TestBackend};
    use ratatui::layout::{Position, Size};

    use super::render;
    use crate::app::App;
    use crate::config::Config;
    use crate::editor::cursor::Affinity;
    use crate::editor::document::{Document, lf_meta};
    use crate::input::{Event, KeyCode, KeyEvent, KeyModifiers};
    use crate::view::layout::compute_layout;

    /// Renders `app` and returns the hardware cursor.
    fn frame(app: &mut App, w: u16, h: u16) -> Position {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| render(f, app)).unwrap();
        terminal.backend_mut().get_cursor_position().unwrap()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        /// rule_lines only changes what a rule row draws: with it on or off, every char maps to
        /// the same visual position, every body cell maps back to the same char, and the
        /// hardware cursor lands in the same cell, after any run of moves and selections.
        #[test]
        fn rule_lines_leaves_the_mapping_alone(
            lines in prop::collection::vec(
                prop::sample::select(vec![
                    "---", "* * *", "___", "- - - - - - - - - - - - - - - - - - - - - -",
                    "text", "一段中文", "", "a b c d e f g h i j k l m n o p q r s t",
                ]),
                1..12,
            ),
            w in 24u16..70,
            keys in prop::collection::vec(0usize..6, 1..12),
        ) {
            crate::i18n::init_for_test("en");
            let h = 16;
            let text = format!("title\n{}", lines.join("\n"));
            let app = |rule_lines| {
                let config = Config { rule_lines, ..Config::default() };
                let doc = Document::parse(&text, lf_meta(Some("n.md")));
                App::with_config(doc, Size::new(w, h), &config)
            };
            let (mut off, mut on) = (app(false), app(true));
            let body = compute_layout(ratatui::layout::Rect::new(0, 0, w, h), off.config.width).body;
            for k in keys {
                let ev = match k {
                    0 => KeyEvent::from(KeyCode::Down),
                    1 => KeyEvent::from(KeyCode::Up),
                    2 => KeyEvent::from(KeyCode::Right),
                    3 => KeyEvent::from(KeyCode::End),
                    4 => KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
                    _ => KeyEvent::from(KeyCode::PageDown),
                };
                off.handle(Event::Key(ev));
                on.handle(Event::Key(ev));
                prop_assert_eq!(frame(&mut off, w, h), frame(&mut on, w, h));
                let (a, b) = (off.screen.unwrap(), on.screen.unwrap());
                let (doc_a, wrap_a, _) = off.editor.view();
                let (doc_b, wrap_b, _) = on.editor.view();
                let (ra, rb) = (doc_a.body().clone(), doc_b.body().clone());
                for idx in 0..=ra.len_chars() {
                    for aff in [Affinity::Upstream, Affinity::Downstream] {
                        let (pa, pb) = (wrap_a.char_to_visual(&ra, idx, aff), wrap_b.char_to_visual(&rb, idx, aff));
                        prop_assert_eq!(pa, pb);
                        prop_assert_eq!(wrap_a.visual_to_char(&ra, pa), wrap_b.visual_to_char(&rb, pb));
                    }
                }
                for y in body.top()..body.bottom() {
                    for x in body.left()..body.right() {
                        let p = Position::new(x, y);
                        prop_assert_eq!(a.body_char(p, wrap_a, &ra), b.body_char(p, wrap_b, &rb));
                    }
                }
            }
        }
    }
}
