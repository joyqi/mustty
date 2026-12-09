use mustty::app::App;
use mustty::editor::document::{Document, FileMeta};

mod support;
use mustty::input::{Event, KeyCode, KeyEvent, KeyModifiers};
use mustty::settings::Field;
use mustty::view;
use ratatui::Terminal;
use ratatui::backend::{Backend, TestBackend};
use ratatui::layout::{Position, Size};
use support::lf_meta;

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::from(code))
}

fn draw(path: Option<&str>, raw: &str, w: u16, h: u16, events: &[Event]) -> TestBackend {
    // Snapshots are recorded with the Chinese UI
    mustty::i18n::init_for_test("zh-CN");
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    let meta = lf_meta(path);
    let mut app = App::new(Document::parse(raw, meta), Size::new(w, h), false);
    for ev in events {
        app.handle(ev.clone());
    }
    terminal.draw(|f| view::render(f, &mut app)).unwrap();
    terminal.backend().clone()
}

fn render(raw: &str, w: u16, h: u16, keys: &[KeyCode]) -> String {
    let events: Vec<_> = keys.iter().map(|&k| key(k)).collect();
    snapshot(draw(Some("notes.md"), raw, w, h, &events))
}

fn snapshot(mut backend: TestBackend) -> String {
    let cursor = backend.get_cursor_position().unwrap();
    let visible = backend.cursor_visible();
    format!("{backend}\ncursor: {cursor:?} visible: {visible}")
}

#[test]
fn empty_document() {
    insta::assert_snapshot!(render("", 80, 24, &[]));
}

#[test]
fn cjk_content() {
    let raw = "# 春日\n\n春眠不觉晓，处处闻啼鸟。夜来风雨声，花落知多少。床前明月光，疑是地上霜。\n\nMixed 中英混排 text with「引号」和（括号）。\n";
    insta::assert_snapshot!(render(raw, 40, 10, &[KeyCode::Down, KeyCode::Right]));
}

#[test]
fn scrolled_to_middle() {
    let raw: String = (1..=200)
        .map(|i| format!("Line {i} of a long document.\n"))
        .collect();
    let keys = [KeyCode::PageDown; 5];
    insta::assert_snapshot!(render(&raw, 80, 24, &keys));
}

#[test]
fn too_small() {
    insta::assert_snapshot!(render("# 标题\n\n正文", 8, 3, &[]));
}

#[test]
fn end_of_full_row_does_not_overlap() {
    // 40×10: body is 36 wide at x = 2, y = 1. Exactly 18 CJK characters fill the first visual row
    let raw = "一二三四五六七八九十一二三四五六七八九十";
    let mut b = draw(Some("n.md"), raw, 40, 10, &[key(KeyCode::End)]);
    assert_eq!(b.get_cursor_position().unwrap(), Position::new(38, 1));
    // The same char index shows at the start of the next row by default
    let events = [key(KeyCode::Down), key(KeyCode::Home)];
    let mut b = draw(Some("n.md"), raw, 40, 10, &events);
    assert_eq!(b.get_cursor_position().unwrap(), Position::new(2, 2));
}

#[test]
fn editing_title_and_dirty_marker() {
    let mut events = vec![key(KeyCode::Up)];
    events.extend("新".chars().map(|c| key(KeyCode::Char(c))));
    insta::assert_snapshot!(snapshot(draw(
        Some("notes.md"),
        "# 旧标题\n\n正文\n",
        40,
        10,
        &events
    )));
}

#[test]
fn untitled_save_as_prompt() {
    mustty::i18n::init_for_test("zh-CN");
    // The prefilled name depends on what the directory holds, so use an empty temp dir
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new(Document::parse("", lf_meta(None)), Size::new(40, 10), false);
    app.save_dir = dir.path().to_path_buf();
    let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
    let mut shot = |app: &mut App| {
        terminal.draw(|f| view::render(f, app)).unwrap();
        snapshot(terminal.backend().clone())
    };
    for c in "hi".chars() {
        app.handle(key(KeyCode::Char(c)));
    }
    app.handle(Event::Key(KeyEvent::new(
        KeyCode::Char('s'),
        KeyModifiers::CONTROL,
    )));
    // Prefilled with untitled.md, the stem selected and the cursor before .md
    insta::assert_snapshot!("untitled_save_as_prompt_prefilled", shot(&mut app));
    // Typing replaces the stem: a.md
    app.handle(key(KeyCode::Char('a')));
    insta::assert_snapshot!(shot(&mut app));
}

/// Splits each line into styled runs (`"text" style`), skipping unstyled whitespace, so
/// highlighting and selection are easy to review in snapshots.
fn styled(backend: &TestBackend) -> String {
    let buf = backend.buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        let mut runs: Vec<(String, String)> = Vec::new();
        for x in 0..buf.area.width {
            let cell = &buf[(x, y)];
            let mut style = format!("{:?}", cell.modifier);
            if cell.fg != ratatui::style::Color::Reset {
                style += &format!(" fg={:?}", cell.fg);
            }
            if cell.bg != ratatui::style::Color::Reset {
                style += &format!(" bg={:?}", cell.bg);
            }
            match runs.last_mut() {
                Some((text, s)) if *s == style => text.push_str(cell.symbol()),
                _ => runs.push((cell.symbol().to_owned(), style)),
            }
        }
        let shown: Vec<String> = runs
            .into_iter()
            .filter(|(t, s)| !(t.trim().is_empty() && s == "NONE"))
            .map(|(t, s)| format!("{:?} {s}", t.trim_end()))
            .collect();
        if !shown.is_empty() {
            out += &format!("{y:2}: {}\n", shown.join(" | "));
        }
    }
    out
}

const MARKDOWN: &str = "# 高亮演示\n\n## 二级 **标题**\n普通 *强调* 与 **加粗** 与 `code`\n**未闭合的加粗 后文不应变粗\n> 引用\n- [ ] 列表 [链接](https://x.io)\n---\n```rust\nlet a = 1; // **不是加粗**\n```\n栅栏之后恢复正常\n裸链接 https://x.io/a_b，还有 www.y.io。\n";

#[test]
fn markdown_highlight_styles() {
    insta::assert_snapshot!(styled(&draw(Some("hl.md"), MARKDOWN, 60, 24, &[])));
}

#[test]
fn selection_is_reversed() {
    let shift = |code| Event::Key(KeyEvent::new(code, KeyModifiers::SHIFT));
    let events = [
        key(KeyCode::Down),
        Event::Key(KeyEvent::new(
            KeyCode::Right,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        shift(KeyCode::Down),
    ];
    let b = draw(Some("hl.md"), MARKDOWN, 60, 24, &events);
    insta::assert_snapshot!(format!("{}\n{}", styled(&b), snapshot(b.clone())));
}

fn draw_with(
    config: &mustty::config::Config,
    raw: &str,
    w: u16,
    h: u16,
    events: &[Event],
    hint: bool,
) -> TestBackend {
    mustty::i18n::init_for_test("zh-CN");
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    let meta = lf_meta(Some("notes.md"));
    let mut app = App::with_config(Document::parse(raw, meta), Size::new(w, h), config);
    if hint {
        app.show_startup_hint(std::time::Instant::now());
    }
    for ev in events {
        app.handle(ev.clone());
    }
    terminal.draw(|f| view::render(f, &mut app)).unwrap();
    terminal.backend().clone()
}

#[test]
fn typewriter_at_document_start_and_startup_hint() {
    let config = mustty::config::Config {
        typewriter: true,
        ..Default::default()
    };
    // 40×12: the body is 6 rows tall and the cursor line stays on row 3; blank space above the
    // start of the document
    let b = draw_with(
        &config,
        "第一行\n第二行\n第三行\n",
        40,
        12,
        &[key(KeyCode::Down)],
        true,
    );
    insta::assert_snapshot!(snapshot(b));
}

#[test]
fn focus_mode_dims_other_paragraphs_and_vim_label() {
    let config = mustty::config::Config {
        focus_mode: true,
        vim: true,
        ..Default::default()
    };
    let raw = "第一段第一行\n第一段第二行\n\n第二段（光标在这里）\n第二段续\n\n第三段\n";
    let events = [
        key(KeyCode::Char('j')),
        key(KeyCode::Char('j')),
        key(KeyCode::Char('j')),
    ];
    let b = draw_with(&config, raw, 40, 12, &events, false);
    insta::assert_snapshot!(format!("{}\n{}", styled(&b), snapshot(b.clone())));
}

fn draw_meta(meta: FileMeta, raw: &str, w: u16, h: u16, events: &[Event]) -> TestBackend {
    mustty::i18n::init_for_test("zh-CN");
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    let mut app = App::new(Document::parse(raw, meta), Size::new(w, h), false);
    for ev in events {
        app.handle(ev.clone());
    }
    terminal.draw(|f| view::render(f, &mut app)).unwrap();
    terminal.backend().clone()
}

/// A file that exists on disk (mtime / size recorded when opened).
fn on_disk(path: &str) -> FileMeta {
    FileMeta {
        stamp: Some(mustty::editor::document::DiskStamp {
            mtime: std::time::SystemTime::UNIX_EPOCH,
            len: 0,
        }),
        ..lf_meta(Some(path))
    }
}

/// Styled runs of the status bar row only.
fn status_line(b: &TestBackend, y: u16) -> String {
    styled(b)
        .lines()
        .find(|l| l.starts_with(&format!("{y:2}:")))
        .unwrap_or("")
        .to_owned()
}

#[test]
fn save_mark_states() {
    let typed = [key(KeyCode::Char('x'))];
    let cases = [
        (
            "已保存：打开已有文件未修改",
            draw_meta(on_disk("notes.md"), "正文\n", 40, 10, &[]),
        ),
        (
            "有未保存修改",
            draw_meta(on_disk("notes.md"), "正文\n", 40, 10, &typed),
        ),
        ("空 Untitled", draw_meta(lf_meta(None), "", 40, 10, &[])),
        (
            "Untitled 有修改",
            draw_meta(lf_meta(None), "", 40, 10, &typed),
        ),
        (
            "尚未创建的新文件",
            draw_meta(lf_meta(Some("new.md")), "", 40, 10, &[]),
        ),
        // 24 columns: body is 20 wide, the file name is truncated from the left, and the mark
        // stays to the right of the truncated name
        (
            "窄窗口截断文件名",
            draw_meta(on_disk("a-rather-long-file-name.md"), "", 24, 10, &[]),
        ),
    ];
    let rows: Vec<String> = cases
        .iter()
        .map(|(name, b)| format!("{name}\n{}", status_line(b, 9)))
        .collect();
    insta::assert_snapshot!(rows.join("\n"));
    // The mark is never DIM: saved is a green ●, unsaved is * in the default foreground
    let saved = &cases[0].1;
    let cell = (0..40)
        .map(|x| &saved.buffer()[(x, 9)])
        .find(|c| c.symbol() == "●")
        .unwrap();
    assert_eq!(
        (cell.fg, cell.modifier),
        (
            ratatui::style::Color::Green,
            ratatui::style::Modifier::empty()
        )
    );
    let dirty = &cases[1].1;
    let cell = (0..40)
        .map(|x| &dirty.buffer()[(x, 9)])
        .find(|c| c.symbol() == "*")
        .unwrap();
    assert_eq!(
        (cell.fg, cell.modifier),
        (
            ratatui::style::Color::Reset,
            ratatui::style::Modifier::empty()
        )
    );
}

#[test]
fn prompt_hides_save_mark() {
    let ctrl_s = Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    let b = draw_meta(
        lf_meta(None),
        "",
        40,
        10,
        &[key(KeyCode::Char('x')), ctrl_s.clone()],
    );
    assert!(!status_line(&b, 9).contains('*'), "{}", status_line(&b, 9));
    // Restored once Esc closes the prompt
    let b = draw_meta(
        lf_meta(None),
        "",
        40,
        10,
        &[key(KeyCode::Char('x')), ctrl_s, key(KeyCode::Esc)],
    );
    assert!(status_line(&b, 9).contains('*'), "{}", status_line(&b, 9));
}

#[test]
fn english_status_bar() {
    mustty::i18n::init_for_test("en");
    let text = |events: &[Event]| {
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        let mut app = App::new(Document::parse("", lf_meta(None)), Size::new(60, 10), false);
        for ev in events {
            app.handle(ev.clone());
        }
        terminal.draw(|f| view::render(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        buf.content.iter().map(|c| c.symbol()).collect::<String>()
    };
    let empty = text(&[]);
    assert!(
        empty.contains("Untitled") && empty.contains("0 words"),
        "{empty}"
    );
    let one = text(&[key(KeyCode::Down), key(KeyCode::Char('a'))]);
    assert!(one.contains("1 word ") && !one.contains("1 words"), "{one}");
    let title = text(&[key(KeyCode::Up)]);
    assert!(title.contains("Title"), "{title}");
}

fn ctrl(c: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

/// Opens the settings panel with Ctrl+P, then presses ↓ `downs` times.
fn settings_panel(width: u16, w: u16, h: u16, downs: usize) -> String {
    let config = mustty::config::Config {
        width,
        autosave: false,
        ..mustty::config::Config::default()
    };
    let mut events = vec![ctrl('p')];
    events.extend(std::iter::repeat_n(key(KeyCode::Down), downs));
    let b = draw_with(&config, "# 标题\n\n正文\n", w, h, &events, false);
    format!("{}\n{}", styled(&b), snapshot(b.clone()))
}

#[test]
fn settings_panel_width_40() {
    insta::assert_snapshot!(settings_panel(40, 50, 20, 1));
}

#[test]
fn settings_panel_width_72() {
    // Code color selected: the help line carries a colored sample
    insta::assert_snapshot!(settings_panel(72, 80, 24, 9));
}

#[test]
fn settings_panel_link_color_sample() {
    // Link color selected: the whole URL sample fits after the help text
    let downs = row_of(Field::LinkColor);
    insta::assert_snapshot!(settings_panel(72, 80, 24, downs));
}

#[test]
fn settings_panel_scrolls_when_short() {
    insta::assert_snapshot!(settings_panel(72, 80, 12, 7));
}

/// Settings panel with the `Cursor` item selected; `vim` decides the labels and help line of the
/// two cursor items.
fn settings_cursor_rows(vim: bool, events: &[Event]) -> TestBackend {
    let config = mustty::config::Config {
        vim,
        autosave: false,
        ..mustty::config::Config::default()
    };
    draw_with(&config, "# 标题\n\n正文\n", 80, 28, events, false)
}

/// How many rows down the settings panel lists a field
fn row_of(field: Field) -> usize {
    Field::ALL.iter().position(|&f| f == field).unwrap()
}

fn cursor_row_events() -> Vec<Event> {
    let mut events = vec![ctrl('p')];
    events.extend(std::iter::repeat_n(
        key(KeyCode::Down),
        row_of(Field::Cursor),
    ));
    events
}

#[test]
fn settings_cursor_labels_without_vim() {
    let b = settings_cursor_rows(false, &cursor_row_events());
    let text = format!("{b}");
    assert!(text.contains("光标闪烁") && !text.contains("插入模式"));
    let help = text
        .lines()
        .find(|l| l.contains("写作时的光标形状"))
        .unwrap();
    assert!(
        !help.contains("vim") && !help.contains("方块"),
        "help line must not mention vim: {help:?}"
    );
    insta::assert_snapshot!(snapshot(b));
}

#[test]
fn settings_cursor_labels_with_vim() {
    let b = settings_cursor_rows(true, &cursor_row_events());
    let text = format!("{b}");
    assert!(text.contains("插入模式光标 ") && text.contains("插入模式光标闪烁"));
    assert!(text.contains("仅在插入模式生效；普通和可视模式固定为方块"));
    insta::assert_snapshot!(snapshot(b));
}

#[test]
fn settings_cursor_labels_follow_vim_toggle_live() {
    // With the panel open, toggle the Vim row: the two cursor labels change on the spot, no need to
    // close and reopen the panel
    let mut events = vec![ctrl('p'), key(KeyCode::Down), key(KeyCode::Right)];
    let on = format!("{}", settings_cursor_rows(false, &events));
    assert!(on.contains("插入模式光标闪烁"), "{on}");
    events.push(key(KeyCode::Right));
    let off = format!("{}", settings_cursor_rows(false, &events));
    assert!(
        off.contains("光标闪烁") && !off.contains("插入模式"),
        "{off}"
    );
}

/// vim on: starts in Normal mode; i enters Insert mode, v enters Visual mode.
fn vim_frame(events: &[Event]) -> TestBackend {
    let config = mustty::config::Config {
        vim: true,
        autosave: false,
        ..mustty::config::Config::default()
    };
    draw_with(&config, "hello world\n", 40, 10, events, false)
}

/// Position of the first occurrence of some text in the buffer.
fn find_text(b: &TestBackend, text: &str) -> (u16, u16) {
    let buf = b.buffer();
    (0..buf.area.height)
        .find_map(|y| {
            let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
            row.find(text).map(|x| (x as u16, y))
        })
        .unwrap_or_else(|| panic!("{text:?} not on screen"))
}

#[test]
fn vim_mode_indicator_styles() {
    use ratatui::style::{Color, Modifier};
    let cases = [
        (
            "INS",
            vec![key(KeyCode::Char('i'))],
            Color::Reset,
            Modifier::empty(),
        ),
        ("NOR", vec![], Color::Reset, Modifier::DIM),
        (
            "VIS",
            vec![key(KeyCode::Char('v'))],
            Color::Yellow,
            Modifier::empty(),
        ),
    ];
    let mut lines = Vec::new();
    for (label, events, fg, modifier) in cases {
        let b = vim_frame(&events);
        let (x, y) = find_text(&b, &format!("{label} notes.md"));
        for i in 0..3 {
            let cell = &b.buffer()[(x + i, y)];
            assert_eq!((cell.fg, cell.modifier), (fg, modifier), "{label}");
        }
        // The space and file name stay DIM, setting them apart from the mode label
        for i in 3..12 {
            assert_eq!(b.buffer()[(x + i, y)].modifier, Modifier::DIM, "{label}");
        }
        lines.push(status_line(&b, y));
    }
    insta::assert_snapshot!(lines.join("\n"));
}

/// Collects the bytes CrosstermBackend writes.
#[derive(Clone, Default)]
struct Sink(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Bytes from the real terminal backend: no DIM before INS, DIM (SGR 2) on NOR, and a yellow
/// foreground (SGR 33 or 38;5;3) on VIS.
#[test]
fn vim_mode_indicator_sgr() {
    use ratatui::backend::CrosstermBackend;
    use ratatui::{TerminalOptions, Viewport};
    let sgr_before = |events: &[Event], label: &str| -> (bool, Option<u8>) {
        mustty::i18n::init_for_test("zh-CN");
        let config = mustty::config::Config {
            vim: true,
            autosave: false,
            ..mustty::config::Config::default()
        };
        let (w, h) = (40, 10);
        let mut app = App::with_config(
            Document::parse("hello world\n", lf_meta(Some("notes.md"))),
            Size::new(w, h),
            &config,
        );
        for ev in events {
            app.handle(ev.clone());
        }
        let options = TerminalOptions {
            viewport: Viewport::Fixed(ratatui::layout::Rect::new(0, 0, w, h)),
        };
        let sink = Sink::default();
        let mut terminal =
            Terminal::with_options(CrosstermBackend::new(sink.clone()), options).unwrap();
        terminal.draw(|f| view::render(f, &mut app)).unwrap();
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        let at = out
            .find(label)
            .unwrap_or_else(|| panic!("{label} in {out:?}"));
        sgr_state(&out[..at])
    };
    assert_eq!(
        sgr_before(&[key(KeyCode::Char('i'))], "INS"),
        (false, None),
        "INS: no DIM, default foreground"
    );
    assert_eq!(sgr_before(&[], "NOR"), (true, None), "NOR: DIM (SGR 2)");
    assert_eq!(
        sgr_before(&[key(KeyCode::Char('v'))], "VIS"),
        (false, Some(3)),
        "VIS: yellow foreground (SGR 33 / 38;5;3), no DIM"
    );
}

/// Replays the SGR sequences in a byte stream and returns the final (DIM?, ANSI foreground index).
fn sgr_state(bytes: &str) -> (bool, Option<u8>) {
    let (mut dim, mut fg) = (false, None);
    for seq in bytes.split("\x1b[").skip(1) {
        let Some(params) = seq.split_once('m').map(|(p, _)| p) else {
            continue;
        };
        if !params.chars().all(|c| c.is_ascii_digit() || c == ';') {
            continue;
        }
        let mut it = params.split(';').map(|p| p.parse::<u16>().unwrap_or(0));
        while let Some(p) = it.next() {
            match p {
                0 => (dim, fg) = (false, None),
                2 => dim = true,
                22 => dim = false,
                30..=37 => fg = Some((p - 30) as u8),
                38 if it.next() == Some(5) => fg = it.next().map(|n| n as u8),
                39 => fg = None,
                _ => {}
            }
        }
    }
    (dim, fg)
}

#[test]
fn without_vim_status_starts_with_file_name() {
    let b = draw(Some("notes.md"), "hello\n", 40, 10, &[]);
    let (x, y) = find_text(&b, "notes.md");
    let row: String = (0..40).map(|x| b.buffer()[(x, y)].symbol()).collect();
    // The left segment starts at the body's left edge: only centering padding before it, no space
    // left over from a mode label
    assert!(row.trim_start().starts_with("notes.md"), "{row:?}");
    let body_x = find_text(&b, "hello").0;
    assert_eq!(x, body_x, "aligned with the body's left edge");
}

/// Switching the language from Auto to English in the panel: with the same App, by the next frame
/// the panel's own labels, the help line and the status bar hints are all in English.
#[test]
fn settings_language_switches_live() {
    let config = mustty::config::Config {
        autosave: false,
        ..mustty::config::Config::default()
    };
    mustty::i18n::init_for_test("zh-CN");
    // Tall enough for the whole list, so every label is on screen
    let (w, h) = (80, 30);
    let doc = Document::parse("# 标题\n\n正文\n", lf_meta(Some("notes.md")));
    let mut app = App::with_config(doc, Size::new(w, h), &config);
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    app.handle(ctrl('p'));
    for _ in 0..row_of(Field::Lang) {
        app.handle(key(KeyCode::Down));
    }
    terminal.draw(|f| view::render(f, &mut app)).unwrap();
    let zh = terminal.backend().clone();
    // Auto → English
    app.handle(key(KeyCode::Right));
    terminal.draw(|f| view::render(f, &mut app)).unwrap();
    let en = terminal.backend().clone();
    insta::assert_snapshot!("settings_language_zh", snapshot(zh));
    insta::assert_snapshot!("settings_language_en", snapshot(en.clone()));
    let text: String = en.buffer().content.iter().map(|c| c.symbol()).collect();
    for s in [
        "Settings",
        "Body width",
        "Interface language",
        "Enter save",
        "‹ English ›",
    ] {
        assert!(text.contains(s), "{s:?} was not switched");
    }
    // Back to Auto: renegotiate from the real environment variables and system locale, and show the
    // result after Auto
    app.handle(key(KeyCode::Left));
    let negotiated = mustty::i18n::negotiate(|k| std::env::var(k).ok(), sys_locale_or_none());
    assert_eq!(mustty::i18n::current(), negotiated);
    let shown = app_lang_shown(&mut terminal, &mut app);
    assert!(shown.ends_with(&format!("›  ({negotiated})")), "{shown:?}");
}

/// Value of the language row in the panel.
fn app_lang_shown(terminal: &mut Terminal<TestBackend>, app: &mut App) -> String {
    terminal.draw(|f| view::render(f, app)).unwrap();
    let buf = terminal.backend().buffer();
    let row = (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .find(|r| r.contains('‹') && (r.contains("Language") || r.contains("语言")))
        .unwrap();
    row[row.find('‹').unwrap()..].trim_end().to_owned()
}

/// Same system locale source as `i18n::use_config`.
fn sys_locale_or_none() -> Option<String> {
    sys_locale::get_locale()
}

/// Opens the help panel with Ctrl+G, presses `keys` in order, and returns the rendered frame and
/// the App.
fn help_panel(vim: bool, w: u16, h: u16, keys: &[Event]) -> (TestBackend, App) {
    mustty::i18n::init_for_test("en");
    let config = mustty::config::Config {
        vim,
        autosave: false,
        ..mustty::config::Config::default()
    };
    let doc = Document::parse("hello\n", lf_meta(Some("notes.md")));
    let mut app = App::with_config(doc, Size::new(w, h), &config);
    app.handle(ctrl('g'));
    for k in keys {
        app.handle(k.clone());
    }
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal.draw(|f| view::render(f, &mut app)).unwrap();
    (terminal.backend().clone(), app)
}

/// The preview over a document with front matter, a heading, a list, a quote, code and a table;
/// the title stays in the title row, no hardware cursor, the position on the right.
#[test]
fn preview_renders_the_document() {
    let raw = "---\ntags: [a]\n---\n\n# 春日\n\nSome *emphasis* and a [link](https://x.y) in 中文。\n\n## Part\n\n- one\n  - two 二\n\n> quoted\n\n```rust\nlet x = 1; // c\n```\n\n| a | 表头 |\n|---|---:|\n| 1 | 二 |\n";
    let b = draw(Some("n.md"), raw, 60, 30, &[ctrl('e')]);
    insta::assert_snapshot!(format!("{}\n{}", styled(&b), snapshot(b.clone())));
}

#[test]
fn help_panel_default() {
    let (b, _) = help_panel(false, 80, 50, &[]);
    insta::assert_snapshot!(format!("{}\n{}", styled(&b), snapshot(b.clone())));
}

#[test]
fn help_panel_vim_shows_three_groups() {
    let (b, _) = help_panel(true, 80, 90, &[]);
    let text = snapshot(b.clone());
    for group in ["Insert mode", "Normal mode", "Visual (selection)"] {
        assert!(text.contains(group), "{group}");
    }
    insta::assert_snapshot!(text);
}

#[test]
fn help_panel_scrolled_to_the_end() {
    let downs = vec![key(KeyCode::PageDown); 20];
    let (b, _) = help_panel(true, 80, 24, &downs);
    let text = snapshot(b.clone());
    assert!(text.contains("End the selection"), "last entries visible");
    insta::assert_snapshot!(text);
}

/// When the window is too small it shows only the notice, like every other screen; the panel is
/// still there once the size recovers.
#[test]
fn help_panel_survives_too_small() {
    let (_, mut app) = help_panel(false, 80, 24, &[]);
    // Under 10 columns wide counts as "window too small"
    let mut terminal = Terminal::new(TestBackend::new(9, 3)).unwrap();
    app.handle(Event::Resize(9, 3));
    terminal.draw(|f| view::render(f, &mut app)).unwrap();
    let tiny: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(tiny.starts_with("Window"), "{tiny:?}");
    app.handle(Event::Resize(80, 24));
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|f| view::render(f, &mut app)).unwrap();
    let back: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        back.contains("Keys") && back.contains("Ctrl+S"),
        "still the help panel after recovery"
    );
}

/// Code blocks with a language, in the default scheme: the block in code_color, keywords bold,
/// strings green, comments dim, numbers and types in the base color, diff lines green and red
fn code_block(info: &str, code: &str, highlight: bool) -> String {
    let config = mustty::config::Config {
        code_highlight: highlight,
        ..Default::default()
    };
    let raw = format!("段落\n\n```{info}\n{code}\n```\n");
    styled(&draw_with(&config, &raw, 60, 20, &[], false))
}

const RUST_CODE: &str = "/// Doc comment\nfn parse<'a>(s: &'a str) -> Option<u32> {\n    let n = 0x1F + 3; // it's fine\n    Some(r#\"raw \"q\"\"#.len() as u32)\n}";

#[test]
fn code_block_rust() {
    insta::assert_snapshot!(code_block("rust", RUST_CODE, true));
}

#[test]
fn code_block_javascript() {
    let code = "const re = /ab+c/gi, half = total / 2;\nconst msg = `hi ${user.name}`; // template\nexport default function load(p) { return null; }";
    insta::assert_snapshot!(code_block("js", code, true));
}

#[test]
fn code_block_python() {
    let code = "def greet(name: str) -> None:\n    \"\"\"Say hello.\n    Twice.\"\"\"  # doc\n    print(f\"hi {name}\", 42, True)";
    insta::assert_snapshot!(code_block("python", code, true));
}

#[test]
fn code_block_diff() {
    let code = "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n-let a = 1;\n+let a = 2;\n same";
    insta::assert_snapshot!(code_block("diff", code, true));
}

#[test]
fn code_block_highlight_off_is_one_color() {
    insta::assert_snapshot!(code_block("rust", RUST_CODE, false));
}

/// The cell style of the first occurrence of `text` on screen
fn style_at(b: &TestBackend, text: &str) -> ratatui::style::Style {
    let (x, y) = find_text(b, text);
    b.buffer()[(x, y)].style()
}

#[test]
fn code_colors_follow_code_color() {
    use ratatui::style::{Color, Modifier};
    let config = mustty::config::Config {
        code_color: mustty::config::AnsiColor::Yellow,
        ..Default::default()
    };
    let raw = "段落\n\n```rust\nlet s = \"str\"; // note\n```\n";
    let b = draw_with(&config, raw, 60, 12, &[], false);
    let keyword = style_at(&b, "let");
    assert_eq!(keyword.fg, Some(Color::Yellow));
    assert!(keyword.add_modifier.contains(Modifier::BOLD));
    assert_eq!(style_at(&b, "\"str\"").fg, Some(Color::Green));
    let comment = style_at(&b, "// note");
    assert_eq!(comment.fg, Some(Color::Yellow));
    assert!(comment.add_modifier.contains(Modifier::DIM));
}

/// Focus mode dims a code block outside the current paragraph, syntax colors included
#[test]
fn focus_mode_dims_code_blocks_too() {
    use ratatui::style::Modifier;
    let config = mustty::config::Config {
        focus_mode: true,
        ..Default::default()
    };
    // The first line is the title; the cursor starts in the body's first paragraph
    let raw = "标题\nhere is the cursor\n\n```rust\nlet s = \"str\";\n```\n";
    let b = draw_with(&config, raw, 60, 12, &[], false);
    for text in ["let", "\"str\""] {
        let style = style_at(&b, text);
        assert!(style.add_modifier.contains(Modifier::DIM), "{text}");
    }
    assert!(!style_at(&b, "here").add_modifier.contains(Modifier::DIM));
}

// ---- find ----

/// Ctrl+F, then the query typed key by key.
fn find_keys(query: &str) -> Vec<Event> {
    std::iter::once(ctrl('f'))
        .chain(query.chars().map(|c| key(KeyCode::Char(c))))
        .collect()
}

const FIND_DOC: &str = "春天来了。\n春天的风，春天的雨。\n\n夏天之后又是春天，\n春天。\n";

#[test]
fn find_bar_shows_the_match_count() {
    // The cursor starts on line 2, so the preview lands on the second of five matches
    let mut events = vec![key(KeyCode::Down)];
    events.extend(find_keys("春天"));
    insta::assert_snapshot!(snapshot(draw(Some("n.md"), FIND_DOC, 40, 10, &events)));
}

#[test]
fn find_bar_no_matches() {
    let b = draw(Some("n.md"), FIND_DOC, 40, 10, &find_keys("秋天"));
    insta::assert_snapshot!(format!("{}\n{}", status_line(&b, 9), snapshot(b.clone())));
}

#[test]
fn find_bar_drops_the_count_when_narrow() {
    // 14 columns of status line: "查找: " (6) + "1/5" (3) + 1 + 8 > 14
    let b = draw(Some("n.md"), FIND_DOC, 14, 10, &find_keys("春天"));
    let row: String = (0..14).map(|x| b.buffer()[(x, 9)].symbol()).collect();
    assert!(!row.contains('/'), "{row:?}");
    insta::assert_snapshot!(snapshot(b));
}

/// Too small: only the notice, like every other screen; the bar is still open afterwards.
#[test]
fn find_bar_survives_too_small() {
    mustty::i18n::init_for_test("zh-CN");
    let doc = Document::parse(FIND_DOC, lf_meta(Some("n.md")));
    let mut app = App::new(doc, Size::new(40, 10), false);
    for ev in find_keys("春天") {
        app.handle(ev);
    }
    app.handle(Event::Resize(8, 3));
    let mut terminal = Terminal::new(TestBackend::new(8, 3)).unwrap();
    terminal.draw(|f| view::render(f, &mut app)).unwrap();
    insta::assert_snapshot!(snapshot(terminal.backend().clone()));
    app.handle(Event::Resize(40, 10));
    let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
    terminal.draw(|f| view::render(f, &mut app)).unwrap();
    let row: String = (0..40)
        .map(|x| terminal.backend().buffer()[(x, 9)].symbol())
        .collect();
    assert!(
        row.trim_end().ends_with("1/5"),
        "still the find bar: {row:?}"
    );
}

/// Matches are yellow + underlined, the current one yellow + reversed; DIM marks around a match
/// don't dim it.
#[test]
fn find_highlight_styles() {
    let raw = "## 春天的标题\n春天来了，**春天**和 [春天](https://x.io)。\n\n春天\n";
    let b = draw(Some("n.md"), raw, 40, 10, &find_keys("春天"));
    insta::assert_snapshot!(styled(&b));
}

/// A match in a code block covers the code color.
#[test]
fn find_highlight_in_code_block() {
    let config = mustty::config::Config {
        code_color: mustty::config::AnsiColor::Cyan,
        ..Default::default()
    };
    let raw = "段落\n\n```rust\nlet value = \"value\"; // value\n```\n";
    let mut events = find_keys("value");
    events.push(key(KeyCode::Enter));
    let b = draw_with(&config, raw, 50, 10, &events, false);
    insta::assert_snapshot!(styled(&b));
}

/// In focus mode, matches in dimmed paragraphs are not dimmed.
#[test]
fn find_highlight_in_dimmed_paragraph() {
    use ratatui::style::{Color, Modifier};
    let config = mustty::config::Config {
        focus_mode: true,
        ..Default::default()
    };
    let raw = "first key\n\nsecond key and key\n";
    let b = draw_with(&config, raw, 40, 10, &find_keys("key"), false);
    let out = styled(&b);
    let dimmed = style_at(&b, "key and");
    assert_eq!(dimmed.fg, Some(Color::Yellow));
    assert!(dimmed.add_modifier.contains(Modifier::UNDERLINED));
    assert!(!dimmed.add_modifier.contains(Modifier::DIM));
    assert!(style_at(&b, "second").add_modifier.contains(Modifier::DIM));
    insta::assert_snapshot!(out);
}

/// The selection goes on top of the match styles: vim Visual, then a find that extends it.
#[test]
fn find_selection_covers_matches() {
    let config = mustty::config::Config {
        vim: true,
        ..Default::default()
    };
    let raw = "x key y key z key\n";
    let mut events = vec![
        key(KeyCode::Esc),
        key(KeyCode::Char('v')),
        key(KeyCode::Char('/')),
    ];
    events.extend("key".chars().map(|c| key(KeyCode::Char(c))));
    events.push(key(KeyCode::Enter));
    events.push(key(KeyCode::Char('n')));
    let b = draw_with(&config, raw, 40, 6, &events, false);
    insta::assert_snapshot!(styled(&b));
}

// ---- links ----

/// link_color paints link text and bare URLs; the URL in `(…)` stays dim. A selection reverses
/// the colored text and a find match keeps its yellow over the link color.
#[test]
fn link_color_with_selection_and_find() {
    let config = mustty::config::Config {
        vim: true,
        link_color: Some(mustty::config::AnsiColor::Blue),
        ..Default::default()
    };
    let raw = "[文字](https://x.io) 与 https://y.io 和 www.z.io\n";
    let mut events = vec![
        key(KeyCode::Esc),
        key(KeyCode::Char('v')),
        key(KeyCode::Char('/')),
    ];
    events.extend("io".chars().map(|c| key(KeyCode::Char(c))));
    events.push(key(KeyCode::Enter));
    let b = draw_with(&config, raw, 60, 6, &events, false);
    insta::assert_snapshot!(styled(&b));
}

// ---- rule lines ----

const RULES: &str = "第一段\n\n---\n\n第二段\n\n* * *\n";

/// A 16-row frame of `RULES` with `rule_lines` and `focus_mode` set, as styled runs and text.
fn rule_frame(rule_lines: bool, focus_mode: bool, w: u16, events: &[Event]) -> String {
    let config = mustty::config::Config {
        rule_lines,
        focus_mode,
        ..Default::default()
    };
    let b = draw_with(&config, RULES, w, 16, events, false);
    format!("{}\n{}", styled(&b), snapshot(b.clone()))
}

#[test]
fn rule_lines_off_shows_the_characters() {
    let off = rule_frame(false, false, 40, &[]);
    assert!(off.contains("---") && !off.contains('─'));
    insta::assert_snapshot!(off);
}

/// Cursor on the first paragraph: both rules are lines across the text column
#[test]
fn rule_lines_on_cursor_away() {
    insta::assert_snapshot!(rule_frame(true, false, 40, &[]));
}

/// The cursor's own line shows its characters; the other rule stays a line
#[test]
fn rule_lines_cursor_on_the_rule() {
    let events = [key(KeyCode::Down), key(KeyCode::Down)];
    insta::assert_snapshot!(rule_frame(true, false, 40, &events));
}

/// A selection that reaches into a rule reveals it
#[test]
fn rule_lines_selection_over_the_rule() {
    let shift = |code| Event::Key(KeyEvent::new(code, KeyModifiers::SHIFT));
    let events = [
        shift(KeyCode::Down),
        shift(KeyCode::Down),
        shift(KeyCode::Right),
    ];
    insta::assert_snapshot!(rule_frame(true, false, 40, &events));
}

/// A rule with a find match on it shows its characters, so the match is visible. The cursor
/// previews the first match; the second rule is revealed by its match alone.
#[test]
fn rule_lines_find_match_on_the_rule() {
    let config = mustty::config::Config {
        rule_lines: true,
        ..Default::default()
    };
    let raw = "第一段\n\n---\n\n第二段\n\n---\n\n* * *\n";
    let b = draw_with(&config, raw, 40, 18, &find_keys("--"), false);
    insta::assert_snapshot!(format!("{}\n{}", styled(&b), snapshot(b.clone())));
}

/// A rule too long for a narrow window wraps; each of its rows is a line
#[test]
fn rule_lines_narrow_window_wraps() {
    let config = mustty::config::Config {
        rule_lines: true,
        ..Default::default()
    };
    let raw = "段落\n\n- - - - - - - - - - - - - - - - - -\n\n后文\n";
    let b = draw_with(&config, raw, 24, 12, &[], false);
    let rows: Vec<String> = format!("{b}")
        .lines()
        .filter(|l| l.contains('─'))
        .map(str::to_owned)
        .collect();
    assert_eq!(rows.len(), 2, "one line per visual row");
    insta::assert_snapshot!(format!("{}\n{}", styled(&b), snapshot(b.clone())));
}

/// Focus mode dims the rules outside the current paragraph as it dims text
#[test]
fn rule_lines_in_focus_mode() {
    insta::assert_snapshot!(rule_frame(true, true, 40, &[]));
}

// ---- task items ----

/// A checked item's text is DIM, its marker as before; a selection and find matches layer on top
#[test]
fn checked_task_dims_its_text_under_selection_and_find() {
    let config = mustty::config::Config {
        vim: true,
        ..Default::default()
    };
    let raw = "- [ ] 待办\n- [x] 已完成 **重点**\n  - [X] 嵌套 完成\n> - [x] 引用\n";
    let mut events = vec![key(KeyCode::Char('j')), key(KeyCode::Char('v'))];
    events.push(key(KeyCode::Char('/')));
    events.extend("完成".chars().map(|c| key(KeyCode::Char(c))));
    events.push(key(KeyCode::Enter));
    let b = draw_with(&config, raw, 60, 8, &events, false);
    insta::assert_snapshot!(styled(&b));
}

/// Ctrl+D on a plain line makes it an unchecked task item, the cursor after the box
#[test]
fn ctrl_d_turns_a_plain_line_into_a_task() {
    let raw = "- [x] 已完成\n买牛奶\n";
    let b = draw(
        Some("notes.md"),
        raw,
        40,
        8,
        &[key(KeyCode::Down), ctrl('d')],
    );
    insta::assert_snapshot!(format!("{}\n{}", styled(&b), snapshot(b.clone())));
}

// ---- front matter ----

const FRONT: &str = "---\ntitle: 春日 *不是强调*\ntags:\n- a\n- [x] b\nlink: https://x.io\n---\n\n正文 *强调* 与 [链接](https://y.io)\n\n---\n\n后文\n";

/// A frame of `FRONT` with `config`, `ctrl+home` first so the cursor starts on the opening fence
fn front_frame(config: &mustty::config::Config, raw: &str, w: u16, events: &[Event]) -> String {
    let home = Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL));
    let events: Vec<Event> = std::iter::once(home)
        .chain(events.iter().cloned())
        .collect();
    let b = draw_with(config, raw, w, 22, &events, false);
    format!("{}\n{}", styled(&b), snapshot(b.clone()))
}

/// Every line of the block is dim, fences included, with no Markdown inside; the text after it
/// is Markdown again
#[test]
fn front_matter_plain() {
    insta::assert_snapshot!(front_frame(&Default::default(), FRONT, 60, &[]));
}

/// With rule_lines, the thematic break below the block is a line; the fences, the closing one
/// away from the cursor, keep their characters
#[test]
fn front_matter_rule_lines() {
    let config = mustty::config::Config {
        rule_lines: true,
        ..Default::default()
    };
    let frame = front_frame(&config, FRONT, 60, &[]);
    assert_eq!(frame.matches("\"---\" DIM").count(), 2, "{frame}");
    assert!(frame.contains(&"─".repeat(56)), "{frame}");
    insta::assert_snapshot!(frame);
}

/// Focus mode: the block stays dim with the cursor inside it, and the body paragraph is dimmed
#[test]
fn front_matter_focus_mode() {
    let config = mustty::config::Config {
        focus_mode: true,
        ..Default::default()
    };
    insta::assert_snapshot!(front_frame(&config, FRONT, 60, &[key(KeyCode::Down)]));
}

/// A selection inside the block is reversed over the dim text
#[test]
fn front_matter_selection() {
    let shift = |code| Event::Key(KeyEvent::new(code, KeyModifiers::SHIFT));
    let events = [
        key(KeyCode::Down),
        shift(KeyCode::Down),
        shift(KeyCode::Right),
    ];
    insta::assert_snapshot!(front_frame(&Default::default(), FRONT, 60, &events));
}

/// Find searches the block, and its matches are undimmed
#[test]
fn front_matter_find_match() {
    insta::assert_snapshot!(front_frame(
        &Default::default(),
        FRONT,
        60,
        &find_keys("tags")
    ));
}

/// A long value wraps in the 72-column text column like any line
#[test]
fn front_matter_long_value_wraps() {
    let long = "description: ".to_owned() + &"a long value that keeps going ".repeat(6);
    let raw = format!("---\ntitle: x\n{long}\n---\n\n正文\n");
    let frame = front_frame(&Default::default(), &raw, 80, &[]);
    insta::assert_snapshot!(frame);
}

/// Opening a file puts the cursor under the block and its blank lines, with the view still at
/// the top: the opening fence is the first body row
#[test]
fn front_matter_opens_under_the_block() {
    let b = draw_with(&Default::default(), FRONT, 60, 22, &[], false);
    let frame = format!("{b}");
    assert!(frame.lines().nth(4).unwrap().contains("---"), "{frame}");
    assert_eq!(
        b.clone().get_cursor_position().unwrap(),
        Position::new(2, 12)
    );
    insta::assert_snapshot!(snapshot(b));
}
