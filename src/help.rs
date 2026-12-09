//! Key help (Ctrl+G, or `?` in vim Normal mode): the content table and the help panel state
//! machine. Rendering lives in `view::help`.
//!
//! Only special, hard-to-guess keys are listed. Keys that work the same in every editor (Enter,
//! Backspace, typing) are left out, and arrows / Home / End / PgUp / PgDn collapse into a single
//! "move" entry. Tab is listed with Shift+Tab, for what they do on list items.
//!
//! Every `Entry` states what `Keymap::map_event` should return for it (`Expect`), and the tests
//! feed each one to the keymap to check. Conversely, every Action the keymap can produce (except
//! conventional input), every Motion and every mode switch must be covered by this table. So
//! "Ctrl+S saves" in the help is guaranteed true by the tests, and adding a shortcut without
//! documenting it here fails them.

use crate::input::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::action::{Action, Motion};
use crate::keymap::{Mode, NormalState};

/// What a key entry should produce in the keymap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// Press this key sequence: the last key returns `action` (earlier keys must return None), and
    /// afterwards the mode is `mode` (None means unchanged)
    Key {
        action: Option<Action>,
        mode: Option<Mode>,
    },
    /// Merged entry for ordinary movement: each key in it, pressed alone, yields `Move(_, extend)`
    /// and leaves the mode unchanged
    Moves { extend: bool },
}

impl Expect {
    pub fn action(a: Action) -> Self {
        Self::Key {
            action: Some(a),
            mode: None,
        }
    }

    fn then(self, mode: Mode) -> Self {
        let Self::Key { action, .. } = self else {
            unreachable!("merged move entries don't switch modes");
        };
        Self::Key {
            action,
            mode: Some(mode),
        }
    }

    fn mode(mode: Mode) -> Self {
        Self::Key {
            action: None,
            mode: Some(mode),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Displayed keys (not translated). ` / ` separates alternatives, each checked by the tests.
    /// In `Expect::Moves` spaces separate too, and run-together arrows like `↑↓←→` count as one
    /// key each
    pub keys: &'static str,
    /// i18n id of the description
    pub desc_id: &'static str,
    /// One: every alternative has the same result. Several: one per ` / `-separated alternative
    /// (`Ctrl+Z / Ctrl+Y` for undo / redo)
    pub expect: Vec<Expect>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// i18n id of the group title. The default mode has a single group and shows no title
    pub title_id: Option<&'static str>,
    /// Mode in which these keys apply (the tests start checking from this mode)
    pub mode: Mode,
    pub entries: Vec<Entry>,
}

const NORMAL: Mode = Mode::Normal(NormalState {
    pending: None,
    visual: false,
});
const VISUAL: Mode = Mode::Normal(NormalState {
    pending: None,
    visual: true,
});

fn entry(keys: &'static str, desc_id: &'static str, expect: Expect) -> Entry {
    each(keys, desc_id, vec![expect])
}

/// Alternatives with different results, shown as one entry.
fn each(keys: &'static str, desc_id: &'static str, expect: Vec<Expect>) -> Entry {
    Entry {
        keys,
        desc_id,
        expect,
    }
}

fn mv(m: Motion, extend: bool) -> Expect {
    Expect::action(Action::Move(m, extend))
}

/// Default mode (also vim Insert mode). Only `Esc` differs between the two.
fn base_entries(vim: bool) -> Vec<Entry> {
    use Action::*;
    use Motion::*;
    let a = Expect::action;
    let esc = if vim {
        entry("Esc", "help-esc-normal", a(Cancel).then(NORMAL))
    } else {
        entry("Esc", "help-esc", a(Cancel))
    };
    vec![
        entry(
            "↑↓←→ Home End PgUp PgDn",
            "help-move",
            Expect::Moves { extend: false },
        ),
        each(
            "Ctrl+← / Ctrl+→",
            "help-word-move",
            vec![mv(WordLeft, false), mv(WordRight, false)],
        ),
        each(
            "Ctrl+Home / Ctrl+End",
            "help-doc-ends",
            vec![mv(DocStart, false), mv(DocEnd, false)],
        ),
        entry("Shift+↑↓←→", "help-extend", Expect::Moves { extend: true }),
        each(
            "Tab / Shift+Tab",
            "help-list-indent",
            vec![a(Tab), a(BackTab)],
        ),
        entry("Ctrl+D", "help-task", a(ToggleTask)),
        entry(
            "Ctrl+Backspace / Ctrl+W",
            "help-delete-word",
            a(DeleteWordBack),
        ),
        entry("Ctrl+A", "help-select-all", a(SelectAll)),
        each(
            "Ctrl+C / Ctrl+X / Ctrl+V",
            "help-clipboard",
            vec![a(Copy), a(Cut), a(PasteRegister)],
        ),
        each("Ctrl+Z / Ctrl+Y", "help-undo-redo", vec![a(Undo), a(Redo)]),
        esc,
        entry("Ctrl+S", "help-save", a(Save)),
        entry("Ctrl+Q", "help-quit", a(Quit)),
        each(
            "Ctrl+F / Ctrl+N / Ctrl+B",
            "help-find",
            vec![a(OpenFind), a(FindNext), a(FindPrev)],
        ),
        entry("Ctrl+L", "help-open-link", a(OpenLink)),
        each(
            "Ctrl+T / Ctrl+O",
            "help-modes",
            vec![a(ToggleTypewriter), a(ToggleFocusMode)],
        ),
        entry("Ctrl+E", "help-preview", a(OpenPreview)),
        entry("Ctrl+P", "help-settings", a(OpenSettings)),
        entry("Ctrl+G", "help-help", a(OpenHelp)),
    ]
}

fn normal_entries() -> Vec<Entry> {
    use Action::*;
    use Motion::*;
    let a = Expect::action;
    vec![
        entry("i", "help-vim-insert", Expect::mode(Mode::Insert)),
        entry("a", "help-vim-append", mv(Right, false).then(Mode::Insert)),
        each(
            "o / O",
            "help-vim-open-line",
            vec![
                a(OpenLineBelow).then(Mode::Insert),
                a(OpenLineAbove).then(Mode::Insert),
            ],
        ),
        entry("v", "help-vim-visual", Expect::mode(VISUAL)),
        entry("h", "help-left", mv(Left, false)),
        entry("j", "help-down", mv(Down, false)),
        entry("k", "help-up", mv(Up, false)),
        entry("l", "help-right", mv(Right, false)),
        entry("w", "help-vim-word-next", mv(WordRight, false)),
        entry("b", "help-word-left", mv(WordLeft, false)),
        entry("e", "help-vim-word-end", mv(WordEnd, false)),
        entry("0", "help-line-start", mv(LineStart, false)),
        entry("$", "help-line-end", mv(LineEnd, false)),
        entry("gg", "help-doc-start", mv(DocStart, false)),
        entry("G", "help-doc-end", mv(DocEnd, false)),
        entry("x", "help-delete-forward", a(DeleteForward)),
        entry("dd", "help-vim-cut-line", a(DeleteLine)),
        each(
            "dw / de / db",
            "help-vim-delete-word",
            vec![
                a(Delete(WordRight)),
                a(Delete(WordEnd)),
                a(Delete(WordLeft)),
            ],
        ),
        each(
            "d0 / d$",
            "help-vim-delete-to-line",
            vec![a(Delete(LineStart)), a(Delete(LineEnd))],
        ),
        each(
            "dgg / dG",
            "help-vim-delete-lines",
            vec![a(Delete(DocStart)), a(Delete(DocEnd))],
        ),
        entry("r{char}", "help-vim-replace-char", a(Replace('x'))),
        entry("p", "help-vim-paste", a(PasteRegister)),
        entry("u", "help-undo", a(Undo)),
        entry("Ctrl+R", "help-redo", a(Redo)),
        entry("/", "help-vim-find", a(OpenFind)),
        each(
            "n / N",
            "help-vim-find-step",
            vec![a(FindNext), a(FindPrev)],
        ),
        entry("gx / Enter", "help-open-link", a(OpenLink)),
        entry("?", "help-help", a(OpenHelp)),
    ]
}

fn visual_entries() -> Vec<Entry> {
    use Action::*;
    let a = Expect::action;
    vec![
        entry("l", "help-vim-extend", mv(Motion::Right, true)),
        entry("y", "help-copy", a(Copy).then(NORMAL)),
        entry("d / x", "help-cut", a(Cut).then(NORMAL)),
        entry("p", "help-vim-replace", a(PasteRegister).then(NORMAL)),
        entry("v / Esc", "help-vim-leave-visual", a(Cancel).then(NORMAL)),
        entry("i", "help-vim-insert", a(Cancel).then(Mode::Insert)),
    ]
}

/// The full help content: one table in default mode; three groups (Insert / Normal / Visual)
/// under vim.
pub fn groups(vim: bool) -> Vec<Group> {
    if !vim {
        return vec![Group {
            title_id: None,
            mode: Mode::Insert,
            entries: base_entries(false),
        }];
    }
    vec![
        Group {
            title_id: Some("help-group-insert"),
            mode: Mode::Insert,
            entries: base_entries(true),
        },
        Group {
            title_id: Some("help-group-normal"),
            mode: NORMAL,
            entries: normal_entries(),
        },
        Group {
            title_id: Some("help-group-visual"),
            mode: VISUAL,
            entries: visual_entries(),
        },
    ]
}

/// One line in the help panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    Title(&'static str),
    Entry(&'static str, &'static str),
    Blank,
}

/// Every i18n id the help uses (descriptions and group titles). They live in the table and are
/// looked up via `i18n::t_id`, so the i18n tests use this list to confirm each id is in en.toml.
pub fn ids() -> Vec<&'static str> {
    [false, true]
        .into_iter()
        .flat_map(lines)
        .filter_map(|l| match l {
            Line::Title(id) | Line::Entry(_, id) => Some(id),
            Line::Blank => None,
        })
        .collect()
}

/// Flattens into lines: a blank line between groups, each group title on its own line.
pub fn lines(vim: bool) -> Vec<Line> {
    let mut out = Vec::new();
    for (i, g) in groups(vim).into_iter().enumerate() {
        if i > 0 {
            out.push(Line::Blank);
        }
        if let Some(id) = g.title_id {
            out.push(Line::Title(id));
        }
        out.extend(g.entries.iter().map(|e| Line::Entry(e.keys, e.desc_id)));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ignored,
    Scrolled,
    Close,
    /// Ctrl+Q: close the panel first, then go through the normal quit flow
    Quit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Help {
    /// Index of the first visible line
    pub scroll: usize,
}

impl Help {
    /// `total` lines of content in a body area `visible` rows tall. Scrolling doesn't wrap at
    /// either end; a page is `visible - 2` lines, matching PageUp / PageDown in the body. `?`
    /// closes the panel only under vim (in default mode it's an ordinary character).
    pub fn handle_key(
        &mut self,
        key: &KeyEvent,
        vim: bool,
        total: usize,
        visible: usize,
    ) -> Outcome {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return Outcome::Ignored;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q' | 'Q') if ctrl => return Outcome::Quit,
            KeyCode::Char('g' | 'G') if ctrl => return Outcome::Close,
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Char('?') if vim => return Outcome::Close,
            _ => {}
        }
        match scroll_delta(key.code, self.scroll, total, visible) {
            Some(delta) if scroll_by(&mut self.scroll, delta, total, visible) => Outcome::Scrolled,
            _ => Outcome::Ignored,
        }
    }

    /// Keeps the scroll from going past the end after the window grows or the content shrinks.
    pub fn clamp(&mut self, total: usize, visible: usize) -> usize {
        clamp(&mut self.scroll, total, visible)
    }
}

/// How far a scrolling key moves a read-only panel (help, preview) showing `total` lines, `visible`
/// at a time from `scroll`: arrows by a line, a page is `visible - 2` lines (PageUp / PageDown in
/// the body), Home / End to either end. `None` for any other key.
pub fn scroll_delta(code: KeyCode, scroll: usize, total: usize, visible: usize) -> Option<isize> {
    let page = visible.saturating_sub(2).max(1) as isize;
    let max = total.saturating_sub(visible);
    Some(match code {
        KeyCode::Up => -1,
        KeyCode::Down => 1,
        KeyCode::PageUp => -page,
        KeyCode::PageDown => page,
        KeyCode::Home => -(scroll as isize),
        KeyCode::End => max as isize - scroll as isize,
        _ => return None,
    })
}

/// Moves `scroll` by `delta` without going past either end; false when it didn't move.
pub fn scroll_by(scroll: &mut usize, delta: isize, total: usize, visible: usize) -> bool {
    let next = scroll
        .saturating_add_signed(delta)
        .min(total.saturating_sub(visible));
    let moved = next != *scroll;
    *scroll = next;
    moved
}

/// Pulls `scroll` back so the last page is full, and returns it.
pub fn clamp(scroll: &mut usize, total: usize, visible: usize) -> usize {
    *scroll = (*scroll).min(total.saturating_sub(visible));
    *scroll
}

/// Maps arrow symbols to their keys; other characters pass through as is.
fn char_key(c: char) -> KeyCode {
    match c {
        '←' => KeyCode::Left,
        '→' => KeyCode::Right,
        '↑' => KeyCode::Up,
        '↓' => KeyCode::Down,
        c => KeyCode::Char(c),
    }
}

/// Turns notations like `Ctrl+Shift+→`, `PgUp`, `gg` or `Shift+↑↓` back into key sequences.
/// `{char}` stands for any character and is pressed as `x`.
pub fn parse_keys(keys: &str) -> Vec<KeyEvent> {
    let mut mods = KeyModifiers::NONE;
    let mut rest = keys;
    loop {
        let (m, tail) = match rest.split_once('+') {
            Some(("Ctrl", tail)) if !tail.is_empty() => (KeyModifiers::CONTROL, tail),
            Some(("Shift", tail)) if !tail.is_empty() => (KeyModifiers::SHIFT, tail),
            Some(("Alt", tail)) if !tail.is_empty() => (KeyModifiers::ALT, tail),
            _ => break,
        };
        mods |= m;
        rest = tail;
    }
    let named = match rest {
        "Enter" => Some(KeyCode::Enter),
        "Backspace" => Some(KeyCode::Backspace),
        "Delete" => Some(KeyCode::Delete),
        "Tab" => Some(KeyCode::Tab),
        "Esc" => Some(KeyCode::Esc),
        "Home" => Some(KeyCode::Home),
        "End" => Some(KeyCode::End),
        "PgUp" | "PageUp" => Some(KeyCode::PageUp),
        "PgDn" | "PageDown" => Some(KeyCode::PageDown),
        _ => None,
    };
    match named {
        Some(code) => vec![KeyEvent::new(code, mods)],
        // A letter after modifiers is lowercase (Ctrl+S means Ctrl+s); without modifiers it's a
        // sequence of single characters (gg, dd, $, ↑↓)
        None if mods != KeyModifiers::NONE => rest
            .chars()
            .map(|c| KeyEvent::new(char_key(c.to_ascii_lowercase()), mods))
            .collect(),
        None => rest
            .replace("{char}", "x")
            .chars()
            .map(|c| KeyEvent::new(char_key(c), KeyModifiers::NONE))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Event;
    use crate::keymap::Keymap;
    use std::collections::BTreeSet;
    use std::mem::discriminant;

    /// Presses `keys` in order starting from `mode` and returns the last key's Action and the final
    /// mode. Earlier keys must produce no Action.
    fn press(vim: bool, mode: Mode, keys: &[KeyEvent]) -> (Option<Action>, Mode) {
        let keymap = Keymap { vim };
        let mut mode = mode;
        let mut last = None;
        for (i, k) in keys.iter().enumerate() {
            last = keymap.map_event(&Event::Key(*k), &mut mode, false);
            if i + 1 < keys.len() {
                assert_eq!(last, None, "prefix key {k:?} should not produce an Action");
            }
        }
        (last, mode)
    }

    /// Every key in an `Expect::Moves` entry (alternatives are separated by spaces or ` / `, and
    /// each of `↑↓←→` counts as one).
    fn move_keys(keys: &str) -> Vec<KeyEvent> {
        keys.split([' ', '/'])
            .filter(|w| !w.is_empty())
            .flat_map(parse_keys)
            .collect()
    }

    #[test]
    fn every_entry_matches_the_keymap() {
        let mut checked = 0;
        for vim in [false, true] {
            for g in groups(vim) {
                for e in &g.entries {
                    if let [Expect::Moves { extend }] = e.expect[..] {
                        let keys = move_keys(e.keys);
                        assert!(keys.len() >= 4, "{:?}", e.keys);
                        for k in keys {
                            let (action, mode) = press(vim, g.mode, &[k]);
                            assert!(
                                matches!(action, Some(Action::Move(_, x)) if x == extend)
                                    && mode == g.mode,
                                "vim={vim} group {:?}, {:?} ({}): {k:?} gave {action:?} / {mode:?}",
                                g.title_id,
                                e.keys,
                                e.desc_id
                            );
                            checked += 1;
                        }
                        continue;
                    }
                    let alts: Vec<&str> = e.keys.split(" / ").collect();
                    assert!(
                        e.expect.len() == 1 || e.expect.len() == alts.len(),
                        "{:?}: {} alternatives but {} expectations",
                        e.keys,
                        alts.len(),
                        e.expect.len()
                    );
                    for (i, alt) in alts.iter().enumerate() {
                        let Expect::Key {
                            action: want,
                            mode: want_mode,
                        } = &e.expect[i.min(e.expect.len() - 1)]
                        else {
                            panic!("{:?}: Moves must be the only expectation", e.keys);
                        };
                        let keys = parse_keys(alt);
                        assert!(!keys.is_empty(), "{alt:?}");
                        let (action, mode) = press(vim, g.mode, &keys);
                        assert_eq!(
                            (&action, mode),
                            (want, want_mode.unwrap_or(g.mode)),
                            "vim={vim} group {:?}: {alt:?} ({}) doesn't match the keymap",
                            g.title_id,
                            e.desc_id
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 60, "only {checked} keys checked");
    }

    /// Everything the keymap can produce in a mode: single keys (all modifier combinations) and the
    /// sequences behind the g / d / dg / r prefixes, followed as long as a prefix is pending.
    fn reachable(vim: bool, start: Mode) -> Vec<(Option<Action>, Mode, Mode)> {
        let mut codes: Vec<KeyCode> = (' '..='~').map(KeyCode::Char).collect();
        codes.extend([
            KeyCode::Enter,
            KeyCode::Backspace,
            KeyCode::Delete,
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Esc,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Insert,
            KeyCode::F(1),
        ]);
        let mods = [
            KeyModifiers::NONE,
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::SHIFT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ];
        let mut out = Vec::new();
        for &code in &codes {
            for &m in &mods {
                let k = KeyEvent::new(code, m);
                let (action, mode) = press(vim, start, &[k]);
                out.push((action, start, mode));
                let mut frontier = vec![mode];
                while let Some(mode) = frontier.pop() {
                    if !matches!(mode, Mode::Normal(s) if s.pending.is_some()) {
                        continue;
                    }
                    for &next in &codes {
                        let k = KeyEvent::new(next, KeyModifiers::NONE);
                        let (action, end) = press(vim, mode, &[k]);
                        out.push((action, start, end));
                        frontier.push(end);
                    }
                }
            }
        }
        out
    }

    /// Conventional input that works the same in any text editor: not listed in the help and not
    /// required by the reverse test. There's no wildcard arm, so every new Action variant must take
    /// a side here; the default (false) means it has to appear in the help.
    fn conventional(a: &Action) -> bool {
        match a {
            Action::Insert(_)
            | Action::Tab
            | Action::Newline
            | Action::DeleteBack
            | Action::DeleteForward => true,
            // Not produced by keys (paste events, the save prompt, mouse). If one shows up
            // here, the keymap has changed and it belongs in the help
            Action::Paste(_)
            | Action::PromptInput(_)
            | Action::MoveTo(..)
            | Action::ScrollView(_) => false,
            Action::BackTab
            | Action::DeleteWordBack
            | Action::Move(..)
            | Action::Undo
            | Action::Redo
            | Action::Save
            | Action::Quit
            | Action::Cancel
            | Action::SelectAll
            | Action::Copy
            | Action::Cut
            | Action::PasteRegister
            | Action::DeleteLine
            | Action::Delete(_)
            | Action::Replace(_)
            | Action::OpenLineBelow
            | Action::OpenLineAbove
            | Action::ToggleTask
            | Action::ToggleTypewriter
            | Action::ToggleFocusMode
            | Action::OpenSettings
            | Action::OpenHelp
            | Action::OpenPreview
            | Action::OpenFind
            | Action::FindNext
            | Action::FindPrev
            | Action::OpenLink => false,
        }
    }

    #[test]
    fn every_binding_appears_in_help() {
        // Action variants, Motions and mode switches the help covers. A merged move entry
        // doesn't list its Motions; it covers whatever Motions its keys actually yield (the
        // previous test already checked that they are all moves).
        let mut variants = BTreeSet::new();
        let mut motions = BTreeSet::new();
        let mut switches = BTreeSet::new();
        for vim in [false, true] {
            for g in groups(vim) {
                for e in &g.entries {
                    for x in &e.expect {
                        match x {
                            Expect::Key { action, mode } => {
                                if let Some(a) = action {
                                    variants.insert(format!("{:?}", discriminant(a)));
                                    if let Action::Move(m, _) = a {
                                        motions.insert(format!("{m:?}"));
                                    }
                                }
                                if let Some(m) = mode {
                                    switches.insert(format!("{:?} → {m:?}", g.mode));
                                }
                            }
                            Expect::Moves { .. } => {
                                for k in move_keys(e.keys) {
                                    if let (Some(a @ Action::Move(m, _)), _) =
                                        press(vim, g.mode, &[k])
                                    {
                                        variants.insert(format!("{:?}", discriminant(&a)));
                                        motions.insert(format!("{m:?}"));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Ordinary movement is covered only by the merged entry, so the default table (also the vim
        // Insert group) must have one
        for vim in [false, true] {
            assert!(
                groups(vim)[0]
                    .entries
                    .iter()
                    .any(|e| e.expect == [Expect::Moves { extend: false }]),
                "vim={vim}: no merged entry covering ordinary movement"
            );
        }
        let starts = [
            (false, Mode::Insert),
            (true, Mode::Insert),
            (true, NORMAL),
            (true, VISUAL),
        ];
        for (vim, start) in starts {
            for (action, from, to) in reachable(vim, start) {
                if let Some(a) = &action {
                    if !conventional(a) {
                        assert!(
                            variants.contains(&format!("{:?}", discriminant(a))),
                            "vim={vim}: {a:?} in {from:?} is missing from the help"
                        );
                    }
                    if let Action::Move(m, _) = a {
                        assert!(
                            motions.contains(&format!("{m:?}")),
                            "{m:?} not covered by the help (no entry, no merged move entry)"
                        );
                    }
                }
                // Mode switches (ignoring intermediate states like the g / d prefixes)
                let settled = !matches!(to, Mode::Normal(s) if s.pending.is_some());
                if settled && to != from {
                    assert!(
                        switches.contains(&format!("{from:?} → {to:?}")),
                        "vim={vim}: mode switch {from:?} → {to:?} not in the help ({action:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn parse_keys_handles_modifiers_names_and_sequences() {
        let k = |c, m| KeyEvent::new(c, m);
        assert_eq!(
            parse_keys("Ctrl+S"),
            vec![k(KeyCode::Char('s'), KeyModifiers::CONTROL)]
        );
        assert_eq!(
            parse_keys("Shift+→"),
            vec![k(KeyCode::Right, KeyModifiers::SHIFT)]
        );
        assert_eq!(
            parse_keys("Ctrl+Home"),
            vec![k(KeyCode::Home, KeyModifiers::CONTROL)]
        );
        assert_eq!(
            parse_keys("gg"),
            vec![
                k(KeyCode::Char('g'), KeyModifiers::NONE),
                k(KeyCode::Char('g'), KeyModifiers::NONE)
            ]
        );
        assert_eq!(
            parse_keys("G"),
            vec![k(KeyCode::Char('G'), KeyModifiers::NONE)]
        );
        assert_eq!(
            parse_keys("$"),
            vec![k(KeyCode::Char('$'), KeyModifiers::NONE)]
        );
        assert_eq!(
            parse_keys("PgDn"),
            vec![k(KeyCode::PageDown, KeyModifiers::NONE)]
        );
        assert_eq!(
            parse_keys("Shift+↑↓"),
            vec![
                k(KeyCode::Up, KeyModifiers::SHIFT),
                k(KeyCode::Down, KeyModifiers::SHIFT)
            ]
        );
    }

    #[test]
    fn default_list_skips_conventional_input() {
        let plain = lines(false);
        // The vim Insert group is as lean as the default table; Normal / Visual still list
        // everything
        let g = groups(true);
        assert_eq!(g[0].entries.len(), plain.len());
        assert!(g[1].entries.len() > g[0].entries.len());
        // Conventional input gets no entry of its own
        for vim in [false, true] {
            for e in groups(vim).iter().take(1).flat_map(|g| &g.entries) {
                for gone in ["Enter", "Backspace", "Delete", "Home", "PgUp"] {
                    assert!(e.keys != gone, "vim={vim}: {gone} listed ({})", e.desc_id);
                }
            }
        }
    }

    #[test]
    fn lines_group_vim_help() {
        let plain = lines(false);
        assert!(
            plain.iter().all(|l| matches!(l, Line::Entry(..))),
            "default mode has no groups"
        );
        let vim = lines(true);
        let titles: Vec<_> = vim
            .iter()
            .filter_map(|l| match l {
                Line::Title(id) => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(
            titles,
            vec![
                "help-group-insert",
                "help-group-normal",
                "help-group-visual"
            ]
        );
        assert_eq!(vim.iter().filter(|l| **l == Line::Blank).count(), 2);
    }

    #[test]
    fn scrolling_stops_at_both_ends() {
        let mut h = Help::default();
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        let (total, visible) = (30, 10);
        assert_eq!(
            h.handle_key(&key(KeyCode::Up), false, total, visible),
            Outcome::Ignored
        );
        assert_eq!(
            h.handle_key(&key(KeyCode::Down), false, total, visible),
            Outcome::Scrolled
        );
        assert_eq!(h.scroll, 1);
        for _ in 0..10 {
            h.handle_key(&key(KeyCode::PageDown), false, total, visible);
        }
        assert_eq!(h.scroll, 20, "stops at the end: last line at the bottom");
        assert_eq!(
            h.handle_key(&key(KeyCode::Down), false, total, visible),
            Outcome::Ignored
        );
        h.handle_key(&key(KeyCode::PageUp), false, total, visible);
        assert_eq!(h.scroll, 12, "page = body height - 2, as in the body");
        for _ in 0..5 {
            h.handle_key(&key(KeyCode::PageUp), false, total, visible);
        }
        assert_eq!(h.scroll, 0);
        // Home / End jump to the start / end and do nothing once there
        assert_eq!(
            h.handle_key(&key(KeyCode::End), false, total, visible),
            Outcome::Scrolled
        );
        assert_eq!(h.scroll, 20);
        assert_eq!(
            h.handle_key(&key(KeyCode::End), false, total, visible),
            Outcome::Ignored
        );
        assert_eq!(
            h.handle_key(&key(KeyCode::Home), false, total, visible),
            Outcome::Scrolled
        );
        assert_eq!(h.scroll, 0);
        assert_eq!(
            h.handle_key(&key(KeyCode::Home), false, total, visible),
            Outcome::Ignored
        );
        // No scrolling when everything fits
        let mut short = Help::default();
        assert_eq!(
            short.handle_key(&key(KeyCode::Down), false, 5, 10),
            Outcome::Ignored
        );
        // Clamped after the content shrinks / the window grows
        h.scroll = 20;
        assert_eq!(h.clamp(30, 25), 5);
    }

    #[test]
    fn closing_keys() {
        let mut h = Help::default();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        assert_eq!(
            h.handle_key(&key(KeyCode::Esc), false, 1, 1),
            Outcome::Close
        );
        assert_eq!(h.handle_key(&ctrl('g'), false, 1, 1), Outcome::Close);
        assert_eq!(h.handle_key(&ctrl('q'), false, 1, 1), Outcome::Quit);
        assert_eq!(
            h.handle_key(&key(KeyCode::Char('?')), true, 1, 1),
            Outcome::Close
        );
        assert_eq!(
            h.handle_key(&key(KeyCode::Char('?')), false, 1, 1),
            Outcome::Ignored,
            "in default mode ? is an ordinary character: the panel swallows it and stays open"
        );
        assert_eq!(
            h.handle_key(&ctrl('p'), false, 1, 1),
            Outcome::Ignored,
            "the settings panel can't be opened from the help"
        );
    }
}
