//! App state: one turn of the event loop at a time (`App::pump`), whoever drives it.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use web_time::Instant;

use ratatui::layout::{Rect, Size};

use crate::action::{Action, Motion, Target};
use crate::config::{self, Config};
use crate::editor::cursor::{Affinity, Cursor};
use crate::editor::document::Document;
use crate::editor::{Editor, Effect, Focus};
use crate::find::{self, Find, Origin};
use crate::help::{self, Help};
#[cfg(feature = "native")]
use crate::host::native::{FsConfigStore, FsDocStore};
use crate::host::{self, ConfigStore, CursorStyle, DocStore, HostCaps, HostOp, Pump, WindowTitle};
use crate::i18n::{t, t_args};
use crate::input::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use crate::io::file::{self, IoError};
use crate::keymap::{Keymap, Mode, NormalState};
use crate::markdown;
use crate::preview::Preview;
use crate::settings::{Outcome, Settings};
use crate::status::{Prompt, StatusModel};
use crate::text::grapheme::prev_boundary;
use crate::text::wrap::line_text;
use crate::view;
use crate::view::layout::{Layout, compute_layout};
use crate::view::mouse::{DRAG_SCROLL_INTERVAL, DragState, WHEEL_ROWS, map_mouse};
use crate::view::screen::ScreenMap;
use crate::view::viewport::Viewport;

/// The terminal event loop lives in the native host; this path stays for the binary
#[cfg(feature = "native")]
pub use crate::host::native::run;

/// Default idle time after the last edit before autosave (config key `autosave_idle_ms`).
pub const AUTOSAVE_IDLE: Duration = Duration::from_secs(2);
/// How long the startup key hint stays visible.
pub const HINT_TTL: Duration = Duration::from_secs(5);
/// How long the typewriter / focus mode toggle message stays visible.
pub const TOGGLE_TTL: Duration = Duration::from_secs(2);
/// How long other transient messages stay visible.
pub const INFO_TTL: Duration = Duration::from_secs(3);
/// Bodies larger than this refresh the word count on save instead of live.
pub const LARGE_FILE: usize = 5 * 1024 * 1024;
/// On Windows, this many consecutive typed characters in one event batch count as a paste.
pub const PASTE_MIN_CHARS: usize = 16;

pub struct App {
    pub(crate) editor: Editor,
    keymap: Keymap,
    mode: Mode,
    pub(crate) status: StatusModel,
    pub(crate) viewport: Viewport,
    area: Rect,
    /// The active config and the single source of truth; only `apply_config` modifies it.
    /// Parts of it are copied into sub-objects: Keymap (vim), Viewport (typewriter, scrolloff),
    /// and the Editor's WrapCache (tab_width, which also sets how many spaces Tab inserts). `apply_config` keeps them in sync
    pub(crate) config: Config,
    /// Where documents are saved
    docs: Box<dyn DocStore>,
    /// Config file the settings panel writes back to. With None, changes last only for this session (the test default, so tests never touch the real ~/.mustty.toml)
    config_store: Option<Box<dyn ConfigStore>>,
    caps: HostCaps,
    /// Settings panel (Ctrl+P); swallows every key while open
    pub(crate) settings: Option<Settings>,
    /// Help panel (Ctrl+G, or `?` in vim Normal mode); also swallows every key
    pub(crate) help: Option<Help>,
    /// Preview (Ctrl+E): the document rendered, read-only, in place of the editor; swallows every
    /// key. Nothing in the editor changes while it is open
    pub(crate) preview: Option<Preview>,
    /// Find: the bar (a second status-line input next to the save prompt), the accepted query
    /// and the highlight
    pub(crate) find: Find,
    /// Pending mouse capture toggle; the event loop applies it with `execute!` (WinAPI on Windows)
    mouse_capture: Option<bool>,
    /// Left-button drag in progress (only when the mouse is enabled)
    drag: Option<DragState>,
    /// Screen-to-document coordinate map from the last rendered frame; mouse handling reads only this
    pub(crate) screen: Option<ScreenMap>,
    /// Large file: the word count refreshes only on save
    large: bool,
    /// When content last changed. Cleared after each autosave attempt so a failure doesn't retry forever
    last_edit: Option<Instant>,
    /// Ctrl+Q was pressed once with unsaved changes
    quit_armed: bool,
    /// Clipboard writes and cursor shapes waiting for the host, in order; the event loop takes them
    output: Vec<HostOp>,
    osc52_warned: bool,
    /// Last cursor shape sent to the host, for dedup. TerminalGuard sets a bar at startup
    cursor_sent: Option<CursorStyle>,
    /// Window title already sent to the host, for dedup
    window_title: WindowTitle,
    /// Base for relative "Save as" paths; the prefilled untitled name also avoids collisions here. Defaults to the working directory at startup
    pub save_dir: PathBuf,
    pub should_quit: bool,
    pub needs_redraw: bool,
}

impl App {
    /// Default config; only autosave is specified.
    #[cfg(feature = "native")]
    pub fn new(doc: Document, size: Size, autosave: bool) -> Self {
        let config = Config {
            autosave,
            ..Config::default()
        };
        Self::with_config(doc, size, &config)
    }

    /// A terminal app: documents on disk, terminal capabilities.
    #[cfg(feature = "native")]
    pub fn with_config(doc: Document, size: Size, config: &Config) -> Self {
        Self::with_host(
            doc,
            size,
            config,
            Box::new(FsDocStore),
            None,
            HostCaps::native(),
        )
    }

    /// Builds with the default config, then applies `config` through `apply_config`, so startup and live changes share one code path.
    pub fn with_host(
        doc: Document,
        size: Size,
        config: &Config,
        docs: Box<dyn DocStore>,
        config_store: Option<Box<dyn ConfigStore>>,
        caps: HostCaps,
    ) -> Self {
        let area = Rect::new(0, 0, size.width, size.height);
        let large = doc.body().len_bytes() > LARGE_FILE;
        let base = Config::default();
        let editor = Editor::new(
            doc,
            compute_layout(area, base.width).body.width,
            base.tab_width,
        );
        let mut status = StatusModel::default();
        if large {
            status.info(t("msg-large-file"), Instant::now(), INFO_TTL);
        }
        status.words = editor.word_count();
        let mut app = Self {
            editor,
            keymap: Keymap { vim: base.vim },
            mode: Mode::Insert,
            status,
            viewport: Viewport {
                typewriter: base.typewriter,
                scrolloff: base.scrolloff,
                ..Viewport::default()
            },
            area,
            config: base,
            docs,
            config_store,
            caps,
            settings: None,
            help: None,
            preview: None,
            find: Find::default(),
            mouse_capture: None,
            drag: None,
            screen: None,
            large,
            last_edit: None,
            quit_armed: false,
            output: Vec::new(),
            osc52_warned: false,
            cursor_sent: None,
            window_title: Default::default(),
            save_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            should_quit: false,
            needs_redraw: true,
        };
        app.apply_config(config);
        app.mode = app.start_mode();
        // TerminalGuard already set the startup terminal state (mouse capture, bar cursor), so don't emit it again.
        // Push the cursor shape once more only if the configured one isn't a bar
        app.output.clear();
        app.mouse_capture = None;
        app.cursor_sent = Some(CursorStyle {
            shape: config::CursorShape::Bar,
            blink: false,
        });
        app.sync_cursor_style();
        app
    }

    /// Applies a config: compares each field with the current value and routes the differences to where each one lives.
    /// Startup (`with_config`) and every settings panel change go through here and nowhere else.
    pub fn apply_config(&mut self, new: &Config) {
        self.apply_config_at(new, Instant::now());
    }

    fn apply_config_at(&mut self, new: &Config, now: Instant) {
        let old = std::mem::replace(&mut self.config, new.clone());
        self.needs_redraw = true;
        // width: sync_body rewraps when it sees the body width change, so nothing to do here
        self.viewport.typewriter = new.typewriter;
        self.viewport.scrolloff = new.scrolloff;
        if new.tab_width != old.tab_width {
            // The other copy of tab_width: wrapping, rendering and the spaces Tab inserts all share the one in WrapCache
            let (doc, wrap, _) = self.editor.view();
            self.viewport.retab(new.tab_width, wrap, doc.body());
        }
        if new.typewriter != old.typewriter || new.width != old.width {
            let layout = self.layout();
            if !layout.too_small {
                self.sync_body(layout.body);
            }
        }
        if new.lang != old.lang {
            // From the next frame on, all text (including the panel itself) uses the new language; Auto renegotiates from the environment
            crate::i18n::use_config(new.lang);
        }
        self.keymap.vim = new.vim;
        if old.vim && !new.vim {
            self.leave_vim(now);
        }
        if new.mouse != old.mouse {
            self.drag = None;
            self.mouse_capture = Some(new.mouse);
        }
        // Turned from off to on: with unsaved changes, start the idle timer now so autosave fires as usual
        if new.autosave && !old.autosave && self.editor.is_dirty() {
            self.last_edit = Some(now);
        }
        // cursor / cursor_blink changed (live preview in the panel), or vim was turned off and we're back in Insert
        self.sync_cursor_style();
    }

    /// vim was turned off: force Normal mode back to Insert (the cursor returns to the configured shape) and clear pending / visual state and the selection.
    fn leave_vim(&mut self, now: Instant) {
        if matches!(self.mode, Mode::Insert) {
            return;
        }
        self.mode = Mode::Insert;
        if self.editor.selection().is_some() {
            self.editor.apply(&Action::Cancel, 1, now);
        }
    }

    /// vim Normal mode (not Visual) keeps the cursor on a character, as vim does: after any event
    /// (`$`, `l` on the last character, `x` at the end, a click past the end of a line, leaving
    /// Insert at the end) a cursor past the last character of its visual row moves back onto that
    /// character. An empty line has none, so the cursor stays. `preferred_col` is kept, so `j` / `k`
    /// through a short line still come back to the column they started from. The editing core knows
    /// nothing of modes; Visual keeps its inclusive range and Insert may sit at the end.
    fn clamp_normal_cursor(&mut self) {
        if !matches!(self.mode, Mode::Normal(s) if !s.visual) {
            return;
        }
        match self.editor.focus {
            Focus::Body => {
                let rope = self.editor.doc().body();
                let c = self.editor.cursor;
                let line = rope.char_to_line(c.head);
                let start = rope.line_to_char(line);
                let end = start + line_text(rope, line).chars().count();
                // Upstream: shown after the last character of a soft-wrapped row
                let past = c.head == end || c.affinity == Affinity::Upstream;
                let head = if past && c.head > start {
                    Cursor::prev(rope, c.head)
                } else {
                    c.head
                };
                self.editor.cursor.head = head;
                self.editor.cursor.affinity = Affinity::Downstream;
            }
            Focus::Title => {
                let text = self.editor.doc().title_text();
                let len = text.chars().count();
                if self.editor.title_cursor >= len && len > 0 {
                    self.editor.title_cursor = prev_boundary(text, len);
                }
            }
        }
    }

    /// The cursor shape to show right now. vim Normal mode (including Visual) is always a block: it signals command mode and isn't a preference.
    /// While the settings panel is open, always use the configured shape so the panel can preview it; the find bar is an input, so it does too.
    pub(crate) fn cursor_style(&self) -> CursorStyle {
        if self.settings.is_none()
            && self.find.bar.is_none()
            && matches!(self.mode, Mode::Normal(_))
        {
            CursorStyle::STEADY_BLOCK
        } else {
            CursorStyle {
                shape: self.config.cursor,
                blink: self.config.cursor_blink,
            }
        }
    }

    /// The only place that pushes the cursor shape, and only when it differs from the last one written. Called after every event and every config change.
    fn sync_cursor_style(&mut self) {
        let style = self.cursor_style();
        if self.cursor_sent != Some(style) {
            self.output.push(HostOp::Cursor(style));
            self.cursor_sent = Some(style);
        }
    }

    /// Config file the settings panel writes back to on Enter.
    #[cfg(feature = "native")]
    pub fn set_config_path(&mut self, path: Option<PathBuf>) {
        self.set_config_store(
            path.map(|p| Box::new(FsConfigStore::new(p)) as Box<dyn ConfigStore>),
        );
    }

    pub fn set_config_store(&mut self, store: Option<Box<dyn ConfigStore>>) {
        self.config_store = store;
    }

    pub fn layout(&self) -> Layout {
        compute_layout(self.area, self.config.width)
    }

    pub fn measure(&self) -> u16 {
        self.config.width
    }

    /// The document being edited, as it stands now (unsaved changes included).
    pub fn document(&self) -> &Document {
        self.editor.doc()
    }

    /// Replaces the document with `doc` as if the app had started with it: cursor at the start, no undo
    /// history (it belongs to the old text) and no selection, the starting mode, panels, prompt and messages
    /// closed. The config and the host stay; the window title follows on the next turn.
    pub fn open_document(&mut self, doc: Document) {
        self.large = doc.body().len_bytes() > LARGE_FILE;
        self.editor = Editor::new(doc, self.layout().body.width, self.config.tab_width);
        self.mode = self.start_mode();
        self.status = StatusModel {
            words: self.editor.word_count(),
            ..StatusModel::default()
        };
        if self.large {
            self.status
                .info(t("msg-large-file"), Instant::now(), INFO_TTL);
        }
        self.viewport = Viewport {
            typewriter: self.config.typewriter,
            scrolloff: self.config.scrolloff,
            ..Viewport::default()
        };
        self.settings = None;
        self.help = None;
        self.preview = None;
        self.find = Find::default();
        self.drag = None;
        self.screen = None;
        self.last_edit = None;
        self.quit_armed = false;
        self.sync_cursor_style();
        self.needs_redraw = true;
    }

    /// The mode a document starts in: Normal with vim keys on, as in vim, even for an empty
    /// document; Insert otherwise.
    fn start_mode(&self) -> Mode {
        if self.keymap.vim {
            Mode::Normal(NormalState::default())
        } else {
            Mode::Insert
        }
    }

    /// Shows the key hint in the right part of the status bar for 5 s after startup.
    pub fn show_startup_hint(&mut self, now: Instant) {
        self.status.hint_until = Some(now + HINT_TTL);
    }

    /// A vim Visual selection is inclusive: both the anchor and the character under the cursor are selected. The editing core only knows half-open ranges,
    /// so the App layer converts here and the core stays unaware of Mode.
    fn visual_range(&self) -> Option<Range<usize>> {
        if self.editor.focus != crate::editor::Focus::Body {
            return None;
        }
        let c = self.editor.cursor;
        let anchor = c.anchor?;
        let (lo, hi) = (anchor.min(c.head), anchor.max(c.head));
        Some(lo..Cursor::next(self.editor.doc().body(), hi).max(lo))
    }

    /// Whether the body cursor sits at the end of its logical line (always, on an empty line).
    fn at_line_end(&self) -> bool {
        let rope = self.editor.doc().body();
        let head = self.editor.cursor.head;
        let line = rope.char_to_line(head);
        self.editor.focus == Focus::Body
            && head == rope.line_to_char(line) + line_text(rope, line).chars().count()
    }

    /// Selection to render: the inclusive range in vim Visual mode, the editing core's selection otherwise.
    pub(crate) fn visible_selection(&self) -> Option<Range<usize>> {
        match self.mode {
            Mode::Normal(s) if s.visual => self.visual_range(),
            _ => self.editor.selection(),
        }
    }

    /// Config file warning: a status bar error message that stays until the first key press.
    pub fn show_startup_warning(&mut self, text: String) {
        self.status.error(text);
    }

    /// Mode indicator and its style (`theme::mode`).
    pub(crate) fn mode_indicator(&self) -> Option<(&'static str, ratatui::style::Style)> {
        self.mode_label()
            .map(|label| (label, view::theme::mode(self.mode)))
    }

    /// Mode indicator at the start of the status bar, shown only when vim is on.
    pub(crate) fn mode_label(&self) -> Option<&'static str> {
        self.keymap.vim.then_some(match self.mode {
            Mode::Insert => "INS",
            Mode::Normal(s) if s.visual => "VIS",
            Mode::Normal(_) => "NOR",
        })
    }

    /// Placeholder for an Unbound title: the file name without extension, or `Untitled`.
    pub(crate) fn placeholder(&self) -> String {
        self.editor
            .doc()
            .meta
            .path
            .as_deref()
            .and_then(Path::file_stem)
            .map_or_else(
                || t("status-untitled").to_owned(),
                |s| s.to_string_lossy().into_owned(),
            )
    }

    pub fn handle(&mut self, ev: Event) {
        self.handle_at(ev, Instant::now());
    }

    pub fn handle_at(&mut self, ev: Event, now: Instant) {
        self.handle_event(ev, now);
        self.clamp_normal_cursor();
        // Mode switches, panels opening or closing and config changes can all change the cursor shape
        self.sync_cursor_style();
    }

    fn handle_event(&mut self, ev: Event, now: Instant) {
        match ev {
            Event::Resize(w, h) => {
                // Multiple Resize events in one batch only record the size; relayout happens once at the next draw
                self.area = Rect::new(0, 0, w, h);
                self.needs_redraw = true;
                return;
            }
            Event::FocusLost => {
                if self.editor.is_dirty() {
                    self.autosave_now();
                }
                return;
            }
            Event::Mouse(m) => {
                if self.preview.is_some() {
                    self.preview_wheel(m.kind);
                    return;
                }
                // Panels don't hit-test clicks
                if self.config.mouse && self.settings.is_none() && self.help.is_none() {
                    self.on_mouse(m, now);
                }
                return;
            }
            _ => {}
        }
        // At most one input-grabbing overlay is open at a time: while the prompt is open, Ctrl+P / Ctrl+G go to PromptInput,
        // and while a panel is open, the other panel's shortcut and Ctrl+S are swallowed
        debug_assert!(
            [
                self.settings.is_some(),
                self.help.is_some(),
                self.preview.is_some(),
                self.status.prompt.is_some(),
                self.find.bar.is_some()
            ]
            .iter()
            .filter(|&&open| open)
            .count()
                <= 1
        );
        if self.help.is_some() {
            if let Event::Key(key) = ev {
                self.help_key(key, now);
            }
            return;
        }
        if self.preview.is_some() {
            if let Event::Key(key) = ev {
                self.preview_key(key, now);
            }
            return;
        }
        if self.settings.is_some() {
            // The panel swallows every key without going through Keymap, and mode stays as is; pastes are dropped
            if let Event::Key(key) = ev {
                self.settings_key(key, now);
            }
            return;
        }
        #[cfg(debug_assertions)]
        if let Event::Key(key) = &ev
            && key.code == KeyCode::F(12)
            && std::env::var_os("MUSTTY_DEBUG_PANIC").is_some_and(|v| v == "1")
        {
            panic!("MUSTTY_DEBUG_PANIC: F12");
        }
        let prompt_active = self.status.prompt.is_some() || self.find.bar.is_some();
        let before = matches!(self.mode, Mode::Normal(_));
        let was_visual = matches!(self.mode, Mode::Normal(s) if s.visual);
        let action = self.keymap.map_event(&ev, &mut self.mode, prompt_active);
        let after = matches!(self.mode, Mode::Normal(_));
        let is_visual = matches!(self.mode, Mode::Normal(s) if s.visual);
        let left_visual = was_visual && !is_visual;
        if before != after || self.mode_label().is_some() {
            self.needs_redraw = true;
        }
        // Entering Visual mode: the selection starts at the character under the cursor
        if is_visual && !was_visual {
            let head = self.editor.cursor.head;
            self.edit(&Action::MoveTo(Target::Body(head), true), now);
        }
        // d / x / y / p in Visual mode: first turn the selection into the inclusive range (including the character under the cursor), then hand it to the editing core
        if was_visual
            && matches!(
                action,
                Some(Action::Cut | Action::Copy | Action::PasteRegister)
            )
            && let Some(range) = self.visual_range()
        {
            self.edit(&Action::MoveTo(Target::Body(range.end), false), now);
            self.edit(&Action::MoveTo(Target::Body(range.start), true), now);
        }
        // `a` (the only Normal → Insert key that moves right) inserts after the character under the
        // cursor; an empty line has none, so it stays instead of crossing to the next line
        let action = action.filter(|a| {
            !(before && !after && *a == Action::Move(Motion::Right, false) && self.at_line_end())
        });
        let history = matches!(action, Some(Action::Undo | Action::Redo));
        if let Some(action) = action {
            self.dispatch(action, now);
        }
        // Outside Visual mode vim keeps no selection, so drop the anchor itself, not just a non-empty
        // selection: when leaving Visual mode (after d / y / p, including an inclusive range that
        // collapsed at the end of the document, or Esc / v / i), and after u / Ctrl+R in Normal mode,
        // which would otherwise restore the selection a Visual d had cut. Set directly so it also
        // holds when the window is too small for edit() to run.
        let normal = matches!(self.mode, Mode::Normal(s) if !s.visual);
        if left_visual || (history && normal) {
            self.editor.cursor.anchor = None;
        }
    }

    fn dispatch(&mut self, action: Action, now: Instant) {
        self.needs_redraw = true;
        self.status.on_input();
        // Find highlighting lasts while the bar is open and after a jump; anything else (but the
        // wheel) hides it
        if self.find.bar.is_none()
            && !matches!(
                action,
                Action::FindNext | Action::FindPrev | Action::ScrollView(_)
            )
        {
            self.find.hide();
        }
        let armed = std::mem::take(&mut self.quit_armed);
        let revision = self.editor.doc().revision();
        match action {
            Action::Quit => {
                // Like the help panel: close the bar first, or the unsaved-changes notice
                // would be hidden behind it
                self.close_find();
                self.quit(armed);
            }
            Action::Cancel if self.find.bar.is_some() => self.close_find(),
            Action::Cancel if self.status.prompt.is_some() => self.status.prompt = None,
            Action::Save => match self.editor.doc().meta.path.clone() {
                Some(path) => {
                    self.save(path, false);
                }
                None => {
                    // The first save offers the H1 title as the file name; after that the two
                    // don't follow each other
                    let stem = file::title_stem(self.editor.doc().title_text());
                    let name = self.docs.free_name(&self.save_dir, &stem);
                    self.status.prompt = Some(Prompt::save_as(name));
                }
            },
            Action::PromptInput(key) if self.find.bar.is_some() => self.find_key(key, now),
            Action::PromptInput(key) => self.prompt_input(key),
            Action::OpenFind => self.open_find(),
            Action::FindNext => self.find_step(true, now),
            Action::FindPrev => self.find_step(false, now),
            Action::ScrollView(delta) => self.scroll_view(delta, now),
            Action::ToggleTypewriter => {
                let on = !self.config.typewriter;
                self.apply_config_at(
                    &Config {
                        typewriter: on,
                        ..self.config.clone()
                    },
                    now,
                );
                let msg = t_args("msg-typewriter", &[("state", on_off(on))]);
                self.status.info(msg, now, TOGGLE_TTL);
            }
            Action::ToggleFocusMode => {
                let on = !self.config.focus_mode;
                self.apply_config_at(
                    &Config {
                        focus_mode: on,
                        ..self.config.clone()
                    },
                    now,
                );
                let msg = t_args("msg-focus", &[("state", on_off(on))]);
                self.status.info(msg, now, TOGGLE_TTL);
            }
            Action::OpenSettings => self.settings = Some(Settings::open(&self.config)),
            Action::OpenHelp => self.help = Some(Help::default()),
            Action::OpenPreview => {
                let doc = self.editor.doc();
                self.preview = Some(Preview::open(
                    &doc.body().to_string(),
                    self.layout().body.width,
                    &self.config,
                    self.viewport.top.line,
                ));
            }
            Action::OpenLink => self.open_link(),
            Action::Paste(s) if self.find.bar.is_some() => {
                self.find.paste(&s);
                self.find_preview(now);
            }
            Action::Paste(s) => match &mut self.status.prompt {
                Some(prompt) => prompt.paste(&s),
                None => self.edit(&Action::Paste(s), now),
            },
            action => self.edit(&action, now),
        }
        if self.editor.doc().revision() != revision {
            self.last_edit = Some(now);
        }
    }

    /// Lines of the help panel (they depend on whether vim is on).
    pub(crate) fn help_lines(&self) -> Vec<help::Line> {
        help::lines(self.config.vim)
    }

    fn help_key(&mut self, key: KeyEvent, now: Instant) {
        let total = self.help_lines().len();
        let visible = self.layout().body.height.max(1) as usize;
        let Some(panel) = &mut self.help else {
            return;
        };
        match panel.handle_key(&key, self.config.vim, total, visible) {
            help::Outcome::Ignored => {}
            help::Outcome::Scrolled => self.needs_redraw = true,
            help::Outcome::Close => {
                self.help = None;
                self.needs_redraw = true;
            }
            help::Outcome::Quit => {
                self.help = None;
                self.dispatch(Action::Quit, now);
            }
        }
    }

    fn preview_key(&mut self, key: KeyEvent, now: Instant) {
        let visible = self.layout().body.height.max(1) as usize;
        let Some(preview) = &mut self.preview else {
            return;
        };
        match preview.handle_key(&key, visible) {
            help::Outcome::Ignored => {}
            help::Outcome::Scrolled => self.needs_redraw = true,
            help::Outcome::Close => {
                self.preview = None;
                self.needs_redraw = true;
            }
            help::Outcome::Quit => {
                self.preview = None;
                self.dispatch(Action::Quit, now);
            }
        }
    }

    /// The wheel scrolls the preview; it has nothing to click.
    fn preview_wheel(&mut self, kind: MouseEventKind) {
        let visible = self.layout().body.height.max(1) as usize;
        let delta = match kind {
            MouseEventKind::ScrollUp => -WHEEL_ROWS,
            MouseEventKind::ScrollDown => WHEEL_ROWS,
            _ => return,
        };
        if let Some(preview) = &mut self.preview
            && preview.scroll_by(delta as isize, visible)
        {
            self.needs_redraw = true;
        }
    }

    fn settings_key(&mut self, key: KeyEvent, now: Instant) {
        let Some(settings) = &mut self.settings else {
            return;
        };
        let outcome = settings.handle_key(&key, &self.config);
        if outcome != Outcome::Ignored {
            self.needs_redraw = true;
            self.status.on_input();
        }
        match outcome {
            Outcome::Ignored | Outcome::Moved => {}
            Outcome::Changed(config) => self.apply_config_at(&config, now),
            Outcome::Save => {
                if let Some(settings) = self.settings.take() {
                    self.write_settings(&settings.snapshot);
                }
            }
            Outcome::Cancel => self.close_settings(now),
            Outcome::Quit => {
                self.close_settings(now);
                self.dispatch(Action::Quit, now);
            }
        }
    }

    /// Esc: restore the snapshot taken when the panel opened and close it, without writing the file.
    fn close_settings(&mut self, now: Instant) {
        if let Some(settings) = self.settings.take() {
            self.apply_config_at(&settings.snapshot, now);
        }
    }

    /// Enter: write only the keys that differ from the snapshot. On failure the changes still apply for this session.
    fn write_settings(&mut self, snapshot: &Config) {
        let Some(store) = self.config_store.as_deref_mut() else {
            return;
        };
        match config::write_back(store, snapshot, &self.config) {
            Ok(()) => {}
            Err(config::WriteBackError::Syntax) => {
                self.status.error(t("settings-syntax-error"));
            }
            Err(config::WriteBackError::Io(e)) => {
                self.status.error(t_args(
                    "settings-write-failed",
                    &[("error", &e.to_string())],
                ));
            }
        }
    }

    /// Takes the pending mouse capture toggle.
    pub fn take_mouse_capture(&mut self) -> Option<bool> {
        self.mouse_capture.take()
    }

    fn quit(&mut self, armed: bool) {
        if !self.caps.can_quit {
            return;
        }
        if armed || !self.editor.is_dirty() || (self.can_autosave() && self.autosave_now()) {
            self.should_quit = true;
        } else {
            self.quit_armed = true;
            self.status.error(t("msg-quit-unsaved"));
        }
    }

    fn edit(&mut self, action: &Action, now: Instant) {
        let layout = self.layout();
        if layout.too_small {
            return;
        }
        self.sync_body(layout.body);
        let page = (layout.body.height as isize - 2).max(1);
        let effect = self.editor.apply(action, page, now);
        let (doc, wrap, _) = self.editor.view();
        match action {
            Action::Move(Motion::PageUp, _) => self.viewport.scroll(-page, wrap, doc.body()),
            Action::Move(Motion::PageDown, _) => self.viewport.scroll(page, wrap, doc.body()),
            _ => {}
        }
        self.sync_body(layout.body);
        if let Effect::Copied(text) = effect {
            self.copy_to_clipboard(&text, now);
        }
    }

    /// Asks the host to open the link under the body cursor. Not on a link: nothing happens. On
    /// one that isn't a web address, the status bar says so.
    fn open_link(&mut self) {
        if self.editor.focus != Focus::Body {
            return;
        }
        let head = self.editor.cursor.head;
        let (doc, _, highlight) = self.editor.view();
        let rope = doc.body();
        let line = rope.char_to_line(head);
        let ranges = highlight.ranges(rope, line);
        let at = head - rope.line_to_char(line);
        let Some(target) = markdown::url_at(&line_text(rope, line), ranges, at) else {
            return;
        };
        match host::web_url(&target) {
            Some(url) => self.output.push(HostOp::OpenUrl(url)),
            None => self.open_url_failed(&target),
        }
    }

    /// The host couldn't open `url` (or it wasn't a web address): show it, so it can still be
    /// copied by hand. Stays until the next key.
    pub fn open_url_failed(&mut self, url: &str) {
        self.status
            .error(t_args("msg-open-link-failed", &[("url", url)]));
        self.needs_redraw = true;
    }

    /// The Editor has already filled the internal register; this also writes the system clipboard via OSC 52, which works through SSH / tmux.
    fn copy_to_clipboard(&mut self, text: &str, now: Instant) {
        if self.caps.clipboard {
            self.output.push(HostOp::Clipboard(text.to_owned()));
        } else if !std::mem::replace(&mut self.osc52_warned, true) {
            self.status.info(t("msg-osc52-unsupported"), now, INFO_TTL);
        }
    }

    /// The window title (including the unsaved mark) when it changed; checked once per event loop iteration, None when unchanged.
    fn take_title(&mut self) -> Option<String> {
        let doc = self.editor.doc();
        // The unsaved mark shares its source with the status bar's SaveMark: both read Editor::is_dirty() directly.
        // Dedup compares the final string, so a change in save state alone is pushed even when the title text is the same
        let title =
            StatusModel::window_title(&doc.title, doc.meta.path.as_deref(), self.editor.is_dirty());
        self.window_title.update(&title).map(|_| title)
    }

    /// Returns the OSC 2 sequence to write when the window title changed (see `take_title`).
    pub fn take_window_title(&mut self) -> Option<String> {
        self.take_title().map(|t| HostOp::Title(t).to_ansi())
    }

    /// Takes the control sequences waiting to be written to the terminal (OSC 52, cursor shape).
    pub fn take_terminal_output(&mut self) -> Vec<String> {
        std::mem::take(&mut self.output)
            .iter()
            .map(HostOp::to_ansi)
            .collect()
    }

    /// Everything waiting for the host, in the order a terminal applies it: mouse capture, then the
    /// clipboard and cursor shapes as they were pushed, then the window title.
    pub fn take_ops(&mut self) -> Vec<HostOp> {
        let mut ops: Vec<HostOp> = self
            .take_mouse_capture()
            .map(HostOp::MouseCapture)
            .into_iter()
            .collect();
        ops.append(&mut self.output);
        ops.extend(self.take_title().map(HostOp::Title));
        ops
    }

    /// One turn of the event loop: handles a batch of events, then whatever is due at `now`.
    /// `batch` may be empty, which only checks the timers (and is how a host starts).
    pub fn pump(&mut self, batch: Vec<Event>, now: Instant) -> Pump {
        for ev in batch {
            self.handle_at(ev, now);
        }
        self.tick(now);
        Pump {
            ops: self.take_ops(),
            redraw: self.needs_redraw,
            next: self.next_deadline(),
        }
    }

    fn prompt_input(&mut self, key: KeyEvent) {
        let Some(prompt) = &mut self.status.prompt else {
            return;
        };
        if !prompt.edit(key) || prompt.line.text.is_empty() {
            return;
        }
        // Relative to save_dir (the cwd at startup), with no ~ expansion; absolute paths are used as is
        let path = self.save_dir.join(&prompt.line.text);
        if self.docs.exists(&path) && !prompt.confirm_overwrite {
            prompt.confirm_overwrite = true;
            return;
        }
        self.status.prompt = None;
        self.save(path, false);
    }

    /// Opens the find bar, remembering where it was opened. Ignored when the bar couldn't be seen
    /// (window too small, or no status line).
    fn open_find(&mut self) {
        let layout = self.layout();
        if layout.too_small || layout.status.is_none() {
            return;
        }
        self.find.open(Origin {
            cursor: self.editor.cursor,
            focus: self.editor.focus,
            title_cursor: self.editor.title_cursor,
            top: self.viewport.top,
        });
    }

    /// One key in the find bar.
    fn find_key(&mut self, key: KeyEvent, now: Instant) {
        match self.find.key(key) {
            find::Outcome::Ignored => {}
            find::Outcome::Next => self.find_step(true, now),
            find::Outcome::Prev => self.find_step(false, now),
            find::Outcome::Edited => self.find_preview(now),
            find::Outcome::Accept => {
                if self.current_match().is_some() {
                    self.find.accept();
                }
            }
            find::Outcome::Cancel => self.close_find(),
        }
    }

    /// The query changed: search again and preview the first match from where find was opened,
    /// or go back there when nothing matches.
    fn find_preview(&mut self, now: Instant) {
        let Some(bar) = &self.find.bar else {
            return;
        };
        let origin = bar.origin;
        self.find
            .sync(self.editor.doc().body(), self.editor.doc().revision());
        match self.find.first_from(origin.pos()) {
            Some(at) => self.find_jump(at, now),
            None => self.restore(origin),
        }
    }

    /// Next / previous match, wrapping at both ends. From the title, next is the first match and
    /// previous the last. With the bar closed it uses the accepted query and reports the result
    /// in the status bar (`Match 3/12` doubles as the wrap notice).
    fn find_step(&mut self, forward: bool, now: Instant) {
        let open = self.find.bar.is_some();
        if !open && self.find.query().is_empty() {
            return;
        }
        self.find
            .sync(self.editor.doc().body(), self.editor.doc().revision());
        let target = match (self.editor.focus, forward) {
            (Focus::Title, true) => self.find.first_from(0),
            (Focus::Title, false) => self.find.prev(0),
            (Focus::Body, true) => self.find.next(self.editor.cursor.head),
            (Focus::Body, false) => self.find.prev(self.editor.cursor.head),
        };
        let Some(at) = target else {
            if !open {
                let msg = t_args("msg-find-none", &[("query", self.find.query())]);
                self.status.info(msg, now, TOGGLE_TTL);
            }
            return;
        };
        self.find.show();
        self.find_jump(at, now);
        if !open && let Some(n) = self.current_match() {
            let (n, total) = (n.to_string(), self.find.len().to_string());
            let msg = t_args("msg-find-position", &[("n", &n), ("total", &total)]);
            self.status.info(msg, now, TOGGLE_TTL);
        }
    }

    /// The 1-based number of the match the body cursor is on.
    pub(crate) fn current_match(&self) -> Option<usize> {
        (self.editor.focus == Focus::Body)
            .then(|| self.find.position(self.editor.cursor.head))
            .flatten()
    }

    /// Moves the cursor to the match starting at `at`. In vim Visual mode the jump extends the
    /// selection, like every other motion there. Off-screen matches are centered.
    fn find_jump(&mut self, at: usize, now: Instant) {
        let layout = self.layout();
        if layout.too_small {
            return;
        }
        self.sync_body(layout.body);
        let extend = matches!(self.mode, Mode::Normal(s) if s.visual);
        self.editor
            .apply(&Action::MoveTo(Target::Body(at), extend), 1, now);
        let cursor = self.editor.cursor;
        let (doc, wrap, _) = self.editor.view();
        let pos = cursor.visual(doc.body(), wrap);
        self.viewport
            .reveal(pos, layout.body.height, wrap, doc.body());
        self.sync_body(layout.body);
    }

    /// Esc (or Ctrl+F) in the find bar: close it and put the cursor, focus, title cursor and
    /// viewport back where find was opened.
    fn close_find(&mut self) {
        if let Some(origin) = self.find.cancel() {
            self.restore(origin);
        }
    }

    fn restore(&mut self, origin: Origin) {
        self.editor.cursor = origin.cursor;
        self.editor.focus = origin.focus;
        self.editor.title_cursor = origin.title_cursor;
        self.viewport.top = origin.top;
        let layout = self.layout();
        if !layout.too_small {
            self.sync_body(layout.body);
        }
    }

    fn can_autosave(&self) -> bool {
        self.config.autosave
            && self.editor.doc().meta.path.is_some()
            && !self.status.externally_modified
    }

    /// Autosaves immediately (checking for external modification); returns whether it succeeded.
    fn autosave_now(&mut self) -> bool {
        self.last_edit = None;
        match self.editor.doc().meta.path.clone() {
            Some(path) if self.can_autosave() => self.save(path, true),
            _ => false,
        }
    }

    fn save(&mut self, path: PathBuf, auto: bool) -> bool {
        self.needs_redraw = true;
        match self.docs.save(self.editor.doc(), &path, auto) {
            Ok(mtime) => {
                self.editor.mark_saved(path, mtime);
                // The mark after the file name shows the save state, so no "Saved" message is shown
                self.status.externally_modified = false;
                if self.large {
                    self.status.words = self.editor.word_count();
                }
                true
            }
            Err(IoError::ExternallyModified) => {
                self.status.externally_modified = true;
                false
            }
            Err(e) => {
                self.status
                    .error(t_args("msg-save-failed", &[("error", &e.to_string())]));
                false
            }
        }
    }

    fn autosave_deadline(&self) -> Option<Instant> {
        self.last_edit
            .filter(|_| self.can_autosave() && self.editor.is_dirty())
            .map(|t| t + self.config.autosave_idle)
    }

    /// When to wake up next: the earliest of the autosave, message expiry, hint and drag deadlines.
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.autosave_deadline(),
            self.status.expiry(),
            self.status.hint_until,
            self.drag.and_then(|d| d.deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Handles autosaves and messages that are due.
    pub fn tick(&mut self, now: Instant) {
        if self.autosave_deadline().is_some_and(|d| now >= d) {
            self.autosave_now();
        }
        if self.status.expire(now) {
            self.needs_redraw = true;
        }
        self.drag_autoscroll(now);
        if self.status.hint_until.is_some_and(|t| now >= t) {
            self.status.hint_until = None;
            self.needs_redraw = true;
        }
    }

    /// Mouse: `view::mouse::map_mouse` turns events into Actions, which share the keyboard's editing path.
    fn on_mouse(&mut self, m: MouseEvent, now: Instant) {
        if self.status.prompt.is_some() || self.find.bar.is_some() {
            return;
        }
        // Use only the map from the last rendered frame; ignore the event if nothing has rendered yet (or the window is too small)
        let Some(map) = self.screen else { return };
        let title = self.editor.doc().title_text().to_owned();
        let (doc, wrap, _) = self.editor.view();
        let action = map_mouse(&m, &map, wrap, doc.body(), &title, &mut self.drag, now);
        if let Some(action) = action {
            self.mouse_action(action, now);
        }
    }

    fn mouse_action(&mut self, action: Action, now: Instant) {
        // Dragging a selection in vim Normal mode also enters Visual mode, so d / y work right after
        if let (Action::MoveTo(_, true), Mode::Normal(state)) = (&action, &mut self.mode) {
            state.visual = true;
        }
        self.dispatch(action, now);
        // Moving the cursor may scroll the viewport; later mouse events in the same batch must map against the new viewport
        if let Some(map) = &mut self.screen {
            map.follow(&self.viewport);
        }
    }

    /// Wheel: moves only the viewport. If the cursor leaves the scrolloff band, pull it back to the edge of the visible area (keeping preferred_col).
    /// The cursor must stay on screen so the IME candidate window has something to anchor to.
    fn scroll_view(&mut self, delta: i32, now: Instant) {
        let layout = self.layout();
        if layout.too_small {
            return;
        }
        let body = layout.body;
        let h = body.height as isize;
        let so = self.viewport.margin(body.height) as isize;
        let cursor = self.editor.cursor;
        let (doc, wrap, _) = self.editor.view();
        self.viewport.scroll(delta as isize, wrap, doc.body());
        let top = (self.viewport.top.line, self.viewport.top.row);
        let pos = cursor.visual(doc.body(), wrap);
        let d = self.viewport.top_padding as isize
            + wrap.rows_between(doc.body(), top, (pos.line, pos.row));
        let pull = if d < so {
            Some((Motion::PageDown, so - d))
        } else if d > h - 1 - so {
            Some((Motion::PageUp, d - (h - 1 - so)))
        } else {
            None
        };
        if let Some((motion, rows)) = pull {
            self.editor.apply(&Action::Move(motion, false), rows, now);
        }
        self.sync_body(body);
        self.needs_redraw = true;
    }

    /// Dragging past the top or bottom of the body and holding still scrolls one row every 50 ms; the cursor follows to the new edge row.
    fn drag_autoscroll(&mut self, now: Instant) {
        let (Some(state), Some(mut map)) = (self.drag, self.screen) else {
            return;
        };
        if state.deadline.is_none_or(|d| now < d) {
            return;
        }
        let Some(delta) = map.drag_overflow(state.last) else {
            return;
        };
        let (doc, wrap, _) = self.editor.view();
        self.viewport.scroll(delta, wrap, doc.body());
        map.follow(&self.viewport);
        let at = map.drag_char(state.last, wrap, doc.body());
        self.drag = Some(DragState {
            deadline: Some(now + DRAG_SCROLL_INTERVAL),
            ..state
        });
        self.mouse_action(Action::MoveTo(Target::Body(at), true), now);
    }

    /// Called before drawing: fits the wrap width and viewport to the current body area, keeps the cursor visible and refreshes the word count.
    pub(crate) fn sync_body(&mut self, body: Rect) {
        let cursor = self.editor.cursor;
        let (doc, wrap, _) = self.editor.view();
        let rope = doc.body();
        if wrap.width() != body.width {
            self.viewport.rewrap(body.width, wrap, rope);
        }
        let pos = cursor.visual(rope, wrap);
        self.viewport.follow(pos, body.height, wrap, rope);
        if !self.large {
            self.status.words = self.editor.word_count();
        }
    }
}

fn on_off(on: bool) -> &'static str {
    if on { t("msg-on") } else { t("msg-off") }
}

/// Windows never produces `Event::Paste`, so merge a run of at least `PASTE_MIN_CHARS` typed characters in one batch into a single paste.
pub fn coalesce_paste(events: Vec<Event>) -> Vec<Event> {
    let mut out = Vec::with_capacity(events.len());
    let mut run = String::new();
    let mut run_events = Vec::new();
    let flush = |out: &mut Vec<Event>, run: &mut String, run_events: &mut Vec<Event>| {
        if run.chars().count() >= PASTE_MIN_CHARS {
            out.push(Event::Paste(std::mem::take(run)));
            run_events.clear();
        } else {
            run.clear();
            out.append(run_events);
        }
    };
    for ev in events {
        match &ev {
            Event::Key(k) if k.kind == KeyEventKind::Release => run_events.push(ev),
            Event::Key(k) if typed_char(k).is_some() => {
                run.push(typed_char(k).unwrap());
                run_events.push(ev);
            }
            _ => {
                flush(&mut out, &mut run, &mut run_events);
                out.push(ev);
            }
        }
    }
    flush(&mut out, &mut run, &mut run_events);
    out
}

/// Characters the terminal sends key by key during a paste (including Enter).
fn typed_char(k: &KeyEvent) -> Option<char> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let altgr = ctrl && k.modifiers.contains(KeyModifiers::ALT);
    match k.code {
        KeyCode::Char(c) if !ctrl || altgr => Some(c),
        KeyCode::Enter => Some('\n'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::document::{LineEnding, lf_meta};
    use crate::input::{KeyEventState, MouseButton, MouseEventKind};
    use crate::io::file;

    fn press(c: KeyCode) -> Event {
        Event::Key(KeyEvent::new(c, KeyModifiers::NONE))
    }

    fn release(c: KeyCode) -> Event {
        Event::Key(KeyEvent::new_with_kind_and_state(
            c,
            KeyModifiers::NONE,
            KeyEventKind::Release,
            KeyEventState::NONE,
        ))
    }

    #[test]
    fn open_document_starts_fresh() {
        let doc = Document::parse("# One\n\nfirst\n", lf_meta(Some("a.md")));
        let mut app = App::new(doc, Size::new(80, 24), false);
        app.handle(press(KeyCode::Char('x')));
        app.handle(Event::Key(KeyEvent::new(
            KeyCode::Right,
            KeyModifiers::SHIFT,
        )));
        assert!(app.editor.selection().is_some());

        // A CRLF file, decoded the way a real open does: normalized to \n, CRLF remembered for saving
        let bytes = b"# Two\r\n\r\nsecond\r\n";
        app.open_document(file::decode(bytes, Some("b.md".into())).unwrap());
        assert_eq!(app.document().meta.line_ending, LineEnding::CrLf);
        assert_eq!(app.document().serialize().as_bytes(), bytes);
        assert_eq!(app.editor.cursor, Cursor::default());
        assert!(!app.editor.is_dirty());
        assert_eq!(app.status.words, app.editor.word_count());
        // The old document's history is gone: undo has nothing to take back
        app.handle(Event::Key(KeyEvent::new(
            KeyCode::Char('z'),
            KeyModifiers::CONTROL,
        )));
        assert_eq!(app.document().serialize().as_bytes(), bytes);
    }

    #[test]
    fn autosave_after_idle_and_external_modification() {
        use std::fs;
        use std::time::SystemTime;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "v1").unwrap();
        let doc = file::load(&path).unwrap();
        let mut app = App::new(doc, Size::new(80, 24), true);
        let t0 = Instant::now();
        app.handle_at(press(KeyCode::Char('x')), t0);
        assert_eq!(app.next_deadline(), Some(t0 + AUTOSAVE_IDLE));
        app.tick(t0 + Duration::from_millis(1999));
        assert_eq!(fs::read_to_string(&path).unwrap(), "v1");
        app.tick(t0 + AUTOSAVE_IDLE);
        assert_eq!(fs::read_to_string(&path).unwrap(), "xv1");
        assert!(!app.editor.is_dirty());
        // A successful save shows no message, so there is no timer to wake up for
        assert_eq!(
            (app.status.message.clone(), app.next_deadline()),
            (None, None)
        );

        // After an external modification: skip the autosave, keep the warning visible and schedule no further autosave
        fs::write(&path, "external").unwrap();
        let later = SystemTime::now() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let t1 = t0 + Duration::from_secs(10);
        app.handle_at(press(KeyCode::Char('y')), t1);
        app.tick(t1 + AUTOSAVE_IDLE);
        assert_eq!(fs::read_to_string(&path).unwrap(), "external");
        assert!(app.status.externally_modified);
        app.tick(t1 + Duration::from_secs(60));
        assert_eq!(app.next_deadline(), None);
        // Quitting needs confirmation; Ctrl+S forces an overwrite
        let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        app.handle_at(ctrl('q'), t1);
        assert!(!app.should_quit);
        app.handle_at(ctrl('s'), t1);
        assert_eq!(fs::read_to_string(&path).unwrap(), "xyv1");
        assert!(!app.status.externally_modified);
    }

    #[test]
    fn untitled_and_no_autosave_never_autosave() {
        let t0 = Instant::now();
        let untitled = Document::parse("", lf_meta(None));
        let mut app = App::new(untitled, Size::new(80, 24), true);
        app.handle_at(press(KeyCode::Char('x')), t0);
        assert_eq!(app.next_deadline(), None);

        let dir = tempfile::tempdir().unwrap();
        let doc = file::load(&dir.path().join("n.md")).unwrap();
        let mut app = App::new(doc, Size::new(80, 24), false);
        app.handle_at(press(KeyCode::Char('x')), t0);
        app.handle_at(Event::FocusLost, t0);
        assert_eq!(app.next_deadline(), None);
        assert!(!dir.path().join("n.md").exists());
    }

    #[test]
    fn tab_key_follows_configured_tab_width() {
        let doc = Document::parse("# T\n\nx", lf_meta(None));
        let config = Config {
            tab_width: 2,
            autosave: false,
            ..Config::default()
        };
        let mut app = App::with_config(doc, Size::new(80, 24), &config);
        app.handle(press(KeyCode::Tab));
        assert_eq!(body(&app), "  x", "tab_width = 2 inserts two spaces");
        app.apply_config(&Config {
            tab_width: 8,
            ..app.config.clone()
        });
        app.handle(press(KeyCode::Tab));
        assert_eq!(body(&app), format!("{}x", " ".repeat(10)));
        // ↑ moves into the title, Tab returns to the start of the body and leaves the title alone; Shift+Tab does nothing
        app.handle(press(KeyCode::Up));
        app.handle(press(KeyCode::Up));
        app.handle(Event::Key(KeyEvent::new(
            KeyCode::BackTab,
            KeyModifiers::SHIFT,
        )));
        app.handle(press(KeyCode::Tab));
        assert_eq!(app.editor.doc().title_text(), "T");
        assert_eq!(app.editor.focus, crate::editor::Focus::Body);
        assert_eq!(app.editor.cursor.head, 0);
        assert_eq!(body(&app), format!("{}x", " ".repeat(10)));
    }

    fn key_with(code: KeyCode, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, mods))
    }

    #[test]
    fn list_keys_flow() {
        let doc = Document::parse("", lf_meta(None));
        let config = Config {
            autosave: false,
            ..Config::default()
        };
        let mut app = App::with_config(doc, Size::new(80, 24), &config);
        let shift_tab = || key_with(KeyCode::BackTab, KeyModifiers::SHIFT);
        let cursor = |app: &App| {
            let mut s = body(app);
            let b = s
                .char_indices()
                .nth(app.editor.cursor.head)
                .map_or(s.len(), |(b, _)| b);
            s.insert(b, '|');
            s
        };
        typed(&mut app, "1. a");
        app.handle(press(KeyCode::Enter));
        typed(&mut app, "b");
        app.handle(press(KeyCode::Enter));
        assert_eq!(cursor(&app), "1. a\n2. b\n3. |");
        app.handle(press(KeyCode::Tab));
        typed(&mut app, "x");
        app.handle(press(KeyCode::Enter));
        assert_eq!(cursor(&app), "1. a\n2. b\n    1. x\n    2. |");
        // Enter on the empty nested item moves it back out, continuing the outer count
        app.handle(press(KeyCode::Enter));
        assert_eq!(cursor(&app), "1. a\n2. b\n    1. x\n3. |");
        // Shift+Tab at the top level does nothing; Tab and Shift+Tab move it in and out
        app.handle(shift_tab());
        assert_eq!(cursor(&app), "1. a\n2. b\n    1. x\n3. |");
        app.handle(press(KeyCode::Tab));
        assert_eq!(cursor(&app), "1. a\n2. b\n    1. x\n    2. |");
        app.handle(key_with(KeyCode::Tab, KeyModifiers::SHIFT));
        assert_eq!(cursor(&app), "1. a\n2. b\n    1. x\n3. |");
        // Backspace at the start of the text drops the marker, then joins lines as usual
        app.handle(press(KeyCode::Backspace));
        assert_eq!(cursor(&app), "1. a\n2. b\n    1. x\n|");
        app.handle(press(KeyCode::Backspace));
        assert_eq!(cursor(&app), "1. a\n2. b\n    1. x|");
        // Each key was one undo step
        let undo = || key_with(KeyCode::Char('z'), KeyModifiers::CONTROL);
        for want in [
            "1. a\n2. b\n    1. x\n|",
            "1. a\n2. b\n    1. x\n3. |",
            "1. a\n2. b\n    1. x\n    2. |",
            "1. a\n2. b\n    1. x\n3. |",
            "1. a\n2. b\n    1. x\n    2. |",
        ] {
            app.handle(undo());
            assert_eq!(cursor(&app), want);
        }
    }

    fn vim_app(text: &str) -> App {
        let doc = Document::parse(text, lf_meta(None));
        let config = Config {
            vim: true,
            autosave: false,
            ..Config::default()
        };
        App::with_config(doc, Size::new(80, 24), &config)
    }

    fn typed(app: &mut App, keys: &str) {
        for c in keys.chars() {
            let code = if c == '\x1b' {
                KeyCode::Esc
            } else {
                KeyCode::Char(c)
            };
            app.handle(press(code));
        }
    }

    fn body(app: &App) -> String {
        app.editor.doc().body().to_string()
    }

    /// Ctrl+L under the cursor: a web link goes to the host as OpenUrl; any other scheme is shown
    /// in the status bar instead; off a link, nothing happens
    #[test]
    fn open_link_sends_web_urls_to_the_host() {
        crate::i18n::init_for_test("en");
        let ctrl_l = Event::Key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL));
        let open = |text: &str, rights: usize| {
            let doc = Document::parse(text, lf_meta(None));
            let mut app = App::new(doc, Size::new(80, 24), false);
            app.take_ops();
            for _ in 0..rights {
                app.handle(press(KeyCode::Right));
            }
            app.handle(ctrl_l.clone());
            let ops: Vec<HostOp> = app
                .take_ops()
                .into_iter()
                .filter(|op| matches!(op, HostOp::OpenUrl(_)))
                .collect();
            let message = app.status.message.as_ref().map(|m| m.text.clone());
            (ops, message)
        };
        let url = |u: &str| vec![HostOp::OpenUrl(u.into())];
        assert_eq!(open("see https://x.io now", 6), (url("https://x.io"), None));
        assert_eq!(open("see https://x.io", 16), (url("https://x.io"), None));
        assert_eq!(open("[t](www.x.io)", 1), (url("https://www.x.io"), None));
        assert_eq!(
            open("[t](file:///etc/passwd)", 0),
            (vec![], Some("Can't open file:///etc/passwd".into()))
        );
        assert_eq!(open("plain text", 2), (vec![], None));
        // The host reports a failure the same way
        let mut app = App::new(
            Document::parse("x", lf_meta(None)),
            Size::new(80, 24),
            false,
        );
        app.needs_redraw = false;
        app.open_url_failed("https://x.io");
        assert!(app.needs_redraw);
        assert_eq!(
            app.status.message.as_ref().map(|m| m.text.as_str()),
            Some("Can't open https://x.io")
        );
    }

    #[test]
    fn vim_gx_and_enter_open_the_link() {
        for keys in ["gx", "\n"] {
            let mut app = vim_app("https://x.io");
            typed(&mut app, "\x1b");
            app.take_ops();
            match keys {
                "\n" => app.handle(press(KeyCode::Enter)),
                _ => typed(&mut app, keys),
            }
            let ops = app.take_ops();
            assert!(
                ops.contains(&HostOp::OpenUrl("https://x.io".into())),
                "{keys:?}: {ops:?}"
            );
            assert_eq!(body(&app), "https://x.io", "{keys:?} leaves the text alone");
        }
    }

    #[test]
    fn vim_flow_moves_first_line_to_end() {
        // M4 acceptance: i to type → Esc → gg → dd → G → p
        let mut app = vim_app("");
        typed(&mut app, "\x1bione");
        app.handle(press(KeyCode::Enter));
        typed(&mut app, "two");
        app.handle(press(KeyCode::Enter));
        typed(&mut app, "three\x1b");
        assert_eq!(app.mode_label(), Some("NOR"));
        typed(&mut app, "ggddGp");
        assert_eq!(body(&app), "two\nthree\none");
        // u does the same as Ctrl+Z
        typed(&mut app, "u");
        assert_eq!(body(&app), "two\nthree");
        app.handle(Event::Key(KeyEvent::new(
            KeyCode::Char('z'),
            KeyModifiers::CONTROL,
        )));
        assert_eq!(body(&app), "one\ntwo\nthree");
        app.handle(Event::Key(KeyEvent::new(
            KeyCode::Char('r'),
            KeyModifiers::CONTROL,
        )));
        assert_eq!(body(&app), "two\nthree");
    }

    /// With vim keys on, every document starts in Normal mode, an empty one included, and so does
    /// one opened later; with them off it is always Insert.
    #[test]
    fn vim_starts_in_normal_mode() {
        for text in ["", "# Title\n\nbody"] {
            let mut app = vim_app(text);
            assert_eq!(app.mode_label(), Some("NOR"), "{text:?}");
            assert_eq!(app.cursor_style(), CursorStyle::STEADY_BLOCK);
            let before = body(&app);
            typed(&mut app, "z");
            assert_eq!(body(&app), before, "{text:?}: Normal mode doesn't insert");
            typed(&mut app, "ix");
            assert_eq!(app.mode_label(), Some("INS"));
            app.open_document(lf_doc(text));
            assert_eq!(app.mode_label(), Some("NOR"), "after open_document");
        }
        let mut plain = App::new(lf_doc(""), Size::new(80, 24), false);
        assert_eq!(plain.mode, Mode::Insert);
        plain.open_document(lf_doc("x"));
        assert_eq!(plain.mode, Mode::Insert);
    }

    /// Normal mode keeps the cursor on a character: `$`, `l` on the last character and leaving
    /// Insert at the end of a line all land on the last character; `a` there appends on the same line.
    #[test]
    fn vim_normal_cursor_stays_on_the_last_character() {
        let head = |app: &App| app.editor.cursor.head;
        let mut app = vim_app("one\ntwo");
        typed(&mut app, "\x1b$");
        assert_eq!(head(&app), 2, "$ lands on the e");
        typed(&mut app, "l");
        assert_eq!(head(&app), 2, "l at the last character stays");
        app.handle(press(KeyCode::End));
        app.handle(press(KeyCode::Right));
        assert_eq!(head(&app), 2, "End and → too");
        typed(&mut app, "a");
        assert_eq!((app.mode_label(), head(&app)), (Some("INS"), 3));
        typed(&mut app, "!");
        assert_eq!(body(&app), "one!\ntwo", "a appends on the same line");
        // Insert can sit at the end; back in Normal the cursor steps onto the last character
        typed(&mut app, "\x1b");
        assert_eq!((app.mode_label(), head(&app)), (Some("NOR"), 3));
        // x on the last character leaves the cursor on the new last one
        typed(&mut app, "x");
        assert_eq!((body(&app).as_str(), head(&app)), ("one\ntwo", 2));
        // G goes to the end of the document, onto its last character
        typed(&mut app, "G");
        assert_eq!(head(&app), 6);

        // A trailing space is a character like any other: $ stops on it and a appends after it
        let mut app = vim_app("ab \nc");
        typed(&mut app, "\x1b$");
        assert_eq!(head(&app), 2);
        typed(&mut app, "ax");
        assert_eq!(body(&app), "ab x\nc");

        // An empty line has no character: the cursor stays where it is and a doesn't cross the line
        let mut app = vim_app("one\n\ntwo");
        typed(&mut app, "\x1bj$");
        assert_eq!(head(&app), 4);
        typed(&mut app, "ax");
        assert_eq!(body(&app), "one\nx\ntwo");
        let mut app = vim_app("one\n");
        typed(&mut app, "\x1bGax");
        assert_eq!(body(&app), "one\nx", "the empty last line too");

        // j / k through a short line keep the column they started from
        let mut app = vim_app("abcdef\nab\nabcdef");
        typed(&mut app, "\x1bllllj");
        assert_eq!(head(&app), 8, "on the b of the short line");
        typed(&mut app, "j");
        assert_eq!(head(&app), 14, "back in column 4");

        // A soft-wrapped line: $ stops on the last character of the visual row, not after it
        let words = "word ".repeat(20);
        let mut app = vim_app(&words);
        typed(&mut app, "\x1b$");
        let cursor = app.editor.cursor;
        let (doc, wrap, _) = app.editor.view();
        let row_end = wrap.rows(doc.body(), 0)[0].end;
        assert!(row_end < words.len(), "the line wraps");
        let pos = cursor.visual(doc.body(), wrap);
        assert_eq!((cursor.head, pos.row), (row_end - 1, 0));
    }

    /// Visual mode keeps its inclusive range ($ may sit after the last character) and Insert may
    /// sit at the end; the title in Normal mode is clamped like a body line.
    #[test]
    fn vim_visual_and_insert_are_not_clamped() {
        let mut app = vim_app("one\ntwo");
        typed(&mut app, "\x1bv$");
        assert_eq!(app.editor.cursor.head, 3);
        // Like vim's v$: the range runs through the end of the line, newline included
        assert_eq!(app.visible_selection(), Some(0..4));
        typed(&mut app, "d");
        assert_eq!(body(&app), "two");
        // Insert: End goes past the last character
        let mut app = vim_app("one");
        typed(&mut app, "\x1bi");
        app.handle(press(KeyCode::End));
        assert_eq!(app.editor.cursor.head, 3);
        // The title in Normal mode: $ stops on its last character
        let mut app = vim_app("# Title\n\nbody");
        typed(&mut app, "\x1bk$");
        assert_eq!(
            (app.editor.focus, app.editor.title_cursor),
            (Focus::Title, 4)
        );
    }

    #[test]
    fn vim_open_line_on_list_items() {
        let mut app = vim_app("- [x] one\n- two");
        typed(&mut app, "\x1bo");
        assert_eq!(app.mode_label(), Some("INS"));
        typed(&mut app, "new");
        assert_eq!(body(&app), "- [x] one\n- [ ] new\n- two");
        typed(&mut app, "\x1bGO");
        assert_eq!(app.mode_label(), Some("INS"));
        typed(&mut app, "above");
        assert_eq!(body(&app), "- [x] one\n- [ ] new\n- above\n- two");
        // Numbered: O inserts the same number and the ones below move up
        let mut app = vim_app("1. a\n2. b");
        typed(&mut app, "\x1bjOx");
        assert_eq!(body(&app), "1. a\n2. x\n3. b");
        // u takes back the typing, then the new item with its renumbering
        typed(&mut app, "\x1bu");
        assert_eq!(body(&app), "1. a\n2. \n3. b");
        typed(&mut app, "u");
        assert_eq!(body(&app), "1. a\n2. b");
        // Not a list line: O opens an empty line above
        let mut app = vim_app("one\ntwo");
        typed(&mut app, "\x1bjOx");
        assert_eq!(
            (body(&app).as_str(), app.mode_label()),
            ("one\nx\ntwo", Some("INS"))
        );
    }

    #[test]
    fn vim_visual_leaves_no_anchor_behind() {
        // At the end of the document (on an empty last line, where Normal mode lets the cursor
        // sit) the inclusive range collapses to nothing: d / x / y / p find no selection, and the
        // anchor must still go, or the next motion paints a selection
        for (text, keys, after) in [
            ("a\n", "\x1bGvd", "a\n"),
            ("a\n", "\x1bGvx", "a\n"),
            ("one\ntwo\n", "\x1bGvy", "one\ntwo\n"),
            ("", "\x1bvd", ""),
            ("", "\x1bvp", ""),
        ] {
            let mut app = vim_app(text);
            typed(&mut app, keys);
            assert_eq!(
                (
                    body(&app).as_str(),
                    app.mode_label(),
                    app.editor.cursor.anchor
                ),
                (after, Some("NOR"), None),
                "{text:?} {keys:?}"
            );
            typed(&mut app, "h");
            assert_eq!(app.visible_selection(), None, "{text:?} {keys:?} then h");
        }
        // u after a Visual d brings the text back but not the selection; Ctrl+R likewise
        let mut app = vim_app("one\ntwo");
        typed(&mut app, "\x1b$vjd");
        assert_eq!(body(&app), "on", "from the last e through the last o");
        typed(&mut app, "u");
        assert_eq!(
            (body(&app).as_str(), app.editor.cursor.anchor),
            ("one\ntwo", None)
        );
        app.handle(Event::Key(KeyEvent::new(
            KeyCode::Char('r'),
            KeyModifiers::CONTROL,
        )));
        typed(&mut app, "u");
        assert_eq!(app.editor.cursor.anchor, None);
        typed(&mut app, "k");
        assert_eq!(app.visible_selection(), None);
    }

    proptest::proptest! {
        /// Any run of vim keys (entering and leaving Visual, d / x / y / p, u / Ctrl+R, Insert typing,
        /// motions): whenever the mode is not Visual, the editing core holds no anchor at all.
        #[test]
        fn vim_outside_visual_has_no_anchor(
            text in "[ab\n]{0,12}",
            keys in proptest::collection::vec(
                proptest::sample::select(vec![
                    "v", "\x1b", "d", "x", "y", "p", "u", "\x12", "i", "a", "o", "h", "j", "k",
                    "l", "w", "b", "e", "0", "$", "G", "g", "z", "\n", "/", "n", "N", "\x06",
                ]),
                1..40,
            ),
        ) {
            let mut app = vim_app(&text);
            typed(&mut app, "\x1b");
            for k in &keys {
                let ev = match *k {
                    "\x12" => Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
                    "\x06" => Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
                    "\n" => press(KeyCode::Enter),
                    _ => press(if *k == "\x1b" { KeyCode::Esc } else { KeyCode::Char(k.chars().next().unwrap()) }),
                };
                app.handle(ev);
                if !matches!(app.mode, Mode::Normal(s) if s.visual) {
                    proptest::prop_assert_eq!(
                        app.editor.cursor.anchor, None,
                        "after {:?} in {:?}", keys, text
                    );
                }
            }
        }
    }

    /// A vim app on `text` with the cursor at the `|` in it (the `|` is not part of the body).
    fn vim_at(text: &str) -> App {
        let at = text.find('|').expect("a | marks the cursor");
        let mut app = vim_app(&text.replace('|', ""));
        app.editor.cursor.set(text[..at].chars().count());
        app
    }

    /// The body with a `|` at the cursor.
    fn marked(app: &App) -> String {
        let mut s = body(app);
        let at = s
            .char_indices()
            .nth(app.editor.cursor.head)
            .map_or(s.len(), |(b, _)| b);
        s.insert(at, '|');
        s
    }

    /// `d` + motion and `r` over real text: before (`|` is the cursor), keys, after, and the
    /// register (None: untouched). Each change is one undo step back to the text before it.
    #[test]
    fn vim_operators_over_text() {
        let esc = press(KeyCode::Esc);
        let ev =
            |keys: &str| -> Vec<Event> { keys.chars().map(|c| press(KeyCode::Char(c))).collect() };
        let with = |keys: &str, last: KeyCode| {
            let mut v = ev(keys);
            v.push(press(last));
            v
        };
        let charwise = |s: &str| Some((s.to_owned(), false));
        let linewise = |s: &str| Some((s.to_owned(), true));
        type Case<'a> = (&'a str, Vec<Event>, &'a str, Option<(String, bool)>);
        let cases: Vec<Case> = vec![
            // dw: to the start of the next word, spaces included
            ("foo |bar baz", ev("dw"), "foo |baz", charwise("bar ")),
            ("|中文，ab", ev("dw"), "|，ab", charwise("中文")),
            // dw on the last word of a line stops at the line end: the next line stays
            ("foo b|ar\nnext", ev("dw"), "foo |b\nnext", charwise("ar")),
            ("foo ba|r\nnext", ev("dw"), "foo b|a\nnext", charwise("r")),
            ("foo b|ar", ev("dw"), "foo |b", charwise("ar")),
            ("one  |  \ntwo", ev("dw"), "one | \ntwo", charwise("  ")),
            // de: through the end of the word; from a word's last letter, through the next word
            ("|foo bar", ev("de"), "| bar", charwise("foo")),
            ("fo|o bar", ev("de"), "f|o", charwise("o bar")),
            // db: back to the start of the word; from column 0, the last word of the line above
            ("foo |bar", ev("db"), "|bar", charwise("foo ")),
            ("foo b|ar", ev("db"), "foo |ar", charwise("b")),
            ("foo bar\n|baz", ev("db"), "foo| \nbaz", charwise("bar")),
            ("foo\n|baz", ev("db"), "|baz", linewise("foo\n")),
            ("|foo", ev("db"), "|foo", None),
            // d0 / d$ and Home / End
            ("ab|cd", ev("d0"), "|cd", charwise("ab")),
            ("ab|cd", with("d", KeyCode::Home), "|cd", charwise("ab")),
            ("|abcd", ev("d0"), "|abcd", None),
            ("ab|cd\nx", ev("d$"), "a|b\nx", charwise("cd")),
            ("abc|d", ev("d$"), "ab|c", charwise("d")),
            ("ab|cd", with("d", KeyCode::End), "a|b", charwise("cd")),
            ("|中", ev("d$"), "|", charwise("中")),
            // dh / dl and ← / →: one character, never across the line break
            ("a|中c", ev("dh"), "|中c", charwise("a")),
            ("a|中c", ev("dl"), "a|c", charwise("中")),
            ("a|bc", with("d", KeyCode::Left), "|bc", charwise("a")),
            (
                "ab|c\nd",
                with("d", KeyCode::Right),
                "a|b\nd",
                charwise("c"),
            ),
            ("ab\n|cd", ev("dh"), "ab\n|cd", None),
            ("ab\n|\ncd", ev("dl"), "ab\n|\ncd", None),
            ("ab\n|\ncd", ev("dw"), "ab\n|\ncd", None),
            ("ab\n|\n", ev("de"), "ab\n|\n", None),
            // dG / dgg: whole lines from the cursor's line
            ("a\nb|b\nc", ev("dG"), "|a", linewise("bb\nc\n")),
            ("a\nb|b\nc", ev("dgg"), "|c", linewise("a\nbb\n")),
            ("|a\nb", ev("dgg"), "|b", linewise("a\n")),
            ("|only", ev("dG"), "|", linewise("only\n")),
            // Invalid sequences do nothing
            ("ab|c", ev("dx"), "ab|c", None),
            ("ab|c", ev("dj"), "ab|c", None),
            ("ab|c", ev("dgx"), "ab|c", None),
            (
                "ab|c",
                vec![press(KeyCode::Char('d')), esc.clone()],
                "ab|c",
                None,
            ),
            // r{char}: the cursor stays on the new character
            ("a|bc", ev("rx"), "a|xc", None),
            ("ab|c", ev("rx"), "ab|x", None),
            ("a|中b", ev("rx"), "a|xb", None),
            ("a|bc", ev("r中"), "a|中c", None),
            ("|e\u{301}x", ev("rr"), "|rx", None),
            ("a|bc", ev("rG"), "a|Gc", None),
            ("ab\n|\ncd", ev("rx"), "ab\n|\ncd", None),
            // r then Enter, Esc or a motion key: nothing happens, and the key does nothing either
            ("a|bc", with("r", KeyCode::Enter), "a|bc", None),
            (
                "a|bc",
                vec![press(KeyCode::Char('r')), esc.clone()],
                "a|bc",
                None,
            ),
            ("a|bc", with("r", KeyCode::Right), "a|bc", None),
            ("a|bc", with("r", KeyCode::Down), "a|bc", None),
        ];
        for (before, keys, after, register) in cases {
            let mut app = vim_at(before);
            let original = body(&app);
            for k in keys {
                app.handle(k);
            }
            assert_eq!(marked(&app), after, "{before:?}");
            assert_eq!(app.mode, Mode::Normal(NormalState::default()), "{before:?}");
            let reg = app.editor.register().map(|r| (r.text.clone(), r.linewise));
            assert_eq!(reg, register, "{before:?}: register");
            if body(&app) != original {
                typed(&mut app, "u");
                assert_eq!(body(&app), original, "{before:?}: one u undoes it");
                assert!(!app.editor.is_dirty(), "{before:?}");
                app.handle(key_with(KeyCode::Char('r'), KeyModifiers::CONTROL));
                assert_eq!(body(&app), after.replace('|', ""), "{before:?}: redo");
            }
        }
    }

    /// What `d` takes, `p` puts back: charwise at the cursor, linewise below the line
    #[test]
    fn vim_operator_then_paste() {
        let mut app = vim_at("foo |bar baz");
        typed(&mut app, "dwp");
        assert_eq!(marked(&app), "foo bar |baz");
        let mut app = vim_at("a\nb|b\nc");
        typed(&mut app, "dG");
        assert_eq!(marked(&app), "|a");
        typed(&mut app, "p");
        assert_eq!(marked(&app), "a\n|bb\nc");
        let mut app = vim_at("a\nb|b\nc");
        typed(&mut app, "dgg");
        assert_eq!(marked(&app), "|c");
        typed(&mut app, "p");
        assert_eq!(marked(&app), "c\n|a\nbb");
        // dd after r and dw: every change is its own undo step
        let mut app = vim_at("|one two\nthree");
        typed(&mut app, "rOdwdd");
        assert_eq!(body(&app), "three");
        for want in ["two\nthree", "One two\nthree", "one two\nthree"] {
            typed(&mut app, "u");
            assert_eq!(body(&app), want);
        }
    }

    #[test]
    fn vim_visual_word_delete_and_ignored_chars() {
        let mut app = vim_app("hello world foo");
        typed(&mut app, "\x1b");
        // Printable characters in Normal mode (including CJK) are not inserted
        typed(&mut app, "中q");
        assert_eq!(body(&app), "hello world foo");
        // Visual selection is inclusive: right after v, the character under the cursor is selected
        typed(&mut app, "v");
        assert_eq!(
            (app.mode_label(), app.visible_selection()),
            (Some("VIS"), Some(0..1))
        );
        // v e d deletes the whole word, including its last letter
        typed(&mut app, "ed");
        assert_eq!(
            (body(&app).as_str(), app.mode_label()),
            (" world foo", Some("NOR"))
        );
        assert_eq!(app.editor.cursor.head, 0);
        // v w d deletes up to and including the first character of the next word
        let mut app = vim_app("hello world foo");
        typed(&mut app, "\x1bvw");
        assert_eq!(
            app.visible_selection(),
            Some(0..7),
            "the rendered selection includes the character under the cursor"
        );
        typed(&mut app, "d");
        assert_eq!(body(&app), "orld foo");
        // v e y copies the whole word; the selection goes away and the cursor returns to its start. p pastes at the cursor
        typed(&mut app, "vey");
        assert_eq!(
            (
                app.editor.register().unwrap().text.as_str(),
                app.editor.selection()
            ),
            ("orld", None)
        );
        assert_eq!(app.editor.cursor.head, 0);
        typed(&mut app, "p");
        assert_eq!(body(&app), "orldorld foo");
        // A reversed selection (cursor before the anchor) also includes both ends
        let mut app = vim_app("abcdef");
        typed(&mut app, "\x1blllvhhd"); // anchor on 'd', cursor moves back to 'b'
        assert_eq!(body(&app), "aef");
        // v alone then x deletes the one character under the cursor
        let mut app = vim_app("中文");
        typed(&mut app, "\x1bvx");
        assert_eq!(body(&app), "文");
    }

    #[test]
    fn vim_cursor_shape_follows_mode() {
        let mut app = vim_app("x");
        assert_eq!(
            app.take_terminal_output(),
            vec!["\x1b[2 q".to_owned()],
            "starts in Normal: SteadyBlock"
        );
        typed(&mut app, "i");
        assert_eq!(app.take_terminal_output(), vec!["\x1b[6 q".to_owned()]);
        typed(&mut app, "\x1b");
        assert_eq!(
            app.take_terminal_output(),
            vec!["\x1b[2 q".to_owned()],
            "Normal: SteadyBlock"
        );
        typed(&mut app, "v\x1b");
        assert!(
            app.take_terminal_output().is_empty(),
            "Visual is still Normal, so the shape doesn't change"
        );
        typed(&mut app, "i");
        assert_eq!(
            app.take_terminal_output(),
            vec!["\x1b[6 q".to_owned()],
            "Insert: SteadyBar"
        );
        // The default (non-vim) mode never changes the cursor shape or shows a mode
        let mut plain = App::new(
            Document::parse("x", lf_meta(None)),
            Size::new(80, 24),
            false,
        );
        typed(&mut plain, "\x1bab");
        assert!(plain.take_terminal_output().is_empty());
        assert_eq!(plain.mode_label(), None);
    }

    /// Selects a field in the settings panel.
    fn select_field(app: &mut App, field: crate::settings::Field) {
        let all = crate::settings::Field::ALL;
        let want = all.iter().position(|&f| f == field).unwrap();
        loop {
            let at = app.settings.as_ref().unwrap().selected;
            match at.cmp(&want) {
                std::cmp::Ordering::Less => app.handle(press(KeyCode::Down)),
                std::cmp::Ordering::Greater => app.handle(press(KeyCode::Up)),
                std::cmp::Ordering::Equal => return,
            }
        }
    }

    #[test]
    fn configured_cursor_shape_and_vim_normal_block() {
        use crate::config::CursorShape;
        let doc = || Document::parse("x", lf_meta(None));
        // Startup: push once when the configured shape isn't a bar (TerminalGuard already set the bar, so no repeat)
        let plain = App::new(doc(), Size::new(80, 24), false);
        assert!(plain.output.is_empty());
        let config = Config {
            vim: true,
            autosave: false,
            cursor: CursorShape::Underline,
            ..Config::default()
        };
        let mut app = App::with_config(doc(), Size::new(80, 24), &config);
        // Normal (including Visual) is always SteadyBlock, regardless of config, from startup on
        assert_eq!(app.take_terminal_output(), vec!["\x1b[2 q".to_owned()]);
        typed(&mut app, "i");
        assert_eq!(app.take_terminal_output(), vec!["\x1b[4 q".to_owned()]);
        typed(&mut app, "\x1b");
        assert_eq!(app.take_terminal_output(), vec!["\x1b[2 q".to_owned()]);
        typed(&mut app, "v");
        assert!(
            app.take_terminal_output().is_empty(),
            "Visual behaves like Normal"
        );
        typed(&mut app, "\x1bi");
        assert_eq!(
            app.take_terminal_output(),
            vec!["\x1b[4 q".to_owned()],
            "back in Insert: the configured underline"
        );
        // Blinking
        app.apply_config(&Config {
            cursor_blink: true,
            ..app.config.clone()
        });
        assert_eq!(app.take_terminal_output(), vec!["\x1b[3 q".to_owned()]);
        // Turning vim off while in Normal returns to the configured shape (not a hardcoded bar)
        typed(&mut app, "\x1b");
        app.take_terminal_output();
        app.apply_config(&Config {
            vim: false,
            ..app.config.clone()
        });
        assert_eq!(app.take_terminal_output(), vec!["\x1b[3 q".to_owned()]);
    }

    #[test]
    fn settings_panel_previews_cursor_shape() {
        use crate::config::CursorShape;
        use crate::settings::Field;
        let mut app = vim_app("hello");
        typed(&mut app, "\x1b");
        assert_eq!(app.take_terminal_output(), vec!["\x1b[2 q".to_owned()]);
        // Opening the panel from Normal previews the configured shape (bar), not Normal's block
        app.handle(ctrl('p'));
        assert_eq!(app.take_terminal_output(), vec!["\x1b[6 q".to_owned()]);
        select_field(&mut app, Field::Cursor);
        assert!(
            app.take_terminal_output().is_empty(),
            "moving the selection pushes nothing"
        );
        // Every change pushes the new shape right away, without waiting for the panel to close
        let mut seen = Vec::new();
        for _ in 0..3 {
            app.handle(press(KeyCode::Right));
            seen.push((app.config.cursor, app.take_terminal_output()));
        }
        assert_eq!(
            seen,
            vec![
                (CursorShape::Block, vec!["\x1b[2 q".to_owned()]),
                (CursorShape::Underline, vec!["\x1b[4 q".to_owned()]),
                (CursorShape::Bar, vec!["\x1b[6 q".to_owned()]),
            ]
        );
        app.handle(press(KeyCode::Right));
        app.take_terminal_output();
        select_field(&mut app, Field::CursorBlink);
        app.handle(press(KeyCode::Char(' ')));
        assert!(app.config.cursor_blink);
        assert_eq!(app.take_terminal_output(), vec!["\x1b[1 q".to_owned()]);
        // Turning vim off in the panel (Normal is forced back to Insert): the mode switch doesn't override the previewed shape
        select_field(&mut app, Field::Vim);
        app.handle(press(KeyCode::Char(' ')));
        assert!(!app.config.vim);
        assert_eq!(app.mode, Mode::Insert);
        assert!(
            app.take_terminal_output().is_empty(),
            "still the previewed blinking block"
        );
        // Esc rolls back: the shape returns to the snapshot's steady bar (we're in Insert now)
        app.handle(press(KeyCode::Esc));
        assert!(app.settings.is_none());
        assert!(app.config.vim);
        assert_eq!(app.config.cursor, CursorShape::Bar);
        assert_eq!(app.take_terminal_output(), vec!["\x1b[6 q".to_owned()]);
        // Reopen the panel from Normal, switch to underline and keep it with Enter: back in Normal it's still a block, and only Insert shows the underline
        typed(&mut app, "\x1b");
        assert_eq!(app.take_terminal_output(), vec!["\x1b[2 q".to_owned()]);
        app.handle(ctrl('p'));
        assert_eq!(app.take_terminal_output(), vec!["\x1b[6 q".to_owned()]);
        select_field(&mut app, Field::Cursor);
        app.handle(press(KeyCode::Left));
        assert_eq!(app.config.cursor, CursorShape::Underline);
        assert_eq!(app.take_terminal_output(), vec!["\x1b[4 q".to_owned()]);
        app.handle(press(KeyCode::Enter));
        assert_eq!(app.take_terminal_output(), vec!["\x1b[2 q".to_owned()]);
        typed(&mut app, "i");
        assert_eq!(app.take_terminal_output(), vec!["\x1b[4 q".to_owned()]);
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// Like the event loop: draw a frame first (producing the ScreenMap), then handle the next event.
    fn rendered(app: &mut App, ev: Event, now: Instant) {
        let size = app.area;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(size.width, size.height))
                .unwrap();
        terminal.draw(|f| view::render(f, app)).unwrap();
        app.handle_at(ev, now);
    }

    fn mouse_app(text: &str, enabled: bool) -> App {
        let doc = Document::parse(text, lf_meta(None));
        let config = Config {
            mouse: enabled,
            autosave: false,
            ..Config::default()
        };
        App::with_config(doc, Size::new(80, 24), &config)
    }

    #[test]
    fn mouse_click_drag_and_wheel_use_move_actions() {
        // 80×24: body at x = 4, y = 5, height 14
        let text: String = (0..100).map(|i| format!("第{i:02}行 line\n")).collect();
        let mut app = mouse_app(&text, true);
        let left = MouseButton::Left;
        let t0 = Instant::now();
        // Each line "第NN行 line\n" is 10 chars: '第' takes columns 0–1, '0' column 2, '2' column 3
        rendered(
            &mut app,
            mouse(MouseEventKind::Down(left), 4 + 3, 5 + 2),
            t0,
        );
        assert_eq!(app.editor.cursor.head, 2 * 10 + 2);
        // Clicking the right half of a wide character snaps to its left edge
        rendered(
            &mut app,
            mouse(MouseEventKind::Down(left), 4 + 1, 5 + 2),
            t0,
        );
        assert_eq!(app.editor.cursor.head, 2 * 10);
        rendered(
            &mut app,
            mouse(MouseEventKind::Down(left), 4 + 3, 5 + 2),
            t0,
        );
        // Clicks outside the body are ignored
        rendered(&mut app, mouse(MouseEventKind::Down(left), 1, 7), t0);
        rendered(&mut app, mouse(MouseEventKind::Down(left), 4, 22), t0);
        assert_eq!(app.editor.cursor.head, 2 * 10 + 2);
        rendered(
            &mut app,
            mouse(MouseEventKind::Down(left), 4 + 3, 5 + 2),
            t0,
        );
        // Dragging creates a selection
        rendered(&mut app, mouse(MouseEventKind::Drag(left), 4, 5 + 4), t0);
        assert_eq!(app.editor.selection(), Some(2 * 10 + 2..4 * 10));
        // Drag below the body and hold still: scrolls one row every 50 ms and the selection extends with it; stops on release
        let top = app.viewport.top.line;
        rendered(&mut app, mouse(MouseEventKind::Drag(left), 10, 23), t0);
        assert_eq!(app.next_deadline(), Some(t0 + DRAG_SCROLL_INTERVAL));
        for k in 1..=10 {
            app.tick(t0 + DRAG_SCROLL_INTERVAL * k);
        }
        assert_eq!(app.viewport.top.line, top + 10, "keeps scrolling");
        let sel = app.editor.selection().unwrap();
        assert_eq!(sel.start, 2 * 10 + 2);
        assert!(sel.end > 20 * 10, "{sel:?}");
        rendered(&mut app, mouse(MouseEventKind::Up(left), 10, 23), t0);
        app.tick(t0 + DRAG_SCROLL_INTERVAL * 20);
        assert_eq!(app.viewport.top.line, top + 10, "stops after release");
        // The wheel moves only the viewport; a cursor leaving the scrolloff band is pulled back to the edge and stays visible
        let line = |app: &App| app.editor.doc().body().char_to_line(app.editor.cursor.head);
        let (top, cursor_line) = (app.viewport.top.line, line(&app));
        rendered(&mut app, mouse(MouseEventKind::ScrollDown, 10, 10), t0);
        assert_eq!(
            (app.viewport.top.line, line(&app)),
            (top + 3, cursor_line),
            "cursor still inside the band: it doesn't move"
        );
        for _ in 0..10 {
            rendered(&mut app, mouse(MouseEventKind::ScrollDown, 10, 10), t0);
        }
        assert_eq!(app.viewport.top.line, top + 33);
        assert_eq!(
            line(&app),
            top + 33 + 3,
            "pulled to the top edge (scrolloff 3)"
        );
        // Mouse disabled: mouse events are ignored entirely
        let mut off = mouse_app(&text, false);
        rendered(
            &mut off,
            mouse(MouseEventKind::Down(left), 4 + 3, 5 + 2),
            Instant::now(),
        );
        assert_eq!(off.editor.cursor.head, 0);
    }

    #[test]
    fn vim_normal_drag_enters_visual() {
        let doc = Document::parse("hello world\nsecond", lf_meta(None));
        let config = Config {
            vim: true,
            mouse: true,
            autosave: false,
            ..Config::default()
        };
        let mut app = App::with_config(doc, Size::new(80, 24), &config);
        typed(&mut app, "\x1b");
        rendered(
            &mut app,
            mouse(MouseEventKind::Down(MouseButton::Left), 4, 5),
            Instant::now(),
        );
        rendered(
            &mut app,
            mouse(MouseEventKind::Drag(MouseButton::Left), 4 + 6, 5),
            Instant::now(),
        );
        assert_eq!(app.mode_label(), Some("VIS"));
        typed(&mut app, "d");
        assert_eq!(
            (body(&app).as_str(), app.mode_label()),
            // Inclusive: dragging to column 6 deletes the 'w' too
            ("orld\nsecond", Some("NOR"))
        );
    }

    /// A click past the end of a line in Normal mode lands on its last character.
    #[test]
    fn vim_normal_click_past_the_line_end() {
        let doc = Document::parse("hello\n\nsecond", lf_meta(None));
        let config = Config {
            vim: true,
            mouse: true,
            autosave: false,
            ..Config::default()
        };
        let mut app = App::with_config(doc, Size::new(80, 24), &config);
        let click = |app: &mut App, x: u16, y: u16| {
            rendered(
                app,
                mouse(MouseEventKind::Down(MouseButton::Left), 4 + x, 5 + y),
                Instant::now(),
            );
        };
        typed(&mut app, "\x1b");
        click(&mut app, 30, 0);
        assert_eq!(app.editor.cursor.head, 4);
        click(&mut app, 30, 1);
        assert_eq!(
            app.editor.cursor.head, 6,
            "an empty line: stays at its start"
        );
        typed(&mut app, "i");
        click(&mut app, 30, 0);
        assert_eq!(app.editor.cursor.head, 5, "Insert can sit at the end");
    }

    #[test]
    fn click_on_horizontally_scrolled_title() {
        // 80×24: title row at y = 3, x = 4, width 72. A 100-letter title, focused with the cursor at the end, is scrolled by 100 + 1 - 72 = 29 columns
        let long: String = ('a'..='z').cycle().take(100).collect();
        let mut app = mouse_app(&format!("# {long}\n\nbody"), true);
        app.handle(press(KeyCode::Up));
        assert_eq!(
            (app.editor.focus, app.editor.title_cursor),
            (crate::editor::Focus::Title, 100)
        );
        // Click the first cell of the title on screen, which shows letter 29
        rendered(
            &mut app,
            mouse(MouseEventKind::Down(MouseButton::Left), 4, 3),
            Instant::now(),
        );
        assert_eq!(app.editor.title_cursor, 29);
        assert_eq!(app.screen.unwrap().title.map(|t| t.scroll), Some(29));
    }

    #[test]
    fn click_from_title_returns_to_body() {
        let mut app = mouse_app("# T\n\nabc", true);
        app.handle(press(KeyCode::Up));
        assert_eq!(app.editor.focus, crate::editor::Focus::Title);
        rendered(
            &mut app,
            mouse(MouseEventKind::Down(MouseButton::Left), 4 + 2, 5),
            Instant::now(),
        );
        assert_eq!(
            (app.editor.focus, app.editor.cursor.head),
            (crate::editor::Focus::Body, 2)
        );
    }

    #[test]
    fn typewriter_toggle_and_config() {
        let text: String = (0..100).map(|i| format!("{i}\n")).collect();
        let doc = Document::parse(&text, lf_meta(None));
        let config = Config {
            typewriter: true,
            autosave: false,
            ..Config::default()
        };
        let mut app = App::with_config(doc, Size::new(80, 24), &config);
        let body = app.layout().body; // height 14 → middle row 7
        app.sync_body(body);
        assert_eq!(app.viewport.top_padding, 7);
        for _ in 0..30 {
            app.handle(press(KeyCode::Down));
            let cur = app.editor.cursor;
            let (doc, wrap, _) = app.editor.view();
            let pos = cur.visual(doc.body(), wrap);
            let row = app.viewport.top_padding as isize
                + wrap.rows_between(
                    doc.body(),
                    (app.viewport.top.line, app.viewport.top.row),
                    (pos.line, pos.row),
                );
            assert_eq!(row, 7);
        }
        app.handle(Event::Key(KeyEvent::new(
            KeyCode::Char('t'),
            KeyModifiers::CONTROL,
        )));
        assert!(!app.viewport.typewriter);
        assert_eq!(app.viewport.top_padding, 0);
    }

    #[test]
    fn config_width_idle_and_startup_hint() {
        let doc = Document::parse("", lf_meta(None));
        let config = Config {
            width: 50,
            autosave_idle: Duration::from_millis(500),
            ..Config::default()
        };
        let mut app = App::with_config(doc, Size::new(120, 40), &config);
        assert_eq!(app.layout().body.width, 50);
        assert_eq!(app.config.autosave_idle, Duration::from_millis(500));
        let t0 = Instant::now();
        app.show_startup_hint(t0);
        assert_eq!(app.next_deadline(), Some(t0 + HINT_TTL));
        app.tick(t0 + HINT_TTL);
        assert_eq!(app.status.hint_until, None);
    }

    #[test]
    fn windows_batch_paste_detection() {
        let typed = |s: &str| {
            s.chars()
                .map(|c| press(KeyCode::Char(c)))
                .collect::<Vec<_>>()
        };
        // 15 characters: still typed one by one
        let short = typed("123456789012345");
        assert_eq!(coalesce_paste(short.clone()), short);
        // 16 characters (including Enter, mixed with Release events): merged into one paste
        let mut long = typed("第一行abc");
        long.push(press(KeyCode::Enter));
        long.push(release(KeyCode::Enter));
        long.extend(typed("第二行defghi"));
        assert_eq!(
            coalesce_paste(long),
            vec![Event::Paste("第一行abc\n第二行defghi".into())]
        );
        // Interrupted by another key: each side is judged separately
        let mut mixed = typed("abc");
        mixed.push(press(KeyCode::Left));
        mixed.extend(typed("0123456789abcdef"));
        let out = coalesce_paste(mixed);
        assert_eq!(out.len(), 5);
        assert_eq!(out[4], Event::Paste("0123456789abcdef".into()));
        // Ctrl combinations are not typed input
        let ctrl_s = Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(coalesce_paste(vec![ctrl_s.clone()]), vec![ctrl_s]);
    }

    fn ctrl(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    /// Ctrl+D toggles the task box on the cursor's line: in the default keymap, and in vim
    /// Normal and Insert mode, without changing the mode
    #[test]
    fn ctrl_d_toggles_a_task_in_default_and_vim_modes() {
        let mut app = App::new(lf_doc("# T\n\n- a\n"), Size::new(80, 24), false);
        app.handle(ctrl('d'));
        assert_eq!(body(&app), "- [ ] a\n");
        app.handle(ctrl('d'));
        assert_eq!(body(&app), "- [x] a\n");
        app.handle(ctrl('z'));
        assert_eq!(body(&app), "- [ ] a\n");

        let mut app = vim_app("# T\n\nplain\n");
        assert!(matches!(app.mode, Mode::Normal(_)));
        app.handle(ctrl('d'));
        assert_eq!(body(&app), "- [ ] plain\n");
        assert!(matches!(app.mode, Mode::Normal(_)));
        typed(&mut app, "u");
        assert_eq!(body(&app), "plain\n");
        typed(&mut app, "i");
        app.handle(press(KeyCode::End));
        assert_eq!(app.mode, Mode::Insert);
        app.handle(ctrl('d'));
        typed(&mut app, "!");
        assert_eq!(body(&app), "- [ ] plain!\n");
        assert_eq!(app.mode, Mode::Insert);
        app.handle(ctrl('d'));
        assert_eq!(body(&app), "- [x] plain!\n");
    }

    /// Window title: sent once at startup, then only when the final string actually changes (edits, undo, save, the unsaved mark).
    #[test]
    fn window_title_follows_the_document() {
        crate::i18n::init_for_test("en");
        let osc = |s: &str| Some(format!("\x1b]2;{s}\x07"));
        let mut app = App::new(lf_doc("# Hello\n\nbody"), Size::new(80, 24), false);
        assert_eq!(app.take_window_title(), osc("Hello"));
        assert_eq!(app.take_window_title(), None, "nothing sent when unchanged");
        // Typing in the body: the title text is unchanged but there are unsaved changes → `* `; moving afterwards sends nothing
        typed(&mut app, "x");
        assert_eq!(app.take_window_title(), osc("* Hello"));
        typed(&mut app, "y");
        app.handle(press(KeyCode::Down));
        assert_eq!(app.take_window_title(), None);
        // Move into the title and type at the end: every character is a change
        app.handle(ctrl_key(KeyCode::Home));
        app.handle(press(KeyCode::Up));
        app.handle(press(KeyCode::End));
        assert_eq!(app.take_window_title(), None, "only moved into the title");
        typed(&mut app, "!");
        assert_eq!(app.take_window_title(), osc("* Hello!"));
        typed(&mut app, "?");
        assert_eq!(app.take_window_title(), osc("* Hello!?"));
        // Undo affects the title; the xy in the body isn't undone yet, so it's still dirty
        app.handle(ctrl('z'));
        assert_eq!(
            app.take_window_title(),
            osc("* Hello"),
            "consecutive typing merges into one undo step"
        );
        // Undoing again reaches the save point: the asterisk goes away
        app.handle(ctrl('z'));
        assert!(!app.editor.is_dirty());
        assert_eq!(app.take_window_title(), osc("Hello"));
        // Control characters never make it into the sequence
        app.handle(Event::Paste("\x1b]0;x\x07".into()));
        let pasted = app.take_window_title().unwrap_or_default();
        assert_eq!(pasted.matches('\x1b').count(), 1, "{pasted:?}");
        assert_eq!(pasted.matches('\x07').count(), 1, "{pasted:?}");
        assert!(pasted.starts_with("\x1b]2;* "), "{pasted:?}");

        // No H1: Untitled → `* Untitled` after typing → the file name without an asterisk after Save as
        let dir = tempfile::tempdir().unwrap();
        let untitled = Document::parse("", lf_meta(None));
        let mut app = App::new(untitled, Size::new(80, 24), false);
        app.save_dir = dir.path().to_path_buf();
        assert_eq!(app.take_window_title(), osc("Untitled"));
        typed(&mut app, "words");
        assert_eq!(app.take_window_title(), osc("* Untitled"));
        app.handle(ctrl('s'));
        app.handle(press(KeyCode::Enter));
        assert_eq!(app.take_window_title(), osc("untitled.md"));
        // Saving with Ctrl+S: the asterisk appears and then goes away
        typed(&mut app, "!");
        assert_eq!(app.take_window_title(), osc("* untitled.md"));
        app.handle(ctrl('s'));
        assert_eq!(app.take_window_title(), osc("untitled.md"));
    }

    /// The title's `* ` and the status bar's save mark both come from `Editor::is_dirty()`, so they agree in every state.
    #[test]
    fn window_title_star_agrees_with_the_status_bar_mark() {
        use crate::status::SaveMark;
        crate::i18n::init_for_test("en");
        fn check(app: &mut App, label: &str) {
            let ed = &app.editor;
            let mark = SaveMark::of(ed.is_dirty(), ed.doc().meta.stamp.is_some());
            let doc = ed.doc();
            let title =
                StatusModel::window_title(&doc.title, doc.meta.path.as_deref(), ed.is_dirty());
            assert_eq!(
                mark == Some(SaveMark::Dirty),
                title.starts_with("* "),
                "{label}: mark {mark:?}, title {title:?}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        // Empty Untitled: no status bar mark and no asterisk in the title
        let untitled = Document::parse("", lf_meta(None));
        let mut app = App::new(untitled, Size::new(80, 24), false);
        app.save_dir = dir.path().to_path_buf();
        check(&mut app, "empty Untitled");
        assert_eq!(app.take_window_title(), Some("\x1b]2;Untitled\x07".into()));
        typed(&mut app, "a");
        check(&mut app, "Untitled with changes");
        app.handle(ctrl('z'));
        check(&mut app, "Untitled undone back to empty");
        typed(&mut app, "b");
        app.handle(ctrl('s'));
        app.handle(press(KeyCode::Enter));
        check(&mut app, "after Save as");
        typed(&mut app, "c");
        check(&mut app, "saved file with changes");
        app.handle(ctrl('z'));
        check(&mut app, "undone back to the save point");
        assert!(!app.editor.is_dirty());
    }

    /// The asterisk goes away once autosave finishes.
    #[test]
    fn window_title_star_clears_after_autosave() {
        crate::i18n::init_for_test("en");
        let osc = |s: &str| Some(format!("\x1b]2;{s}\x07"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "# Draft\n\nbody\n").unwrap();
        let mut app = App::new(file::load(&path).unwrap(), Size::new(80, 24), true);
        assert_eq!(app.take_window_title(), osc("Draft"));
        let t0 = Instant::now();
        app.handle_at(press(KeyCode::Char('x')), t0);
        assert_eq!(app.take_window_title(), osc("* Draft"));
        app.tick(t0 + AUTOSAVE_IDLE);
        assert!(!app.editor.is_dirty(), "autosaved");
        assert_eq!(app.take_window_title(), osc("Draft"));
    }

    fn ctrl_key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::CONTROL))
    }

    /// Deletes the file name prefilled in the prompt.
    fn clear_prompt(app: &mut App) {
        let n = app
            .status
            .prompt
            .as_ref()
            .unwrap()
            .line
            .text
            .chars()
            .count();
        app.handle(press(KeyCode::End));
        for _ in 0..n {
            app.handle(press(KeyCode::Backspace));
        }
        assert_eq!(app.status.prompt.as_ref().unwrap().line.text, "");
    }

    /// Ctrl+S on a document without a path prefills untitled.md with the stem selected and the cursor before `.md`; Enter saves, and the next document avoids that name.
    #[test]
    fn untitled_save_prefills_a_free_name() {
        crate::i18n::init_for_test("en");
        let dir = tempfile::tempdir().unwrap();
        let untitled = || Document::parse("", lf_meta(None));
        let mut app = App::new(untitled(), Size::new(80, 24), false);
        app.save_dir = dir.path().to_path_buf();
        typed(&mut app, "hello");
        app.handle(ctrl('s'));
        let prompt = app.status.prompt.as_ref().expect("prompt is open");
        assert_eq!(prompt.line.text, "untitled.md");
        assert_eq!(
            (prompt.line.cursor, prompt.line.selection()),
            ("untitled".len(), Some(0.."untitled".len())),
            "the stem selected, the cursor before .md"
        );
        assert!(!prompt.confirm_overwrite);
        app.handle(press(KeyCode::Enter));
        assert!(app.status.prompt.is_none());
        let saved = dir.path().join("untitled.md");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "hello");
        assert_eq!(app.editor.doc().meta.path.as_deref(), Some(saved.as_path()));
        assert_eq!(
            StatusModel::file_name(app.editor.doc().meta.path.as_deref()),
            "untitled.md"
        );
        // Once there is a path, Ctrl+S saves directly without the prompt
        typed(&mut app, "!");
        app.handle(ctrl('s'));
        assert!(app.status.prompt.is_none());
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "hello!");

        // A second document without a path: untitled.md is already taken
        let mut app = App::new(untitled(), Size::new(80, 24), false);
        app.save_dir = dir.path().to_path_buf();
        typed(&mut app, "two");
        app.handle(ctrl('s'));
        assert_eq!(
            app.status.prompt.as_ref().unwrap().line.text,
            "untitled-2.md"
        );
        // Changing to an existing name still asks to confirm the overwrite
        clear_prompt(&mut app);
        app.handle(press(KeyCode::Enter));
        assert!(
            app.status.prompt.is_some(),
            "Enter on empty input doesn't save"
        );
        app.handle(Event::Paste("untitled.md".into()));
        app.handle(press(KeyCode::Enter));
        assert!(app.status.prompt.as_ref().unwrap().confirm_overwrite);
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "hello!");
        app.handle(press(KeyCode::Enter));
        assert!(app.status.prompt.is_none());
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "two");
        assert!(!dir.path().join("untitled-2.md").exists());
    }

    /// The first save of a new document offers its H1 title as the file name, without the
    /// characters a file name can't hold; the next free name on a collision; untitled.md when
    /// nothing is left. After that the title and the file name don't follow each other.
    #[test]
    fn first_save_offers_the_title_as_the_file_name() {
        crate::i18n::init_for_test("en");
        let dir = tempfile::tempdir().unwrap();
        let prefill = |text: &str| {
            let mut app = App::new(lf_doc(text), Size::new(80, 24), false);
            app.save_dir = dir.path().to_path_buf();
            app.handle(ctrl('s'));
            let line = &app.status.prompt.as_ref().unwrap().line;
            (line.text.clone(), line.selection())
        };
        assert_eq!(
            prefill("# My Notes\n\nbody"),
            ("My Notes.md".into(), Some(0..8))
        );
        assert_eq!(prefill("# a/b\\c: d\n\nbody").0, "abc d.md");
        assert_eq!(prefill("# 中文标题\n").0, "中文标题.md");
        assert_eq!(prefill("no title").0, "untitled.md");
        assert_eq!(prefill("# .env\n").0, "env.md", "no hidden file");
        assert_eq!(prefill("# ...\n").0, "untitled.md");
        let long = format!("# {}\n", "长".repeat(300));
        assert_eq!(
            prefill(&long).0,
            format!("{}.md", "长".repeat(file::MAX_STEM_CHARS))
        );
        std::fs::write(dir.path().join("My Notes.md"), "").unwrap();
        assert_eq!(
            prefill("# My Notes\n\nbody"),
            ("My Notes-2.md".into(), Some(0..10)),
            "a collision takes the next free name"
        );

        // A title of spaces only, typed into the title of an empty document
        let mut app = App::new(lf_doc(""), Size::new(80, 24), false);
        app.save_dir = dir.path().to_path_buf();
        app.handle(press(KeyCode::Up));
        assert_eq!(app.editor.focus, Focus::Title);
        typed(&mut app, "   ");
        app.handle(ctrl('s'));
        assert_eq!(app.status.prompt.as_ref().unwrap().line.text, "untitled.md");

        // Saved once: a new heading doesn't rename the file, Ctrl+S writes the same path
        let mut app = App::new(lf_doc("# Draft\n\nbody"), Size::new(80, 24), false);
        app.save_dir = dir.path().to_path_buf();
        app.handle(ctrl('s'));
        app.handle(press(KeyCode::Enter));
        let saved = dir.path().join("Draft.md");
        assert_eq!(app.editor.doc().meta.path.as_deref(), Some(saved.as_path()));
        app.handle(press(KeyCode::Up));
        typed(&mut app, " v2");
        app.handle(ctrl('s'));
        assert!(app.status.prompt.is_none());
        assert_eq!(app.editor.doc().meta.path.as_deref(), Some(saved.as_path()));
        assert!(
            std::fs::read_to_string(&saved)
                .unwrap()
                .starts_with("# Draft v2\n")
        );
        assert!(!dir.path().join("Draft v2.md").exists());
    }

    /// Typing in the save prompt replaces the selected stem and keeps `.md`; ← / → first collapse
    /// the selection, after which keys edit as usual.
    #[test]
    fn save_prompt_typing_replaces_the_stem() {
        crate::i18n::init_for_test("en");
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let mut app = App::new(lf_doc(""), Size::new(80, 24), false);
            app.save_dir = dir.path().to_path_buf();
            typed(&mut app, "hello");
            app.handle(ctrl('s'));
            app
        };
        let line = |app: &App| {
            let l = &app.status.prompt.as_ref().unwrap().line;
            (l.text.clone(), l.cursor)
        };
        let mut app = open();
        typed(&mut app, "notes");
        assert_eq!(line(&app), ("notes.md".into(), 5));
        app.handle(press(KeyCode::Enter));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.md")).unwrap(),
            "hello"
        );
        // A paste replaces it too; Backspace deletes it
        let mut app = open();
        app.handle(Event::Paste("a b".into()));
        assert_eq!(line(&app), ("a b.md".into(), 3));
        let mut app = open();
        app.handle(press(KeyCode::Backspace));
        assert_eq!(line(&app), (".md".into(), 0));
        // ← collapses to the start of the stem, → to its end; typing then inserts
        let mut app = open();
        app.handle(press(KeyCode::Left));
        typed(&mut app, "my-");
        assert_eq!(line(&app), ("my-untitled.md".into(), 3));
        let mut app = open();
        app.handle(press(KeyCode::Right));
        typed(&mut app, "-2");
        assert_eq!(line(&app), ("untitled-2.md".into(), 10));
        // The find bar starts empty, with no selection
        let mut app = App::new(lf_doc("x"), Size::new(80, 24), false);
        app.handle(ctrl('f'));
        let bar = &app.find.bar.as_ref().unwrap().line;
        assert_eq!((bar.cursor, bar.selection()), (0, None));
    }

    fn lf_doc(text: &str) -> Document {
        Document::parse(text, lf_meta(None))
    }

    /// Makes WrapCache recompute every line, then checks that every copy of tab_width agrees and the cache matches a fresh wrap.
    fn assert_tab_width_synced(app: &mut App, tab: u16) {
        assert_eq!(app.config.tab_width, tab, "App config");
        assert_eq!(
            app.editor.tab_spaces(),
            " ".repeat(tab as usize),
            "spaces inserted by Tab"
        );
        let (doc, wrap, _) = app.editor.view();
        let rope = doc.body();
        assert_eq!(wrap.tab_width(), tab, "WrapCache: wrapping and rendering");
        for l in 0..rope.len_lines() {
            let rows = wrap.rows(rope, l).to_vec();
            let fresh = crate::text::wrap::wrap_line(
                &crate::text::wrap::line_text(rope, l),
                wrap.width(),
                tab,
            );
            assert_eq!(rows, fresh, "line {l}");
        }
        assert!(wrap.is_consistent(rope, 0..rope.len_lines()));
    }

    #[test]
    fn apply_config_syncs_all_tab_width_copies() {
        let text = "a\tb\tc\td\te\tf\tg\th\ti\tj\tk\tl\tm\tn\to\tp\tq\tr\ts\tt\n\tindented\n";
        let mut app = App::new(lf_doc(text), Size::new(80, 24), false);
        let body = app.layout().body;
        app.sync_body(body);
        assert_tab_width_synced(&mut app, 4);
        app.apply_config(&Config {
            tab_width: 8,
            ..app.config.clone()
        });
        assert_tab_width_synced(&mut app, 8);
        // Tab inserts spaces at the new width
        app.handle(press(KeyCode::Tab));
        assert!(body_text(&app).starts_with("        a\t"));
        app.apply_config(&Config {
            tab_width: 1,
            ..app.config.clone()
        });
        assert_tab_width_synced(&mut app, 1);
    }

    fn body_text(app: &App) -> String {
        app.editor.doc().body().to_string()
    }

    proptest::proptest! {
        /// Random text (with tabs) plus random tab_width changes: the cache always matches a fresh wrap, and the cursor's screen position round-trips.
        #[test]
        fn retab_keeps_cache_consistent(
            text in "[a-z \t中]{0,60}(\n[a-z \t中]{0,60}){0,4}",
            tabs in proptest::collection::vec(1u16..=16, 1..5),
            at in 0usize..200,
        ) {
            let mut app = App::new(lf_doc(&text), Size::new(60, 20), false);
            let len = app.editor.doc().body().len_chars();
            app.editor.apply(&Action::MoveTo(Target::Body(at.min(len)), false), 1, Instant::now());
            for tab in tabs {
                app.apply_config(&Config { tab_width: tab, ..app.config.clone() });
                assert_tab_width_synced(&mut app, tab);
                let head = app.editor.cursor.head;
                let cursor = app.editor.cursor;
                let (doc, wrap, _) = app.editor.view();
                let pos = cursor.visual(doc.body(), wrap);
                let back = wrap.visual_to_char(doc.body(), pos);
                proptest::prop_assert_eq!(back, head);
            }
        }
    }

    #[test]
    fn turning_vim_off_resets_normal_mode() {
        let mut app = vim_app("hello");
        typed(&mut app, "\x1bvl");
        assert_eq!(app.mode_label(), Some("VIS"));
        assert!(app.visible_selection().is_some());
        app.take_terminal_output();
        app.apply_config(&Config {
            vim: false,
            ..app.config.clone()
        });
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(app.mode_label(), None);
        assert_eq!(app.editor.selection(), None, "selection cleared");
        assert_eq!(
            app.take_terminal_output(),
            vec!["\x1b[6 q".to_owned()],
            "back to the bar cursor"
        );
        // Already in Insert when turned off: no cursor sequence is pushed
        let mut app = vim_app("hello");
        typed(&mut app, "i");
        app.take_terminal_output();
        app.apply_config(&Config {
            vim: false,
            ..app.config.clone()
        });
        assert!(app.take_terminal_output().is_empty());
        // Turning it back on stays in Insert
        app.apply_config(&Config {
            vim: true,
            ..app.config.clone()
        });
        assert_eq!(app.mode_label(), Some("INS"));
    }

    #[test]
    fn mouse_toggle_requests_capture_change() {
        let mut app = mouse_app("x", false);
        assert_eq!(
            app.take_mouse_capture(),
            None,
            "TerminalGuard handles it at startup"
        );
        let on = Config {
            mouse: true,
            ..app.config.clone()
        };
        app.apply_config(&on);
        assert_eq!(app.take_mouse_capture(), Some(true));
        app.apply_config(&on);
        assert_eq!(
            app.take_mouse_capture(),
            None,
            "not sent again when nothing changed"
        );
        app.drag = Some(DragState {
            last: ratatui::layout::Position::new(0, 0),
            deadline: None,
        });
        app.apply_config(&Config {
            mouse: false,
            ..app.config.clone()
        });
        assert_eq!(app.take_mouse_capture(), Some(false));
        assert!(app.drag.is_none(), "drag state cleared");
        let mouse = mouse_app("x", true);
        assert!(mouse.config.mouse);
    }

    #[cfg(not(windows))]
    #[test]
    fn mouse_capture_sequences() {
        let mut out = Vec::new();
        crate::terminal::set_mouse_capture(&mut out, true).unwrap();
        let on = String::from_utf8(out).unwrap();
        assert!(
            on.contains("\x1b[?1000h") && on.contains("\x1b[?1006h"),
            "{on:?}"
        );
        let mut out = Vec::new();
        crate::terminal::set_mouse_capture(&mut out, false).unwrap();
        let off = String::from_utf8(out).unwrap();
        assert!(
            off.contains("\x1b[?1000l") && off.contains("\x1b[?1006l"),
            "{off:?}"
        );
    }

    #[test]
    fn enabling_autosave_with_unsaved_changes_starts_the_timer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        std::fs::write(&path, "v1").unwrap();
        let t0 = Instant::now();
        let mut app = App::new(file::load(&path).unwrap(), Size::new(80, 24), false);
        app.handle_at(press(KeyCode::Char('x')), t0);
        assert_eq!(app.next_deadline(), None);
        let t1 = t0 + Duration::from_secs(10);
        app.apply_config_at(
            &Config {
                autosave: true,
                ..app.config.clone()
            },
            t1,
        );
        assert_eq!(app.next_deadline(), Some(t1 + AUTOSAVE_IDLE));
        app.tick(t1 + AUTOSAVE_IDLE);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "xv1");
    }

    #[test]
    fn settings_panel_applies_live_and_esc_restores() {
        let mut app = vim_app("hello");
        typed(&mut app, "\x1b");
        assert_eq!(app.mode_label(), Some("NOR"));
        app.handle(ctrl('p'));
        assert!(app.settings.is_some());
        // width: → adds 2 per press and applies immediately
        app.handle(press(KeyCode::Right));
        assert_eq!(app.config.width, 74);
        assert_eq!(app.layout().body.width, 74);
        // The panel swallows every key: x deletes nothing and mode doesn't change; pastes are dropped; the mouse is ignored
        typed(&mut app, "xi");
        app.handle(Event::Paste("pasted".into()));
        app.handle(ctrl('s'));
        assert_eq!(body(&app), "hello");
        assert_eq!(app.mode_label(), Some("NOR"));
        assert!(app.status.prompt.is_none());
        // Move down to tab_width and set it to 5
        for _ in 0..8 {
            app.handle(press(KeyCode::Down));
        }
        app.handle(press(KeyCode::Right));
        assert_eq!(app.editor.tab_spaces(), "     ");
        app.handle(press(KeyCode::Esc));
        assert!(app.settings.is_none());
        assert_eq!(
            app.config,
            vim_app("").config,
            "rolled back to the snapshot"
        );
        assert_eq!(app.editor.tab_spaces(), "    ");
        assert_eq!(
            app.mode_label(),
            Some("NOR"),
            "Esc only closes the panel and doesn't switch modes"
        );
        // Pressing Ctrl+P again also cancels
        app.handle(ctrl('p'));
        app.handle(press(KeyCode::Left));
        assert_eq!(app.config.width, 70);
        app.handle(ctrl('p'));
        assert!(app.settings.is_none());
        assert_eq!(app.config.width, 72);
    }

    #[test]
    fn settings_enter_writes_only_the_diff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mustty.toml");
        std::fs::write(&path, "# mine\nwidth = 64 # narrow\n").unwrap();
        let config = Config::default().merge(&config::PartialConfig::from_toml_str("width = 64").0);
        let mut app = App::with_config(lf_doc(""), Size::new(120, 30), &config);
        app.set_config_path(Some(path.clone()));
        app.handle(ctrl('p'));
        app.handle(press(KeyCode::Down));
        app.handle(press(KeyCode::Char(' ')));
        assert!(app.config.vim);
        app.handle(press(KeyCode::Enter));
        assert!(app.settings.is_none());
        assert!(app.config.vim, "Enter keeps the changes");
        assert_eq!(app.config.width, 64);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# mine\nwidth = 64 # narrow\nvim = true\n"
        );
        assert!(app.status.message.is_none());
    }

    #[test]
    fn settings_write_errors_keep_the_session_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mustty.toml");
        std::fs::write(&path, "width = = 1\n").unwrap();
        let mut app = App::new(lf_doc(""), Size::new(80, 24), false);
        app.set_config_path(Some(path.clone()));
        crate::i18n::init_for_test("zh-CN");
        app.handle(ctrl('p'));
        app.handle(press(KeyCode::Right));
        app.handle(press(KeyCode::Enter));
        assert!(app.settings.is_none(), "panel closes as usual");
        assert_eq!(
            app.config.width, 74,
            "the change still applies for this session"
        );
        assert_eq!(
            app.status.message.as_ref().map(|m| m.text.as_str()),
            Some("配置文件有语法错误，修改仅本次有效")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "width = = 1\n");
    }

    #[test]
    fn ctrl_q_in_settings_rolls_back_then_quits() {
        let mut app = App::new(lf_doc("x"), Size::new(80, 24), false);
        app.handle(ctrl('p'));
        app.handle(press(KeyCode::Right));
        assert_eq!(app.config.width, 74);
        app.handle(ctrl('q'));
        assert!(app.settings.is_none());
        assert_eq!(app.config.width, 72, "rolled back first");
        assert!(app.should_quit);
        // With unsaved changes: after the rollback it still asks for a second press
        let mut app = App::new(lf_doc("x"), Size::new(80, 24), false);
        typed(&mut app, "y");
        app.handle(ctrl('p'));
        app.handle(press(KeyCode::Right));
        app.handle(ctrl('q'));
        assert!(app.settings.is_none() && !app.should_quit);
        assert_eq!(app.config.width, 72);
        app.handle(ctrl('q'));
        assert!(app.should_quit);
    }

    #[test]
    fn settings_and_save_prompt_are_exclusive() {
        let mut app = App::new(lf_doc("x"), Size::new(80, 24), false);
        app.handle(ctrl('s'));
        assert!(app.status.prompt.is_some());
        app.handle(ctrl('p'));
        assert!(
            app.settings.is_none(),
            "with the prompt open, Ctrl+P goes into the input"
        );
        app.handle(press(KeyCode::Esc));
        app.handle(ctrl('p'));
        app.handle(ctrl('s'));
        assert!(
            app.status.prompt.is_none(),
            "with the panel open, Ctrl+S is swallowed"
        );
    }

    #[test]
    fn settings_code_highlight_toggles_and_writes_back() {
        crate::i18n::init_for_test("en");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mustty.toml");
        let mut app = App::with_config(lf_doc(""), Size::new(100, 30), &Config::default());
        app.set_config_path(Some(path.clone()));
        assert!(app.config.code_highlight);
        app.handle(ctrl('p'));
        let row = crate::settings::Field::ALL
            .iter()
            .position(|&f| f == crate::settings::Field::CodeHighlight)
            .unwrap();
        for _ in 0..row {
            app.handle(press(KeyCode::Down));
        }
        app.handle(press(KeyCode::Char(' ')));
        assert!(
            !app.config.code_highlight,
            "applies while the panel is open"
        );
        app.handle(press(KeyCode::Enter));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "code_highlight = false\n"
        );
    }

    #[test]
    fn settings_language_applies_now_and_writes_only_lang() {
        crate::i18n::init_for_test("en");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mustty.toml");
        std::fs::write(&path, "# mine\nwidth = 80\n").unwrap();
        let config = Config::default().merge(&config::PartialConfig::from_toml_str("width = 80").0);
        let mut app = App::with_config(lf_doc(""), Size::new(100, 30), &config);
        app.set_config_path(Some(path.clone()));
        assert_eq!(app.placeholder(), "Untitled");
        app.handle(ctrl('p'));
        for _ in 1..crate::settings::Field::ALL.len() {
            app.handle(press(KeyCode::Down));
        }
        assert_eq!(
            app.settings.as_ref().unwrap().field(),
            crate::settings::Field::Lang
        );
        // Auto → English → Simplified Chinese: applies as soon as it's selected
        app.handle(press(KeyCode::Right));
        app.handle(press(KeyCode::Right));
        assert_eq!(app.config.lang, "zh-CN");
        assert_eq!(crate::i18n::current(), "zh-CN");
        assert_eq!(t("settings-title"), "设置");
        assert_eq!(t("status-title"), "标题");
        app.handle(press(KeyCode::Enter));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# mine\nwidth = 80\nlang = \"zh-CN\"\n"
        );
        // Rolling back the language with Esc also applies immediately
        app.handle(ctrl('p'));
        for _ in 1..crate::settings::Field::ALL.len() {
            app.handle(press(KeyCode::Down));
        }
        app.handle(press(KeyCode::Left));
        assert_eq!((app.config.lang, crate::i18n::current()), ("en", "en"));
        app.handle(press(KeyCode::Esc));
        assert_eq!(
            (app.config.lang, crate::i18n::current()),
            ("zh-CN", "zh-CN")
        );
    }

    /// Failures that used to go only to the log now show up in the status bar.
    #[test]
    fn failures_reach_the_status_bar() {
        crate::i18n::init_for_test("zh-CN");
        let dir = tempfile::tempdir().unwrap();
        // Save failure: the target directory doesn't exist
        let mut app = App::new(lf_doc("x"), Size::new(80, 24), false);
        app.save_dir = dir.path().to_path_buf();
        app.handle(ctrl('s'));
        clear_prompt(&mut app);
        let target = dir.path().join("no/such/dir/a.md");
        app.handle(Event::Paste(target.display().to_string()));
        app.handle(press(KeyCode::Enter));
        let msg = app
            .status
            .message
            .as_ref()
            .map(|m| m.text.clone())
            .unwrap_or_default();
        assert!(msg.starts_with("保存失败："), "{msg:?}");
        // Config write-back failure (not a syntax error): the config path is a directory
        let mut app = App::new(lf_doc(""), Size::new(80, 24), false);
        app.set_config_path(Some(dir.path().to_path_buf()));
        app.handle(ctrl('p'));
        app.handle(press(KeyCode::Right));
        app.handle(press(KeyCode::Enter));
        let msg = app
            .status
            .message
            .as_ref()
            .map(|m| m.text.clone())
            .unwrap_or_default();
        assert!(
            msg.starts_with("无法写入配置文件") && msg.ends_with("修改仅本次有效"),
            "{msg:?}"
        );
        assert_eq!(
            app.config.width, 74,
            "the change still applies for this session"
        );
    }

    #[test]
    fn help_panel_opens_swallows_keys_and_closes() {
        let mut app = App::new(lf_doc("hello"), Size::new(80, 24), false);
        app.handle(ctrl('g'));
        assert!(app.help.is_some());
        // Swallows every key: no edits, no settings panel, no save prompt; pastes are dropped
        typed(&mut app, "x?");
        app.handle(press(KeyCode::Enter));
        app.handle(ctrl('p'));
        app.handle(ctrl('s'));
        app.handle(Event::Paste("pasted".into()));
        assert_eq!(body(&app), "hello");
        assert!(app.settings.is_none() && app.status.prompt.is_none());
        assert!(app.help.is_some(), "? doesn't close it in the default mode");
        app.handle(press(KeyCode::Esc));
        assert!(app.help.is_none());
        app.handle(ctrl('g'));
        app.handle(ctrl('g'));
        assert!(app.help.is_none(), "pressing Ctrl+G again closes it");
    }

    #[test]
    fn help_panel_in_vim_normal_mode() {
        let mut app = vim_app("hello");
        typed(&mut app, "\x1b?");
        assert!(app.help.is_some(), "? opens it in Normal mode");
        assert_eq!(app.mode_label(), Some("NOR"));
        typed(&mut app, "dd");
        assert_eq!(
            body(&app),
            "hello",
            "dd has no effect while the panel is open"
        );
        typed(&mut app, "?");
        assert!(app.help.is_none(), "pressing ? again closes it");
        assert_eq!(app.mode_label(), Some("NOR"), "mode stays the same");
        // In Insert mode ? is an ordinary character
        typed(&mut app, "i?");
        assert!(app.help.is_none());
        assert_eq!(body(&app), "?hello");
    }

    #[test]
    fn help_scrolls_within_bounds() {
        let mut app = vim_app("");
        let total = app.help_lines().len();
        let visible = app.layout().body.height as usize;
        assert!(total > visible, "the three vim groups don't fit in 24 rows");
        app.handle(ctrl('g'));
        app.handle(press(KeyCode::Up));
        assert_eq!(app.help.unwrap().scroll, 0);
        for _ in 0..20 {
            app.handle(press(KeyCode::PageDown));
        }
        assert_eq!(
            app.help.unwrap().scroll,
            total - visible,
            "the last line stops at the bottom"
        );
        app.handle(press(KeyCode::Down));
        assert_eq!(app.help.unwrap().scroll, total - visible);
    }

    #[test]
    fn help_and_settings_are_exclusive() {
        let mut app = App::new(lf_doc("x"), Size::new(80, 24), false);
        app.handle(ctrl('p'));
        app.handle(ctrl('g'));
        assert!(
            app.settings.is_some() && app.help.is_none(),
            "the settings panel swallows Ctrl+G"
        );
        app.handle(press(KeyCode::Esc));
        app.handle(ctrl('g'));
        app.handle(ctrl('p'));
        assert!(
            app.help.is_some() && app.settings.is_none(),
            "the help panel swallows Ctrl+P"
        );
        app.handle(press(KeyCode::Esc));
        // With the save prompt open, Ctrl+G goes into the input
        app.handle(ctrl('s'));
        app.handle(ctrl('g'));
        assert!(app.help.is_none() && app.status.prompt.is_some());
    }

    #[test]
    fn preview_round_trip_changes_nothing() {
        let text: String = (0..80).map(|i| format!("para {i}\n\n")).collect();
        let mut app = mouse_app(&text, true);
        let now = Instant::now();
        for _ in 0..30 {
            rendered(&mut app, press(KeyCode::Down), now);
        }
        rendered(&mut app, press(KeyCode::Right), now);
        rendered(&mut app, press(KeyCode::Char('x')), now);
        rendered(
            &mut app,
            Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT)),
            now,
        );
        let state = |app: &App| {
            let doc = app.editor.doc();
            (
                app.editor.cursor,
                app.viewport.top,
                app.viewport.top_padding,
                doc.revision(),
                app.editor.is_dirty(),
                doc.body().to_string(),
            )
        };
        let before = state(&app);
        rendered(&mut app, ctrl('e'), now);
        let preview = app.preview.as_ref().expect("Ctrl+E opens the preview");
        assert_eq!(
            preview.rows[preview.scroll].line, app.viewport.top.line,
            "it opens at the editor's top line"
        );
        // Everything inside is swallowed or scrolls the preview
        for ev in [
            press(KeyCode::Char('j')),
            press(KeyCode::PageDown),
            press(KeyCode::Char('x')),
            press(KeyCode::Enter),
            ctrl('z'),
            ctrl('s'),
            ctrl('g'),
            Event::Paste("pasted".into()),
            mouse(MouseEventKind::ScrollDown, 10, 10),
            mouse(MouseEventKind::Down(MouseButton::Left), 10, 10),
        ] {
            rendered(&mut app, ev, now);
        }
        let preview = app.preview.as_ref().unwrap();
        assert!(preview.scroll > 0);
        assert!(app.help.is_none() && app.status.prompt.is_none());
        rendered(&mut app, ctrl('e'), now);
        assert!(app.preview.is_none(), "Ctrl+E again closes it");
        assert_eq!(state(&app), before);
        // Esc closes too
        rendered(&mut app, ctrl('e'), now);
        rendered(&mut app, press(KeyCode::Esc), now);
        assert!(app.preview.is_none());
        assert_eq!(state(&app), before);
    }

    #[test]
    fn ctrl_q_in_preview_closes_then_quits() {
        let mut app = App::new(lf_doc("x"), Size::new(80, 24), false);
        typed(&mut app, "y");
        app.handle(ctrl('e'));
        app.handle(ctrl('q'));
        assert!(app.preview.is_none() && !app.should_quit);
        app.handle(ctrl('q'));
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_q_in_help_closes_then_quits() {
        let mut app = App::new(lf_doc("x"), Size::new(80, 24), false);
        app.handle(ctrl('g'));
        app.handle(ctrl('q'));
        assert!(app.help.is_none() && app.should_quit);
        // With unsaved changes: close the panel first, then ask for a second press as usual
        let mut app = App::new(lf_doc("x"), Size::new(80, 24), false);
        typed(&mut app, "y");
        app.handle(ctrl('g'));
        app.handle(ctrl('q'));
        assert!(app.help.is_none() && !app.should_quit);
        app.handle(ctrl('q'));
        assert!(app.should_quit);
    }

    // ---- find ----

    fn find_app(text: &str) -> App {
        App::new(lf_doc(text), Size::new(80, 24), false)
    }

    /// Opens the bar with Ctrl+F and types `query` into it.
    fn find(app: &mut App, query: &str) {
        app.handle(ctrl('f'));
        assert!(app.find.bar.is_some(), "the bar opened");
        typed(app, query);
    }

    fn head(app: &App) -> usize {
        app.editor.cursor.head
    }

    #[test]
    fn find_previews_incrementally_from_the_origin() {
        // "ab" at 0, 6, 12; "abc" only at 12
        let mut app = find_app("ab xx ab yy abc");
        app.handle(press(KeyCode::Right));
        find(&mut app, "a");
        assert_eq!(head(&app), 6, "first match after the origin (1)");
        typed(&mut app, "b");
        assert_eq!(head(&app), 6, "narrowing searches from the origin again");
        typed(&mut app, "c");
        assert_eq!(head(&app), 12);
        assert_eq!(app.current_match(), Some(1));
        app.handle(press(KeyCode::Backspace));
        assert_eq!(head(&app), 6, "back to the first match from the origin");
        app.handle(press(KeyCode::Backspace));
        app.handle(press(KeyCode::Backspace));
        assert_eq!(head(&app), 1, "empty query: back at the origin");
        typed(&mut app, "zz");
        assert_eq!(
            (head(&app), app.find.len()),
            (1, 0),
            "no match: at the origin"
        );
        // Wraps to the first match when nothing follows the origin
        let mut app = find_app("ab xx");
        app.handle(ctrl_key(KeyCode::End));
        find(&mut app, "ab");
        assert_eq!(head(&app), 0);
        // A paste goes into the query, newlines as spaces
        let mut app = find_app("x a b");
        app.handle(ctrl('f'));
        app.handle(Event::Paste("a\nb".into()));
        assert_eq!((app.find.query(), head(&app)), ("a b", 2));
        assert_eq!(body(&app), "x a b", "nothing pasted into the body");
    }

    #[test]
    fn find_enter_accepts_only_on_a_match() {
        let mut app = find_app("one two one");
        find(&mut app, "two");
        app.handle(press(KeyCode::Enter));
        assert!(app.find.bar.is_none());
        assert_eq!(head(&app), 4);
        assert_eq!(app.find.query(), "two");
        // Zero matches and an empty query: Enter does nothing and the bar stays
        find(&mut app, "zzz");
        app.handle(press(KeyCode::Enter));
        assert!(app.find.bar.is_some());
        app.handle(press(KeyCode::Esc));
        find(&mut app, "");
        app.handle(press(KeyCode::Enter));
        assert!(app.find.bar.is_some());
        assert_eq!(body(&app), "one two one");
    }

    #[test]
    fn find_cancel_restores_everything() {
        let text: String = (0..100).map(|i| format!("line {i}\n")).collect();
        for close in [press(KeyCode::Esc), ctrl('f')] {
            let mut app = find_app(&format!("{text}needle\n"));
            app.handle(press(KeyCode::Down));
            app.handle(Event::Key(KeyEvent::new(
                KeyCode::Right,
                KeyModifiers::SHIFT,
            )));
            let (cursor, top) = (app.editor.cursor, app.viewport.top);
            find(&mut app, "needle");
            assert_eq!(app.editor.doc().body().char_to_line(head(&app)), 100);
            assert!(app.viewport.top.line > 50, "scrolled to the match");
            app.handle(close.clone());
            assert!(app.find.bar.is_none());
            assert_eq!(
                app.editor.cursor, cursor,
                "cursor and selection back ({close:?})"
            );
            assert_eq!(app.viewport.top, top);
        }
        // Opened from the title: focus and the title cursor come back too
        let mut app = find_app("# Title\nbody title");
        app.handle(press(KeyCode::Up));
        app.handle(press(KeyCode::Left));
        let title_cursor = app.editor.title_cursor;
        assert_eq!(app.editor.focus, Focus::Title);
        find(&mut app, "title");
        assert_eq!(
            (app.editor.focus, head(&app)),
            (Focus::Body, 5),
            "body only"
        );
        app.handle(press(KeyCode::Esc));
        assert_eq!(app.editor.focus, Focus::Title);
        assert_eq!(app.editor.title_cursor, title_cursor);
        // An accepted query survives a later cancel
        let mut app = find_app("a b a");
        find(&mut app, "b");
        app.handle(press(KeyCode::Enter));
        find(&mut app, "zz");
        app.handle(press(KeyCode::Esc));
        assert_eq!(app.find.query(), "b");
    }

    #[test]
    fn find_bar_is_exclusive() {
        let mut app = find_app("abc");
        find(&mut app, "");
        for c in ['p', 'g', 's'] {
            app.handle(ctrl(c));
        }
        assert!(app.settings.is_none() && app.help.is_none() && app.status.prompt.is_none());
        assert!(app.find.bar.is_some());
        app.handle(press(KeyCode::Esc));
        // With the save prompt open, Ctrl+F goes into the input
        app.handle(ctrl('s'));
        app.handle(ctrl('f'));
        assert!(app.find.bar.is_none() && app.status.prompt.is_some());
        // Ctrl+Q closes the bar, then quits as usual
        let mut app = find_app("abc");
        find(&mut app, "b");
        app.handle(ctrl('q'));
        assert!(app.find.bar.is_none() && app.should_quit);
        assert_eq!(head(&app), 0, "closed like Esc");
        let mut app = find_app("abc");
        typed(&mut app, "x");
        find(&mut app, "b");
        app.handle(ctrl('q'));
        assert!(app.find.bar.is_none() && !app.should_quit);
        assert!(
            app.status.message.is_some(),
            "the unsaved-changes notice shows"
        );
    }

    #[test]
    fn find_bar_ignores_the_mouse_and_too_small_windows() {
        let mut app = mouse_app("hello world", true);
        let t0 = Instant::now();
        rendered(&mut app, ctrl('f'), t0);
        typed(&mut app, "world");
        assert_eq!(head(&app), 6);
        let click = mouse(MouseEventKind::Down(MouseButton::Left), 2, 2);
        rendered(&mut app, click, t0);
        assert_eq!(head(&app), 6, "clicks are ignored while the bar is open");
        // A window too small to show the bar: Ctrl+F does nothing
        let mut tiny = App::new(lf_doc("x"), Size::new(9, 3), false);
        tiny.handle(ctrl('f'));
        assert!(tiny.find.bar.is_none());
    }

    #[test]
    fn find_bar_uses_the_insert_cursor_and_keeps_the_mode() {
        let mut app = vim_app("one two");
        typed(&mut app, "\x1b");
        app.take_terminal_output();
        app.handle(ctrl('f'));
        assert_eq!(
            app.take_terminal_output(),
            vec!["\x1b[6 q".to_owned()],
            "the configured bar shape while typing the query"
        );
        typed(&mut app, "two");
        app.handle(press(KeyCode::Esc));
        assert_eq!(app.mode_label(), Some("NOR"), "Esc only closes the bar");
        assert_eq!(app.take_terminal_output(), vec!["\x1b[2 q".to_owned()]);
        // Insert mode stays Insert
        let mut app = vim_app("one two");
        typed(&mut app, "i");
        app.handle(ctrl('f'));
        typed(&mut app, "two");
        app.handle(press(KeyCode::Enter));
        assert_eq!((app.mode_label(), head(&app)), (Some("INS"), 4));
        typed(&mut app, "x");
        assert_eq!(body(&app), "one xtwo");
    }

    fn message(app: &App) -> Option<&str> {
        app.status.message.as_ref().map(|m| m.text.as_str())
    }

    #[test]
    fn find_next_and_prev_wrap() {
        crate::i18n::init_for_test("en");
        // "ab" at 0, 3, 6
        let mut app = find_app("ab ab ab");
        app.handle(ctrl('n'));
        assert_eq!(
            (head(&app), message(&app)),
            (0, None),
            "no query yet: nothing"
        );
        find(&mut app, "ab");
        assert_eq!(head(&app), 0);
        app.handle(ctrl('n'));
        assert_eq!(head(&app), 3, "Ctrl+N inside the bar");
        app.handle(press(KeyCode::Enter));
        app.handle(ctrl('n'));
        assert_eq!((head(&app), message(&app)), (6, Some("Match 3/3")));
        app.handle(ctrl('n'));
        assert_eq!((head(&app), message(&app)), (0, Some("Match 1/3")), "wraps");
        app.handle(ctrl('b'));
        assert_eq!(
            (head(&app), message(&app)),
            (6, Some("Match 3/3")),
            "wraps back"
        );
        app.handle(ctrl('b'));
        assert_eq!(head(&app), 3);
        // The body changed: the next jump searches the new text
        app.handle(ctrl_key(KeyCode::End));
        typed(&mut app, " ab");
        app.handle(ctrl('b'));
        assert_eq!((head(&app), message(&app)), (9, Some("Match 4/4")));
        // Nothing left to find
        app.handle(ctrl('a'));
        app.handle(press(KeyCode::Delete));
        app.handle(ctrl('n'));
        assert_eq!(message(&app), Some("No matches: ab"));
        // From the title: next is the first match, previous the last
        let mut app = find_app("# T\nab ab");
        find(&mut app, "ab");
        app.handle(press(KeyCode::Enter));
        app.handle(press(KeyCode::Up));
        app.handle(press(KeyCode::Up));
        assert_eq!(app.editor.focus, Focus::Title);
        app.handle(ctrl('b'));
        assert_eq!((app.editor.focus, head(&app)), (Focus::Body, 3));
        app.handle(press(KeyCode::Up));
        app.handle(ctrl('n'));
        assert_eq!((app.editor.focus, head(&app)), (Focus::Body, 0));
    }

    #[test]
    fn find_highlight_lifetime() {
        let mut app = find_app("ab ab ab");
        let shown = |app: &App| app.find.marks(None).is_some();
        find(&mut app, "ab");
        assert!(shown(&app), "while the bar is open");
        app.handle(press(KeyCode::Enter));
        assert!(shown(&app), "after Enter");
        app.dispatch(Action::ScrollView(3), Instant::now());
        assert!(shown(&app), "the wheel keeps it");
        app.handle(press(KeyCode::Right));
        assert!(!shown(&app), "any other key hides it");
        app.handle(ctrl('n'));
        assert!(shown(&app), "shown again after a jump");
        typed(&mut app, "x");
        assert!(!shown(&app));
        app.handle(ctrl('b'));
        assert!(shown(&app));
        // Esc in the bar hides it even if it was shown before
        find(&mut app, "a");
        app.handle(press(KeyCode::Esc));
        assert!(!shown(&app));
    }

    #[test]
    fn vim_find_keys() {
        // Normal: / opens the bar, Enter accepts, still Normal with no anchor; n / N step
        let mut app = vim_app("one two one two");
        typed(&mut app, "\x1b/two");
        assert!(app.find.bar.is_some());
        app.handle(press(KeyCode::Enter));
        assert_eq!(
            (app.mode_label(), head(&app), app.editor.cursor.anchor),
            (Some("NOR"), 4, None)
        );
        typed(&mut app, "n");
        assert_eq!(head(&app), 12);
        typed(&mut app, "n");
        assert_eq!(head(&app), 4, "wraps");
        typed(&mut app, "N");
        assert_eq!((head(&app), app.editor.cursor.anchor), (12, None));
        assert_eq!(body(&app), "one two one two", "nothing typed into the body");
        // ? is still the help panel
        typed(&mut app, "?");
        assert!(app.help.is_some());
    }

    #[test]
    fn vim_visual_find_extends_the_selection() {
        let mut app = vim_app("abc x abc x abc");
        typed(&mut app, "\x1b/abc");
        app.handle(press(KeyCode::Enter));
        // From the first match: v, then n extends to the next one; d cuts up to and including
        // its first character
        typed(&mut app, "vn");
        assert_eq!(app.mode_label(), Some("VIS"));
        assert_eq!(app.visible_selection(), Some(0..7));
        typed(&mut app, "d");
        assert_eq!(body(&app), "bc x abc");
        assert_eq!(
            (app.mode_label(), app.editor.cursor.anchor),
            (Some("NOR"), None)
        );
        // Cancelling find in Visual mode puts the selection back as it was
        let mut app = vim_app("abc x abc x abc");
        typed(&mut app, "\x1bvl");
        let before = app.editor.cursor;
        typed(&mut app, "/abc");
        assert_eq!(
            app.visible_selection(),
            Some(0..7),
            "the preview extends too"
        );
        app.handle(press(KeyCode::Esc));
        assert_eq!(app.editor.cursor, before);
        assert_eq!(app.mode_label(), Some("VIS"));
    }
}
